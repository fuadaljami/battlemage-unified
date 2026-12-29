//! Buffers of streamed memory on the card: pieces of the layer's own
//! buffers, named by addresses of the layer's.
//!
//! **What the title does.** A buffer object (`rage_gpu_buffer`) holds its
//! CPU memory at +0x18 and the address the GPU reads at +0x38 (for bind & 4
//! a constant-view record made from it). The title's `gbuf_create_resource`
//! is the one writer of both for the buffers it creates and those placed in
//! a streamed resource; on the console the two are the same bytes. The
//! streaming allocator's arena (`crate::pager`) holds the system copy of
//! every streamed buffer: the bytes the loader read, final from the place
//! to the release (`crate::streamed`), and a vertex copy's bytes, written
//! at each of its fills.
//!
//! **What is done with it.** The front end replaces `gbuf_create_resource`
//! (`apps/larp` `pieces.rs`): a buffer whose memory lies in the arena
//! gets a piece here ([`make`]), its +0x18 stays the system copy and its
//! +0x38 is the piece's address, and the title's readers of +0x38 as a GPU
//! address (the root view setters, the ray-tracing geometry, its views and
//! resource objects, made from it by the title's own callers) name the
//! piece. Its readers of +0x18 as one are rewritten to read +0x38.
//!
//! - **The address.** A range the front end reserves beside the arena at
//!   start-up, by the same call, and never backs with memory ([`open`]): a
//!   piece's address is a number under the title's 40 bits, held wherever
//!   the title and the layer hold a title address (views, records, the
//!   raw-view directory), told apart by a range test ([`holds`]), and a CPU
//!   access through one faults at once. Each [`LARGE`] bytes of the range
//!   is a slot: a large buffer's, or one of an own buffer's.
//! - **The buffers.** Large buffers: buffers on the card of [`LARGE`]
//!   bytes (one raw-view section, `crate::memory`), which shaders may write
//!   (the compute graph's constants are written by programs), made as they
//!   are needed; pieces take their first [`LARGE`] - [`TAIL`] bytes, so a
//!   read rounded up past a piece at the end (a constant view's size to
//!   256, the packed indices' estimate) stays inside the buffer. A piece
//!   over half of one gets a committed buffer of its own, of its size and
//!   the tail.
//! - **A large buffer's memory** is where its pieces lie. The buffer is a
//!   reserved one (`crate::sparse`, class `Geometry`), its memory mapped in
//!   chunks of [`CHUNK`]: a piece holds the chunks it lies on from its
//!   making until its space is free again, and a chunk no piece holds is
//!   unmapped after the reserved buffers' idle time. So the card holds the
//!   pieces' bytes on [`CHUNK`], not [`LARGE`] bytes a buffer: a drive as a
//!   Series S had 611 MB of pieces in four large buffers, 1,024 MB. Pieces
//!   are placed first fit, which keeps them low and the chunks few. Where
//!   the host cannot do it (`crate::sparse` has from which tier and why)
//!   the buffer is committed whole.
//! - **A piece** is a range of one: on 256 bytes (a constant view's
//!   alignment), its length the buffer's count times stride rounded up to
//!   256. Free space per large buffer: a first-fit list in 256-byte units.
//! - **Bytes up.** At the making the system copy's bytes are read into
//!   upload memory on the making thread (a placed buffer's are final then);
//!   a vertex copy's go up again at each fill ([`filled`]). The copies go
//!   to the copy queue ahead of the next host submission, which runs behind
//!   them (`Host::pieces_send`, [`take`]). Upload bytes waiting are bounded
//!   ([`MOST`]): a making past the bound waits for a submission to take
//!   them, at most a second. The table's lock protects the table: upload
//!   memory is made with no lock held and installed under the lock
//!   afterwards ([`upload`]).
//! - **A piece lives as long as its buffer object.** It is made where the
//!   title makes the object's resource (`gbuf_create_resource`) and
//!   released where the title ends it: `gbuf_release`, which every buffer
//!   class's destructor reaches while the object has memory or a resource,
//!   and which the title also calls on an object it will make again
//!   ([`ended`], told by the front end's detour). Some placed objects the
//!   title never ends: their headers are file data in a chunk, gone when
//!   the chunk is used again.
//!   Those are released
//!   with the system copy: every piece whose system range meets memory the
//!   streaming allocator takes back, a block or a small page's slots
//!   (`crate::pager`, [`released`]), whatever the memory was handed out
//!   for. A released piece's space, sparse span, and an own buffer's slots
//!   first wait for every command list live at the release to end
//!   (`crate::descriptor::stage::after_live_lists`), and then for the host
//!   submissions started by that end to finish, on all vendors: a list
//!   recorded before the release and submitted afterwards still finds the
//!   piece's bytes on mapped memory without reallocation or unmapping.
//! - **Several buffer objects over the same bytes.** The title makes more
//!   than one buffer object over one range, or over a part of another's (a
//!   geometry's vertex buffer and its meshlet descriptors' buffers; the
//!   instance lists of map data, each a part of the data another object
//!   holds). Each object has a piece of its own, with the bytes as they
//!   are at its making: nothing is concluded from two objects' addresses
//!   meeting, as nothing tells whether the earlier one is still the
//!   title's. The title's CPU code writes no placed buffer's bytes after
//!   the load, so the copies are equal; a program's write through one
//!   object is not seen through another (the compute graph's constants,
//!   the one place the title does that, name their source's piece:
//!   [`alias_source`]). The makings over bytes a live piece has are
//!   counted, with those bytes.
//! - **Found** by address (a bind; the layer's reads, [`system`]), by
//!   system range (the release, the fills) and by buffer object (the
//!   compute graph's constants, [`alias_source`]).
//!
//! **A bind.** Each large or own buffer has one host copy object
//! (`Shadow::pieces`), owned (the card's memory is the only holder) and
//! never refreshed; `crate::shadow` `found` answers an address in the range
//! with it ([`answer`]) before anything else, so every path that reaches
//! the card through a title address serves pieces with no change. Shader
//! writes declared into one mark the piece ([`gpu_written`]): it is the
//! GPU's from then on, and nothing is copied back.
//!
//! **Where the layer itself reads or writes memory at an address it was
//! given**, a piece's address is not memory. A read goes to the piece's
//! system copy ([`readable`]), counted when a program was declared to
//! write the piece; a write is refused and counted ([`refused`]); none is
//! expected. A copy to or from a piece is made on the card (`crate::list`
//! `copy_owned`).
//!
//! Diagnostics builds count it in the frame lines ([`report`]), with the
//! title's premises the design rests on.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::shadow::Shadow;

/// A large buffer's bytes, and a slot of the address range.
pub(crate) const LARGE: u64 = 256 << 20;
/// The bytes at the end of every buffer no piece takes.
const TAIL: u64 = 1 << 20;
/// A piece's alignment and unit.
const UNIT: u64 = 256;
/// The units of a large buffer pieces may take.
const UNITS: u32 = ((LARGE - TAIL) / UNIT) as u32;
/// A piece over this many bytes gets a buffer of its own.
const OWN: u64 = LARGE / 2;
/// The bytes of a large buffer that get their memory together: large enough
/// that the pieces made and released each frame map and unmap few of them
/// (a mapping is an operation on the graphics queue, which the copy queue
/// then waits for: `Host::copies_behind_tiles`), small against what a
/// buffer holds.
const CHUNK: u64 = 4 << 20;
const CHUNK_SMALL_CARD: u64 = 1 << 20;

fn parse_geometry_chunk_mb(value: Option<&std::ffi::OsStr>, small_card: bool) -> u64 {
    match value.and_then(|v| v.to_str()).map(str::trim) {
        Some("1") => 1 << 20,
        Some("2") => 2 << 20,
        Some("4") => 4 << 20,
        _ if small_card => CHUNK_SMALL_CARD,
        _ => CHUNK,
    }
}

fn geometry_chunk_bytes() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        let bytes = parse_geometry_chunk_mb(
            std::env::var_os("LARP_GEOMETRY_CHUNK_MB").as_deref(),
            crate::cardmem::small_card(),
        );
        if bytes != CHUNK {
            tracing::info!(mb = bytes >> 20, "pieces: sparse geometry chunk size (LARP_GEOMETRY_CHUNK_MB)");
        }
        bytes
    })
}

/// Upload memory is cut from buffers of this size; a request over
/// [`OWN_UPLOAD`] gets a buffer of its own.
const UPLOAD: u64 = 32 << 20;
const OWN_UPLOAD: u64 = 8 << 20;
const UPLOAD_SMALL_CARD: u64 = 8 << 20;
const OWN_UPLOAD_SMALL_CARD: u64 = 4 << 20;

fn upload_sizes(small_card: bool) -> (u64, u64) {
    if small_card {
        (UPLOAD_SMALL_CARD, OWN_UPLOAD_SMALL_CARD)
    } else {
        (UPLOAD, OWN_UPLOAD)
    }
}
/// The most upload bytes that wait for a submission before a making waits.
const MOST: u64 = 256 << 20;
/// The arena's bytes one entry of the index by system copy stands for.
const REACH: usize = 1 << 16;

/// The reserved range: start and length (0 before [`open`]).
static RANGE: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// The address range `[base, base + len)` was reserved for pieces (by the
/// front end, beside the arena, before the title runs).
pub fn open(base: usize, len: usize) {
    let slots = len as u64 / LARGE;
    RANGE[0].store(base as u64, Relaxed);
    RANGE[1].store(slots * LARGE, Relaxed);
    *SHADOWS.write().unwrap_or_else(|e| e.into_inner()) = vec![None; slots as usize];
    tracing::debug!(
        base = format_args!("{base:#x}"),
        len = format_args!("{:#x}", slots * LARGE),
        slots,
        "pieces: buffers of streamed memory are named by addresses in this range"
    );
}

/// The address range could not be reserved: no buffer gets a piece (said).
pub fn not_reserved(len: usize) {
    tracing::warn!(
        len = format_args!("{len:#x}"),
        "pieces: their address range could not be reserved; streamed buffers are served from title memory"
    );
}

/// Whether `[at, at + len)` starts in the range of pieces' addresses.
#[inline]
pub fn holds(at: u64, len: u64) -> bool {
    let _ = len;
    let (base, size) = (RANGE[0].load(Relaxed), RANGE[1].load(Relaxed));
    at.wrapping_sub(base) < size
}

/// Whether `[from, to)` overlaps the reserved pieces address range.
#[inline]
pub(crate) fn meets_reservation(from: u64, to: u64) -> bool {
    let (base, size) = (RANGE[0].load(Relaxed), RANGE[1].load(Relaxed));
    size != 0 && from < base.saturating_add(size) && to > base
}

/// The classes of buffer objects a piece is counted by: the vtables of a
/// buffer placed in a streamed resource (`gbuf_place_from_resource`) and of
/// a vertex buffer (`gbuf_vertex_buffer_create`; in the arena, a vertex
/// copy's). Set by the front end before the title runs.
static CLASSES: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

pub fn classes(placed: usize, vertex: usize) {
    CLASSES[0].store(placed, Relaxed);
    CLASSES[1].store(vertex, Relaxed);
}

/// A piece's kind, by its buffer object's class; for the report only.
/// The class of placed buffers is also that of the title's plain buffer
/// objects whose bind has no vertex, index or constant bit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Placed = 0,
    VertexCopy = 1,
    Other = 2,
}

#[cfg(feature = "diagnostics")]
const KINDS: [&str; 3] = ["placed", "vertex copy", "other"];

fn kind_of(vtable: usize) -> Kind {
    if vtable != 0 && vtable == CLASSES[0].load(Relaxed) {
        Kind::Placed
    } else if vtable != 0 && vtable == CLASSES[1].load(Relaxed) {
        Kind::VertexCopy
    } else {
        Kind::Other
    }
}

struct Piece {
    /// Which making this is (a copy queued for an older one is dropped).
    id: u64,
    /// The slot of its buffer, its offset there and its bytes (on 256).
    slot: u32,
    offset: u64,
    len: u64,
    /// The system copy: the buffer object's memory, and the bytes it uses
    /// (count x stride).
    system: usize,
    used: usize,
    object: usize,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    bind: u16,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    kind: Kind,
    /// A program was declared to write it.
    written: bool,
    /// The chunks of its buffer it lies on, where the buffer is a reserved
    /// one: they keep their memory while this is held.
    span: Option<crate::sparse::Span>,
    /// A bind was answered from it (diagnostics).
    #[cfg(feature = "diagnostics")]
    bound: bool,
}

impl Piece {
    fn meets(&self, a: usize, b: usize) -> bool {
        self.system < b && a < self.system + self.used.max(1)
    }
}

/// A buffer of pieces: a large one (its free units) or one of its own.
struct Buffer {
    resource: ID3D12Resource,
    /// The slots it takes.
    slots: u32,
    /// A large buffer's free units: first unit → units, apart.
    free: Option<BTreeMap<u32, u32>>,
    /// A large buffer that is a reserved one: its memory follows its
    /// pieces' spans.
    sparse: Option<Arc<crate::sparse::Sparse>>,
}

/// Per-release post-live-list marker. `done` starts `false`; once every
/// `stage::Live` list active at release time has ended, the callback records
/// the post-live `STARTED` submission stamp in `started` and Release-stores
/// `done = true`. Separating `done` from `started` avoids any sentinel
/// collision at `0` or `u64::MAX`.
struct ListsEnd {
    done: AtomicBool,
    started: AtomicU64,
}

impl ListsEnd {
    fn new() -> Self {
        Self { done: AtomicBool::new(false), started: AtomicU64::new(0) }
    }
}

/// What waits for live lists to end and then for the submissions started by
/// that end to finish.
enum Rest {
    /// Units of a large buffer, with the chunks the piece held: a list
    /// recorded before the release may still read them.
    Units(u32, u32, u32, Option<crate::sparse::Span>),
    /// An own buffer's slots.
    Own(u32),
}

struct Upload {
    buffer: ID3D12Resource,
    data: *mut u8,
    used: u64,
    len: u64,
}

/// Objects removed from `State` during [`State::settle`] to be dropped
/// after releasing `STATE` and `SHADOWS` (and offloaded to `larp-reaper` on
/// the submit path).
#[allow(dead_code)]
enum SettledDrop {
    Span(crate::sparse::Span),
    Buffer(Buffer),
    Shadow(Arc<Shadow>),
}
// SAFETY: `ID3D12Resource`, `Sparse`, `Span`, and `Shadow` are free-threaded / Send.
unsafe impl Send for SettledDrop {}

#[derive(Default)]
struct State {
    /// By first slot.
    buffers: BTreeMap<u32, Buffer>,
    /// Slots taken, by any buffer.
    taken: Vec<bool>,
    /// By address.
    pieces: BTreeMap<u64, Piece>,
    /// By each [`REACH`] bytes of the arena its system copy meets (pieces'
    /// system ranges may meet each other's).
    by_system: crate::host::FastMap<usize, Vec<u64>>,
    /// A buffer object's piece.
    by_object: crate::host::FastMap<usize, u64>,
    /// What waits for submissions to finish, each stamped with its post-live
    /// `STARTED` submission number.
    resting: VecDeque<(u64, Rest)>,
    /// What waits for currently recording `stage::Live` command lists to end,
    /// in release order; once its marker is done, [`State::settle`] moves it
    /// into `resting` at the post-live submission stamp.
    held: VecDeque<(Arc<ListsEnd>, Rest)>,
    /// Copies waiting for the next submission, and their bytes.
    copies: Vec<crate::host::CopyUp>,
    bytes: u64,
    upload: Option<Upload>,
    next_id: u64,
    large_made: u64,
    own_made: u64,
}
// SAFETY: D3D12 objects are free-threaded; the upload mapping is written
// only by the thread that cut its range.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Lock-free mirrors of `State::copies` non-empty, whether any `State::held`
/// entry's live lists have ended since the last settle, and the earliest
/// `State::resting` submission number so [`take`] skips `STATE` when idle.
static HAS_COPIES: AtomicBool = AtomicBool::new(false);
static LISTS_ENDED: AtomicBool = AtomicBool::new(false);
static NEXT_REST: AtomicU64 = AtomicU64::new(u64::MAX);
/// Signalled when a submission took what waited.
static DRAINED: Condvar = Condvar::new();

/// Records the post-live `STARTED` submission stamp on `end` and raises
/// [`LISTS_ENDED`]. Runs outside `stage::ORDER` (and may run synchronously
/// inside [`State::release`] while `STATE` is held), so it MUST NEVER acquire
/// `STATE` or any other lock.
fn lists_ended(end: &ListsEnd) {
    // Write `started` before `done = true` (Release), then raise `LISTS_ENDED`
    // via an atomic RMW (`swap(true, Release)`) so concurrent callbacks from
    // different threads preserve the release sequence observed by
    // `LISTS_ENDED.swap(false, AcqRel)` in `State::settle`.
    end.started.store(crate::host::submissions().0, Relaxed);
    end.done.store(true, Ordering::Release);
    LISTS_ENDED.swap(true, Ordering::Release);
}

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host copy object of each slot (an own buffer's in each of its
/// slots), read at every bind without the state's lock.
static SHADOWS: RwLock<Vec<Option<Arc<Shadow>>>> = RwLock::new(Vec::new());

fn slot_of(address: u64) -> u32 {
    ((address - RANGE[0].load(Relaxed)) / LARGE) as u32
}

fn slot_address(slot: u32) -> u64 {
    RANGE[0].load(Relaxed) + u64::from(slot) * LARGE
}

impl State {
    /// The piece holding `address`.
    fn at(&self, address: u64) -> Option<(&u64, &Piece)> {
        self.pieces.range(..=address).next_back().filter(|(a, p)| address < **a + p.len.max(UNIT))
    }

    /// Live pieces whose system range meets `[a, b)`, by address.
    /// Use the address-ordered primary map when the query would look through
    /// far more system buckets than there are live pieces.
    fn meeting(&self, a: usize, b: usize) -> Vec<u64> {
        let first = a / REACH;
        let last = (b.max(a + 1) - 1) / REACH;
        if last > first && last - first >= self.pieces.len().saturating_mul(4) {
            return self
                .pieces
                .iter()
                .filter(|(_, p)| p.meets(a, b))
                .map(|(&address, _)| address)
                .collect();
        }
        let mut found = Vec::new();
        for part in first..=last {
            let Some(there) = self.by_system.get(&part) else { continue };
            // A spanning piece is already collected at the first queried bucket
            // it meets: the query's first bucket or its own first bucket.
            found.extend(there.iter().copied().filter(|address| {
                self.pieces
                    .get(address)
                    .is_some_and(|p| (part == first || part == p.system / REACH) && p.meets(a, b))
            }));
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    #[cfg(feature = "diagnostics")]
    fn has_meeting(&self, a: usize, b: usize) -> bool {
        let first = a / REACH;
        let last = (b.max(a + 1) - 1) / REACH;
        if last > first && last - first >= self.pieces.len().saturating_mul(4) {
            return self.pieces.values().any(|p| p.meets(a, b));
        }
        (first..=last).any(|part| {
            self.by_system.get(&part).is_some_and(|there| {
                there
                    .iter()
                    .any(|address| self.pieces.get(address).is_some_and(|p| p.meets(a, b)))
            })
        })
    }

    /// What waited for live lists to end and submissions to finish is free
    /// again. Returns detached buffers/spans/shadows so the caller drops them
    /// outside `STATE` and `SHADOWS`.
    fn settle(&mut self) -> Vec<SettledDrop> {
        // Clear the wakeup hint before checking `held`: any callback that
        // finishes during or after this pass raises `LISTS_ENDED` again.
        if LISTS_ENDED.swap(false, Ordering::AcqRel) {
            while self.held.front().is_some_and(|h| h.0.done.load(Ordering::Acquire)) {
                let Some((end, rest)) = self.held.pop_front() else { break };
                let started = end.started.load(Relaxed);
                self.resting.push_back((started, rest));
            }
        }
        let finished = crate::host::submissions().1;
        let mut dropped = Vec::new();
        while self.resting.front().is_some_and(|r| r.0 <= finished) {
            let Some((_, rest)) = self.resting.pop_front() else { break };
            add(SETTLED, 1);
            match rest {
                Rest::Units(slot, first, n, span) => {
                    if let Some(free) = self.buffers.get_mut(&slot).and_then(|b| b.free.as_mut()) {
                        give(free, first, n);
                    }
                    if let Some(span) = span {
                        dropped.push(SettledDrop::Span(span));
                    }
                }
                Rest::Own(slot) => {
                    if let Some(b) = self.buffers.remove(&slot) {
                        let mut shadows = SHADOWS.write().unwrap_or_else(|e| e.into_inner());
                        for s in slot..slot + b.slots {
                            self.taken[s as usize] = false;
                            if let Some(e) = shadows.get_mut(s as usize)
                                && let Some(old) = e.take()
                            {
                                dropped.push(SettledDrop::Shadow(old));
                            }
                        }
                        // Views staged there answer no more.
                        let start = slot_address(slot);
                        crate::descriptor::stage::changed(start, start + u64::from(b.slots) * LARGE);
                        // Lists not yet run that still hold the host copy
                        // keep the buffer; drop outside `STATE` and `SHADOWS`.
                        dropped.push(SettledDrop::Buffer(b));
                    }
                }
            }
        }
        NEXT_REST.store(self.resting.front().map_or(u64::MAX, |r| r.0), Ordering::Release);
        dropped
    }

    /// The first run of `n` free slots.
    fn free_slots(&self, n: u32) -> Option<u32> {
        let mut run = 0;
        for (i, &t) in self.taken.iter().enumerate() {
            run = if t { 0 } else { run + 1 };
            if run == n {
                return Some(i as u32 + 1 - n);
            }
        }
        None
    }

    /// Reserves `slots` contiguous free slots in `self.taken` without publishing
    /// `SHADOWS` or `self.buffers` yet so host buffer creation runs unlocked.
    fn reserve_slots(&mut self, slots: u32) -> Option<u32> {
        if self.taken.is_empty() {
            self.taken = vec![false; (RANGE[1].load(Relaxed) / LARGE) as usize];
        }
        let Some(slot) = self.free_slots(slots) else {
            add(NO_SLOT, 1);
            said_once(
                &SAID_SLOTS,
                "pieces: their address range is full; buffers made from now on are served from title memory (said once; counted)",
            );
            return None;
        };
        for s in slot..slot + slots {
            self.taken[s as usize] = true;
        }
        Some(slot)
    }

    /// Releases previously reserved slots in `self.taken` after an unlocked
    /// buffer creation failure.
    fn unreserve_slots(&mut self, slot: u32, slots: u32) {
        for s in slot..slot + slots {
            if let Some(t) = self.taken.get_mut(s as usize) {
                *t = false;
            }
        }
    }

    /// Publishes a host buffer created outside `STATE` into `SHADOWS` and
    /// `self.buffers` for previously reserved slots `[slot, slot + slots)`.
    /// Returns the `Arc<Shadow>` handle so any last drop happens outside `STATE`.
    fn publish_buffer(&mut self, slot: u32, slots: u32, large: bool, made: MadeBuffer) -> Arc<Shadow> {
        let start = slot_address(slot);
        {
            let mut shadows = SHADOWS.write().unwrap_or_else(|e| e.into_inner());
            for s in slot..slot + slots {
                debug_assert!(self.taken[s as usize]);
                if let Some(e) = shadows.get_mut(s as usize) {
                    debug_assert!(e.is_none());
                    *e = Some(made.shadow.clone());
                }
            }
            crate::descriptor::stage::changed(start, start + u64::from(slots) * LARGE);
        }
        let free = large.then(|| BTreeMap::from([(0, UNITS)]));
        self.buffers.insert(
            slot,
            Buffer { resource: made.resource, slots, free, sparse: made.sparse },
        );
        if large {
            self.large_made += 1;
            add(LARGE_MADE, 1);
        } else {
            self.own_made += 1;
            add(OWN_MADE, 1);
        }
        made.shadow
    }

    /// Claims units or reserves slots under `STATE` without calling into D3D12
    /// or `crate::sparse::SPARSE` (`all_chunks_present` is lock-free).
    fn plan_room(&mut self, plen: u64) -> Option<RoomPlan> {
        if plen > OWN {
            let size = (plen + TAIL).next_multiple_of(1 << 16);
            let slots = size.div_ceil(LARGE) as u32;
            let slot = self.reserve_slots(slots)?;
            return Some(RoomPlan::NewBuffer { slot, slots, size, large: false, n: 0 });
        }
        let n = (plen / UNIT) as u32;
        let chosen = choose_free_slot(
            self.buffers.iter().filter_map(|(&slot, b)| b.free.as_ref().map(|f| (slot, f))),
            n,
            |slot, first| {
                self.buffers
                    .get(&slot)
                    .and_then(|b| b.sparse.as_ref())
                    .is_none_or(|sparse| sparse.all_chunks_present(u64::from(first) * UNIT, plen))
            },
        );
        match chosen {
            Some((slot, first)) => {
                let b = self.buffers.get_mut(&slot)?;
                let free = b.free.as_mut()?;
                take_at(free, first, n)?;
                match &b.sparse {
                    Some(sparse) => Some(RoomPlan::ExistingSparse { slot, first, n, sparse: sparse.clone() }),
                    None => Some(RoomPlan::Ready { slot, offset: u64::from(first) * UNIT }),
                }
            }
            None => {
                let slot = self.reserve_slots(1)?;
                Some(RoomPlan::NewBuffer { slot, slots: 1, size: LARGE, large: true, n })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_piece(
        &mut self,
        slot: u32,
        offset: u64,
        plen: u64,
        span: Option<crate::sparse::Span>,
        object: usize,
        vtable: usize,
        system: usize,
        len: usize,
        bind: u16,
        kind: Kind,
    ) -> (u64, u64) {
        #[cfg(not(feature = "diagnostics"))]
        let _ = vtable;
        let meeting = self.meeting(system, system + len.max(1));
        if !meeting.is_empty() {
            add(OVER_LIVE, 1);
            let twice: usize = meeting
                .iter()
                .filter_map(|a| self.pieces.get(a))
                .map(|p| (system + len).min(p.system + p.used).saturating_sub(system.max(p.system)))
                .max()
                .unwrap_or(0);
            add(OVER_BYTES, twice as u64);
            #[cfg(feature = "diagnostics")]
            for old in &meeting {
                if let Some(p) = self.pieces.get(old) {
                    made_over(*old, p, self.next_id, object, vtable, system, len, bind);
                }
            }
        }
        let address = slot_address(slot) + offset;
        self.next_id += 1;
        let id = self.next_id;
        self.pieces.insert(
            address,
            Piece {
                id,
                slot,
                offset,
                len: plen,
                system,
                used: len,
                object,
                bind,
                kind,
                written: false,
                span,
                #[cfg(feature = "diagnostics")]
                bound: false,
            },
        );
        for part in system / REACH..=(system + len.max(1) - 1) / REACH {
            self.by_system.entry(part).or_default().push(address);
        }
        self.by_object.insert(object, address);
        (address, id)
    }

    /// The piece at `address` is released: its staged views end
    /// (`crate::descriptor::stage::left`), and its space, sparse span, or own
    /// buffer slot waits first for every `stage::Live` list active now to end
    /// and then for all submissions started by that end to finish.
    fn release(&mut self, address: u64) {
        let Some(p) = self.pieces.remove(&address) else { return };
        crate::descriptor::stage::left(address, address + p.len.max(1));
        for part in p.system / REACH..=(p.system + p.used.max(1) - 1) / REACH {
            if let Some(there) = self.by_system.get_mut(&part) {
                there.retain(|&a| a != address);
                if there.is_empty() {
                    self.by_system.remove(&part);
                }
            }
        }
        if self.by_object.get(&p.object) == Some(&address) {
            self.by_object.remove(&p.object);
        }
        let own = self.buffers.get(&p.slot).is_some_and(|b| b.free.is_none());
        let rest = if own { Rest::Own(p.slot) } else { Rest::Units(p.slot, (p.offset / UNIT) as u32, (p.len / UNIT) as u32, p.span) };
        let end = Arc::new(ListsEnd::new());
        self.held.push_back((end.clone(), rest));
        crate::descriptor::stage::after_live_lists(Box::new(move || lists_ended(&end)));
    }

    /// `len` bytes of upload memory, cut from the current upload buffer, or
    /// what must be made first. `made`, memory made for an earlier `Want`
    /// of the same `len`: a buffer of its own is taken; an upload buffer
    /// replaces the current one only if that still lacks room. What is not
    /// used any more (the made buffer, or the one it replaced) is handed
    /// back, to be let go after the lock.
    fn cut(&mut self, len: u64, made: Option<Made>) -> Result<(Cut, Option<Made>), Want> {
        let (_, own_upload) = upload_sizes(crate::cardmem::small_card());
        if len > own_upload {
            return match made {
                Some(Made::Own(buffer, data)) => Ok(((buffer, 0, data), None)),
                _ => Err(Want::Own(len)),
            };
        }
        let len16 = len.next_multiple_of(16);
        let spare = if self.upload.as_ref().is_none_or(|a| a.used + len16 > a.len) {
            match made {
                Some(Made::Upload(a)) if len16 <= a.len => self.upload.replace(a).map(Made::Upload),
                _ => return Err(Want::Upload),
            }
        } else {
            made
        };
        let a = self.upload.as_mut().ok_or(Want::Upload)?;
        let at = a.used;
        a.used += len16;
        // SAFETY: inside the upload buffer's mapping (`a.len` bytes).
        Ok(((a.buffer.clone(), at, unsafe { a.data.add(at as usize) }), spare))
    }
}

/// Upload memory a cut lacks ([`State::cut`]): a buffer of its own of that
/// many bytes, or a new upload buffer.
enum Want {
    Own(u64),
    Upload,
}

/// Upload memory made for a [`Want`], with no lock held ([`make_upload`]).
enum Made {
    Own(ID3D12Resource, *mut u8),
    Upload(Upload),
}

/// A cut of upload memory: the buffer, the offset in it, where the CPU
/// writes the bytes.
type Cut = (ID3D12Resource, u64, *mut u8);

/// The upload memory `want` asks for. Called with no lock held: a creation
/// is a driver call.
fn make_upload(want: Want) -> Option<Made> {
    let host = crate::host::host()?;
    Some(match want {
        Want::Own(len) => {
            let (buffer, data) = host.upload_buffer(crate::hostmem::Pool::Upload, len)?;
            Made::Own(buffer, data)
        }
        Want::Upload => {
            let (upload_len, _) = upload_sizes(crate::cardmem::small_card());
            let (buffer, data) = host.upload_buffer(crate::hostmem::Pool::Upload, upload_len)?;
            crate::host::name(&buffer, || "the pieces' upload memory".into());
            Made::Upload(Upload { buffer, data, used: 0, len: upload_len })
        }
    })
}

/// `len` bytes of upload memory: the buffer, the offset in it, where the
/// CPU writes them. `STATE` protects the table only: memory to be made (a
/// new upload buffer, or a buffer of its own over [`OWN_UPLOAD`]) is made
/// with the lock let go ([`make_upload`]), so that a submission's [`take`]
/// is not held up by a creation; then the lock is taken again and the cut
/// made with the new memory, which replaces the current buffer only if that
/// still lacks room (another cut may have made one meanwhile; the spare is
/// let go after the lock).
fn upload(len: u64) -> Option<Cut> {
    let want = {
        let mut g = state();
        match g.get_or_insert_with(State::default).cut(len, None) {
            Ok((cut, _)) => return Some(cut),
            Err(want) => want,
        }
    };
    let made = make_upload(want)?;
    let mut g = state();
    let (cut, spare) = g.get_or_insert_with(State::default).cut(len, Some(made)).ok()?;
    drop(g);
    drop(spare);
    Some(cut)
}

/// Removes `n` units starting at `first` from `free`, leaving any tail.
fn take_at(free: &mut BTreeMap<u32, u32>, first: u32, n: u32) -> Option<u32> {
    let len = free.remove(&first)?;
    debug_assert!(len >= n);
    if len > n {
        free.insert(first + n, len - n);
    }
    Some(first)
}

/// Picks the first free run of at least `n` units satisfying `ready` (already-mapped
/// sparse chunks), falling back to the first sufficiently large free run otherwise.
fn choose_free_slot<'a>(
    buffers: impl IntoIterator<Item = (u32, &'a BTreeMap<u32, u32>)>,
    n: u32,
    mut ready: impl FnMut(u32, u32) -> bool,
) -> Option<(u32, u32)> {
    let mut fallback = None;
    for (slot, free) in buffers {
        for (&first, &run_len) in free {
            if run_len < n {
                continue;
            }
            if fallback.is_none() {
                fallback = Some((slot, first));
            }
            if ready(slot, first) {
                return Some((slot, first));
            }
        }
    }
    fallback
}

/// Units `[first, first + n)` free again, joined with their neighbours.
fn give(free: &mut BTreeMap<u32, u32>, mut first: u32, mut n: u32) {
    if let Some((&a, &len)) = free.range(..first).next_back()
        && a + len == first
    {
        free.remove(&a);
        first = a;
        n += len;
    }
    if let Some(&len) = free.get(&(first + n)) {
        free.remove(&(first + n));
        n += len;
    }
    free.insert(first, n);
}

static SAID_SLOTS: std::sync::Once = std::sync::Once::new();
static SAID_BUFFER: std::sync::Once = std::sync::Once::new();
static SAID_UPLOAD: std::sync::Once = std::sync::Once::new();

fn said_once(once: &'static std::sync::Once, text: &'static str) {
    once.call_once(|| tracing::warn!("{text}"));
}

/// Host buffer objects created outside `STATE` for a reserved slot run.
struct MadeBuffer {
    resource: ID3D12Resource,
    shadow: Arc<Shadow>,
    sparse: Option<Arc<crate::sparse::Sparse>>,
}

/// Work planned under `STATE` before unlocking for D3D12 buffer / sparse chunk creation.
enum RoomPlan {
    /// Units already claimed in an existing whole large buffer; no unlocked work needed.
    Ready { slot: u32, offset: u64 },
    /// Units `[first, first + n)` claimed in an existing reserved large buffer;
    /// caller maps its chunks via `sparse.span` outside `STATE`.
    ExistingSparse { slot: u32, first: u32, n: u32, sparse: Arc<crate::sparse::Sparse> },
    /// Contiguous slots `[slot, slot + slots)` reserved in `State::taken`;
    /// caller creates the host buffer (and maps chunks if `large` + reserved) outside `STATE`.
    NewBuffer { slot: u32, slots: u32, size: u64, large: bool, n: u32 },
}

/// Creates a large (reserved when supported) or own (committed) buffer outside `STATE`.
fn make_host_buffer(slot: u32, size: u64, large: bool) -> Option<MadeBuffer> {
    let host = crate::host::host()?;
    // A large buffer is a reserved one where the host can (module
    // comment): in the common state, as a committed one is.
    let sparse = if large {
        let sparse = crate::sparse::Sparse::new(
            size,
            geometry_chunk_bytes(),
            windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATE_COMMON,
            crate::sparse::Class::Geometry,
        );
        if sparse.is_none() {
            crate::sparse::whole(crate::sparse::Class::Geometry);
        }
        sparse
    } else {
        None
    };
    let resource = match &sparse {
        Some(s) => {
            crate::host::note_buffer("streamed geometry's pieces, reserved", s.resource(), size);
            Some(s.resource().clone())
        }
        None => host.uav_buffer(crate::hostmem::Pool::Geometry, size),
    };
    let resource = resource?;
    let start = slot_address(slot);
    crate::host::name(&resource, || {
        format!("pieces {start:#x}+{size:#x}, {}", if large { "large" } else { "a piece's own" })
    });
    let shadow = Arc::new(Shadow::pieces(resource.clone(), start, size));
    Some(MadeBuffer { resource, shadow, sparse })
}

#[allow(clippy::too_many_arguments)]
fn make_with(
    object: usize,
    vtable: usize,
    system: usize,
    len: usize,
    bind: u16,
    kind: Kind,
    plen: u64,
    make_buf: impl FnOnce(u32, u64, bool) -> Option<MadeBuffer>,
    make_span: impl FnOnce(&Arc<crate::sparse::Sparse>, u64, u64) -> Option<crate::sparse::Span>,
) -> Option<(u64, u64)> {
    let (settled_drop, step) = {
        let mut g = state();
        let s = g.get_or_insert_with(State::default);
        let settled_drop = s.settle();
        // The same object made again with no end between: its piece is
        // not the title's any more.
        if let Some(&old) = s.by_object.get(&object) {
            s.release(old);
            add(REMADE, 1);
        }
        match s.plan_room(plen) {
            Some(RoomPlan::Ready { slot, offset }) => {
                let placed = s.insert_piece(slot, offset, plen, None, object, vtable, system, len, bind, kind);
                (settled_drop, Ok(placed))
            }
            Some(plan) => (settled_drop, Err(Some(plan))),
            None => {
                add(REFUSED, 1);
                (settled_drop, Err(None))
            }
        }
    };
    if !settled_drop.is_empty() {
        crate::host::reap_now(0, settled_drop);
    }
    let plan = match step {
        Ok(placed) => return Some(placed),
        Err(Some(plan)) => plan,
        Err(None) => return None,
    };

    match plan {
        RoomPlan::Ready { .. } => unreachable!(),
        RoomPlan::ExistingSparse { slot, first, n, sparse } => {
            let offset = u64::from(first) * UNIT;
            let span = make_span(&sparse, offset, plen);
            drop(sparse);
            let mut g = state();
            let s = g.get_or_insert_with(State::default);
            let Some(span) = span else {
                if let Some(free) = s.buffers.get_mut(&slot).and_then(|b| b.free.as_mut()) {
                    give(free, first, n);
                }
                add(NO_BUFFER, 1);
                add(REFUSED, 1);
                return None;
            };
            if let Some(&old) = s.by_object.get(&object) {
                s.release(old);
                add(REMADE, 1);
            }
            Some(s.insert_piece(slot, offset, plen, Some(span), object, vtable, system, len, bind, kind))
        }
        RoomPlan::NewBuffer { slot, slots, size, large, n } => {
            let Some(made) = make_buf(slot, size, large) else {
                let mut g = state();
                let s = g.get_or_insert_with(State::default);
                s.unreserve_slots(slot, slots);
                add(NO_BUFFER, 1);
                said_once(
                    &SAID_BUFFER,
                    "pieces: no buffer on the card for more pieces; buffers made from now on are served from title memory (said once; counted)",
                );
                add(REFUSED, 1);
                return None;
            };
            let span_result = if large {
                match &made.sparse {
                    Some(sparse) => match make_span(sparse, 0, plen) {
                        Some(span) => Ok(Some(span)),
                        None => Err(()),
                    },
                    None => Ok(None),
                }
            } else {
                Ok(None)
            };
            let shadow_keep;
            let mut unused_span = None;
            let placed = {
                let mut g = state();
                let s = g.get_or_insert_with(State::default);
                shadow_keep = s.publish_buffer(slot, slots, large, made);
                match span_result {
                    Err(()) => {
                        add(NO_BUFFER, 1);
                        add(REFUSED, 1);
                        None
                    }
                    Ok(span) => {
                        let claimed = !large
                            || s.buffers
                                .get_mut(&slot)
                                .and_then(|b| b.free.as_mut())
                                .and_then(|f| take_at(f, 0, n))
                                .is_some();
                        if !claimed {
                            unused_span = span;
                            add(NO_BUFFER, 1);
                            add(REFUSED, 1);
                            None
                        } else {
                            if let Some(&old) = s.by_object.get(&object) {
                                s.release(old);
                                add(REMADE, 1);
                            }
                            Some(s.insert_piece(slot, 0, plen, span, object, vtable, system, len, bind, kind))
                        }
                    }
                }
            };
            drop(unused_span);
            drop(shadow_keep);
            placed
        }
    }
}

/// The title creates buffer object `object` (its vtable `vtable`, bind
/// `bind`) over `len` bytes of memory at `system` (`gbuf_create_resource`,
/// replaced by the front end). Memory in the arena gets a piece: its
/// address, which the object's +0x38 holds from now on, its bytes as they
/// are now on their way up. None for memory outside the arena, and
/// (counted) when the card or the range has no room: the buffer is then
/// served from title memory as any other.
pub fn make(object: usize, vtable: usize, system: usize, len: usize, bind: u16) -> Option<u64> {
    if RANGE[1].load(Relaxed) == 0 {
        return None;
    }
    if !crate::pager::in_arena(system, len.max(1)) {
        // The object was made before, over memory in the arena, and not
        // ended since: that piece is not its any more.
        if let Some(s) = state().as_mut()
            && let Some(old) = s.by_object.get(&object).copied()
        {
            s.release(old);
            add(REMADE, 1);
        }
        return None;
    }
    let _zone = larp_tracy::zone!("pieces: made");
    #[cfg(feature = "diagnostics")]
    let began = std::time::Instant::now();
    let kind = kind_of(vtable);
    let plen = (len as u64).max(1).next_multiple_of(UNIT);
    let (address, id) = make_with(
        object,
        vtable,
        system,
        len,
        bind,
        kind,
        plen,
        make_host_buffer,
        |sparse, offset, plen| sparse.span(offset, plen),
    )?;
    add(MADE + kind as usize, 1);
    #[cfg(feature = "diagnostics")]
    made_bind(bind, kind, vtable);
    go_up(address, id, system, len, 0);
    add(MADE_BYTES, len as u64);
    #[cfg(feature = "diagnostics")]
    add(MADE_US, began.elapsed().as_micros() as u64);
    Some(address)
}

/// The piece made at `address` was not used after all (the title's
/// creation failed after it): released at once.
pub fn unmade(address: u64) {
    let mut g = state();
    if let Some(s) = g.as_mut() {
        s.release(address);
    }
}

/// The title ends buffer object `object`, whose memory is at `system`
/// (`gbuf_release`, before it runs): its piece is released. An object in
/// the arena with no piece is counted (one refused a piece, or one over a
/// piece's address: the compute graph's).
pub fn ended(object: usize, system: usize) {
    if RANGE[1].load(Relaxed) == 0 {
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    match s.by_object.get(&object).copied() {
        Some(address) => {
            s.release(address);
            add(ENDED, 1);
        }
        None if crate::pager::in_arena(system, 1) => add(ENDED_NO_PIECE, 1),
        None => {}
    }
}

/// `len` bytes of the system copy at `system` go up to `at` bytes into the
/// piece `id` at `address`, queued for the next submission; dropped if the
/// piece is gone by then.
fn go_up(address: u64, id: u64, system: usize, len: usize, at: u64) {
    if len == 0 {
        return;
    }
    wait_for_room(len as u64);
    let upload = upload(len as u64);
    let Some((buffer, offset, data)) = upload else {
        add(NO_UPLOAD, 1);
        said_once(&SAID_UPLOAD, "pieces: no upload memory; a piece's bytes did not go up (said once; counted)");
        release_room(state(), len as u64);
        return;
    };
    // SAFETY: the upload memory cut for these `len` bytes.
    let into = unsafe { std::slice::from_raw_parts_mut(data, len) };
    if !crate::host::read_title(system as *const u8, into) {
        add(UNREADABLE, 1);
    }
    let mut g = state();
    let s = g.get_or_insert_with(State::default);
    let Some(to) = s.pieces.get(&address).filter(|p| p.id == id).and_then(|p| Some((s.buffers.get(&p.slot)?.resource.clone(), p.offset)))
    else {
        release_room(g, len as u64);
        return;
    };
    let (to, offset_in) = to;
    s.copies.push(crate::host::CopyUp {
        class: crate::host::CopyClass::Pieces,
        to,
        from: buffer,
        offset,
        at: offset_in + at,
        len: len as u64,
    });
    HAS_COPIES.store(true, Ordering::Release);
}

/// Waits, if upload bytes over the bound wait for a submission, until one
/// took them (at most a second, counted); then counts `len` with them.
fn wait_for_room(len: u64) {
    let mut g = state();
    let busy = |g: &Option<State>| g.as_ref().is_some_and(|s| s.bytes > 0 && s.bytes + len > MOST);
    if busy(&g) {
        add(WAITS, 1);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while busy(&g) {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                add(WAIT_TIMEOUTS, 1);
                break;
            }
            g = DRAINED.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
    g.get_or_insert_with(State::default).bytes += len;
}

/// Gives back the `len` bytes [`wait_for_room`] counted for a copy that was
/// given up (no upload memory, or its piece gone before queueing) and wakes
/// waiters so they do not sleep out the 1 s timeout when room is free.
fn release_room(mut g: std::sync::MutexGuard<'static, Option<State>>, len: u64) {
    let Some(s) = g.as_mut() else { return };
    s.bytes = s.bytes.saturating_sub(len);
    drop(g);
    DRAINED.notify_all();
}

/// The copies waiting for the submission about to start (`Host::pieces_send`,
/// ahead of its lists).
pub(crate) fn take() -> Vec<crate::host::CopyUp> {
    if !HAS_COPIES.load(Ordering::Acquire)
        && !LISTS_ENDED.load(Ordering::Acquire)
        && NEXT_REST.load(Ordering::Acquire) > crate::host::submissions().1
    {
        return Vec::new();
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return Vec::new() };
    let settled_drop = s.settle();
    let copies = std::mem::take(&mut s.copies);
    HAS_COPIES.store(false, Ordering::Release);
    // Only subtract the taken copies' bytes: in-flight `go_up` calls reading
    // into upload memory outside the lock stay counted until queued or released.
    let had: u64 = copies.iter().map(|c| c.len).sum();
    s.bytes = s.bytes.saturating_sub(had);
    drop(g);
    if !settled_drop.is_empty() {
        crate::host::reap_now(0, settled_drop);
    }
    if had != 0 {
        DRAINED.notify_all();
    }
    copies
}

/// The title finished writing a vertex copy whose vertex buffer uses `len`
/// bytes at `system` (`crate::streamed::filled`): those bytes of its pieces
/// go up again.
pub(crate) fn filled(system: usize, len: usize) {
    if RANGE[1].load(Relaxed) == 0 || len == 0 {
        return;
    }
    let found: Vec<(u64, u64, usize, usize, u64)> = {
        let mut g = state();
        let Some(s) = g.as_mut() else { return };
        let (a, b) = (system, system + len);
        let meeting = s.meeting(a, b);
        meeting
            .into_iter()
            .filter_map(|address| {
                let p = s.pieces.get_mut(&address)?;
                #[cfg(feature = "diagnostics")]
                if p.bound {
                    add(FILLED_BOUND, 1);
                    p.bound = false;
                }
                let from = a.max(p.system);
                let to = b.min(p.system + p.used);
                (to > from).then(|| (address, p.id, from, to - from, (from - p.system) as u64))
            })
            .collect()
    };
    if found.is_empty() {
        add(FILLS_NO_PIECE, 1);
    }
    for (address, id, from, n, at) in found {
        go_up(address, id, from, n, at);
        add(FILLS, 1);
        add(FILL_BYTES, n as u64);
    }
}

/// The streaming allocator takes the memory `[system, system + len)` back
/// (`crate::pager`): the pieces whose system copies meet it are released.
pub(crate) fn released(system: usize, len: usize) {
    if RANGE[1].load(Relaxed) == 0 {
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    for address in s.meeting(system, system + len.max(1)) {
        s.release(address);
        add(RELEASED, 1);
    }
}

/// The host copy object of the buffer that holds `address`, a piece's
/// address (`crate::shadow` `found`, before anything else); None outside the
/// range or in a slot with no buffer.
#[track_caller]
pub(crate) fn answer(address: u64) -> Option<Arc<Shadow>> {
    if !holds(address, 1) {
        return None;
    }
    let shadow = SHADOWS.read().unwrap_or_else(|e| e.into_inner()).get(slot_of(address) as usize)?.clone();
    #[cfg(feature = "diagnostics")]
    {
        ANSWERED.note(std::panic::Location::caller(), 1);
        if let Some(s) = state().as_mut()
            && let Some(address) = s.at(address).map(|(a, _)| *a)
            && let Some(p) = s.pieces.get_mut(&address)
        {
            p.bound = true;
        }
    }
    shadow
}

/// Diagnostics: an address of the arena reached the card with no piece
/// behind it (`crate::shadow` `found`): answered as any title memory, and
/// counted with its asker.
#[cfg(feature = "diagnostics")]
pub(crate) fn arena_asked(address: u64, at: &'static std::panic::Location<'static>) {
    ARENA_ASKERS.note(at, 1);
    let mut first = FIRST_ARENA.lock().unwrap_or_else(|e| e.into_inner());
    if first.len() < 8 && !first.contains(&(address >> 16)) {
        first.push(address >> 16);
    }
}

/// The system copy of piece address `address`: where the CPU finds the
/// bytes the piece was made from. None for an address with no live piece.
pub fn system(address: u64) -> Option<u64> {
    if !holds(address, 1) {
        return None;
    }
    let g = state();
    let (a, p) = g.as_ref()?.at(address)?;
    Some(p.system as u64 + (address - a))
}

/// Who reads at an address it was given ([`readable`]).
#[derive(Clone, Copy)]
pub(crate) enum Reader {
    /// A fill of constants or of a list's scratch memory (`HostList::defer_fill`).
    Fill = 0,
    /// A table's constant view off 256 bytes inside a piece (`crate::draw`).
    Constants = 1,
    /// Rectangle expansion (`crate::draw`).
    Rects = 2,
    /// The ray-tracing input's vertex header (`crate::rt`).
    Header = 3,
    /// The packed indices of format 53 (`crate::bvh`).
    PackedIndices = 4,
    /// A `Map` of a resource object at a piece (`crate::resource`).
    Map = 5,
}

#[cfg(feature = "diagnostics")]
const READERS: [&str; 6] = ["fills", "constant views", "rectangles", "vertex headers", "packed indices", "maps"];

/// Where the layer reads `[at, at + len)` (an address it was given): a
/// piece's system copy for a piece's address (counted by reader, and apart
/// where a program was declared to write the piece: its bytes on the card
/// are not the system copy's), else `at`.
pub(crate) fn readable(at: u64, len: u64, reader: Reader) -> u64 {
    if !holds(at, len) {
        return at;
    }
    let g = state();
    let Some((a, p)) = g.as_ref().and_then(|s| s.at(at)) else {
        add(READ_NO_PIECE, 1);
        return at;
    };
    add(READS + reader as usize, 1);
    if p.written {
        add(READS_WRITTEN + reader as usize, 1);
    }
    p.system as u64 + (at - a)
}

/// [`readable`] for a piece no program was declared to write: None for
/// the address of one that was (its bytes on the card are not the system
/// copy's).
pub(crate) fn readable_unwritten(at: u64, len: u64, reader: Reader) -> Option<u64> {
    if !holds(at, len) {
        return Some(at);
    }
    let g = state();
    let Some((a, p)) = g.as_ref().and_then(|s| s.at(at)) else {
        add(READ_NO_PIECE, 1);
        return Some(at);
    };
    if p.written {
        return None;
    }
    add(READS + reader as usize, 1);
    Some(p.system as u64 + (at - a))
}

/// Shaders were declared to write `[address, address + len)`, piece
/// addresses (`Shadow::gpu_writes`): the piece is the GPU's from now on.
/// Counted by asker, kind and bind.
#[track_caller]
pub(crate) fn gpu_written(address: u64, len: u64) {
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    let Some(a) = s.at(address).map(|(a, _)| *a) else {
        add(WRITES_NO_PIECE, 1);
        return;
    };
    let Some(p) = s.pieces.get_mut(&a) else { return };
    p.written = true;
    #[cfg(feature = "diagnostics")]
    {
        WRITERS.note(std::panic::Location::caller(), 1);
        add(WRITES + p.kind as usize, 1);
        add(WRITE_BYTES, len);
        let bind = p.bind;
        drop(g);
        let mut binds = WRITE_BINDS.lock().unwrap_or_else(|e| e.into_inner());
        *binds.entry(bind).or_default() += 1;
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = len;
}

/// A write the layer would make itself at a piece's address.
#[derive(Clone, Copy)]
pub(crate) enum Refused {
    /// The ray-tracing post-build size (`crate::rt`).
    PostBuild = 0,
    /// A list's write of a value (`crate::list` `defer_write_on`).
    ListWrite = 1,
    /// A title copy made in memory, to or from a piece (`crate::host`
    /// `copy_mapped`).
    TitleCopy = 2,
}

const REFUSALS: [&str; 3] = ["post-build sizes", "list writes", "title copies in memory"];

/// A write at a piece's address is refused: counted, the first of each
/// kind said.
pub(crate) fn refused(what: Refused, at: u64, len: u64) {
    add(REFUSED_WRITES + what as usize, 1);
    static SAID: [std::sync::Once; 3] = [const { std::sync::Once::new() }; 3];
    SAID[what as usize].call_once(|| {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            len,
            "pieces: a write of the layer's own at a piece's address is refused ({}; said once per kind, counted)",
            REFUSALS[what as usize]
        )
    });
}

/// A write of ours into title memory the layer makes for the card's work.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
pub(crate) enum Ours {
    /// A list's bottom-of-pipe write (`crate::queue`).
    BottomOfPipe = 0,
    /// A title copy carried out in memory (`crate::host` `copy_mapped`).
    TitleCopy = 1,
}

/// Diagnostics: a write of ours into `[at, at + len)` that meets a live
/// piece's system copy is counted (none expected: the piece does not see
/// it).
#[cfg(feature = "diagnostics")]
pub(crate) fn ours(at: usize, len: usize, kind: Ours) {
    if RANGE[1].load(Relaxed) == 0 || !crate::pager::in_arena(at, len.max(1)) {
        return;
    }
    let meets = state().as_ref().is_some_and(|s| s.has_meeting(at, at + len.max(1)));
    if meets {
        add(OURS + kind as usize, 1);
    }
}

/// The compute graph's source object `object` (`gbuf_uav_alias_slot_create_q`,
/// replaced by the front end) asks for `size` bytes over its buffer: its
/// piece's address, the memory the title's new buffer is made at. None
/// (counted) for a source with no piece; a size past the piece's end is
/// counted and the piece's address given.
pub fn alias_source(object: usize, size: u64) -> Option<u64> {
    if RANGE[1].load(Relaxed) == 0 {
        return None;
    }
    let g = state();
    let s = g.as_ref()?;
    let Some(&address) = s.by_object.get(&object) else {
        add(ALIAS_NO_PIECE, 1);
        return None;
    };
    if s.at(address).is_some_and(|(a, p)| address - a + size > p.len) {
        add(ALIAS_PAST_END, 1);
    }
    Some(address)
}

/// Diagnostics: the ray-tracing input reads the 32 bytes before the vertex
/// buffer at `vb` from `header` (`crate::rt`): counted when `vb` is a
/// piece's and the header lies outside that piece (the format's header is
/// shorter than the input reads).
pub(crate) fn header(header: u64, vb: u64) {
    if !holds(vb, 1) {
        return;
    }
    let g = state();
    let Some(s) = g.as_ref() else { return };
    let same = match (s.at(header), s.at(vb)) {
        (Some((a, _)), Some((b, _))) => a == b,
        _ => false,
    };
    if !same {
        add(HEADER_OUTSIDE, 1);
    }
}

// ---- counts (diagnostics) ----

mod at {
    pub(super) const MADE: usize = 0; // by kind, 3
    pub(super) const MADE_BYTES: usize = 3;
    #[cfg(feature = "diagnostics")]
    pub(super) const MADE_US: usize = 4;
    pub(super) const OVER_LIVE: usize = 5;
    pub(super) const REFUSED: usize = 6;
    pub(super) const NO_SLOT: usize = 7;
    pub(super) const NO_BUFFER: usize = 8;
    pub(super) const LARGE_MADE: usize = 9;
    pub(super) const OWN_MADE: usize = 10;
    pub(super) const RELEASED: usize = 11;
    pub(super) const SETTLED: usize = 12;
    pub(super) const FILLS: usize = 13;
    pub(super) const FILL_BYTES: usize = 14;
    pub(super) const FILLS_NO_PIECE: usize = 15;
    #[cfg(feature = "diagnostics")]
    pub(super) const FILLED_BOUND: usize = 16;
    pub(super) const NO_UPLOAD: usize = 17;
    pub(super) const UNREADABLE: usize = 18;
    pub(super) const WAITS: usize = 19;
    pub(super) const WAIT_TIMEOUTS: usize = 20;
    pub(super) const READS: usize = 21; // by reader, 6
    pub(super) const READS_WRITTEN: usize = 27; // by reader, 6
    pub(super) const READ_NO_PIECE: usize = 33;
    #[cfg(feature = "diagnostics")]
    pub(super) const WRITES: usize = 34; // by kind, 3
    #[cfg(feature = "diagnostics")]
    pub(super) const WRITE_BYTES: usize = 37;
    pub(super) const WRITES_NO_PIECE: usize = 38;
    pub(super) const REFUSED_WRITES: usize = 39; // by kind, 3
    #[cfg(feature = "diagnostics")]
    pub(super) const OURS: usize = 42; // by kind, 2
    pub(super) const ALIAS_NO_PIECE: usize = 44;
    pub(super) const ALIAS_PAST_END: usize = 45;
    pub(super) const HEADER_OUTSIDE: usize = 46;
    #[cfg(feature = "diagnostics")]
    pub(super) const VERTEX_CONSTANT: usize = 47;
    pub(super) const UPLOADED: usize = 48;
    pub(super) const UPLOADED_BYTES: usize = 49;
    pub(super) const REMADE: usize = 50;
    pub(super) const OVER_BYTES: usize = 51;
    pub(super) const ENDED: usize = 52;
    pub(super) const ENDED_NO_PIECE: usize = 53;
    pub(super) const COPY_WAITS: usize = 54;
    pub(super) const RECTS_GONE: usize = 55;
    pub(super) const COUNTS: usize = 56;
}
use at::*;

static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

#[inline]
fn add(i: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    FRAME[i].fetch_add(n, Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (i, n, &FRAME);
}

/// The copy queue was told to wait for tile mappings of the pieces'
/// buffers before a submission's copies (`Host::copies_behind_tiles`).
pub(crate) fn copies_waited() {
    add(COPY_WAITS, 1);
}

/// The rectangle expansion found a piece's system copy gone at submission
/// (`crate::draw`): its vertices were zeroed.
pub(crate) fn rects_gone() {
    add(RECTS_GONE, 1);
}

/// The copies a submission sent up (`Host::pieces_send`).
pub(crate) fn sent(copies: &[crate::host::CopyUp]) {
    add(UPLOADED, copies.len() as u64);
    add(UPLOADED_BYTES, copies.iter().map(|c| c.len).sum());
}

/// Counts by where in our code they were asked: the place (a `&'static
/// Location` as an address, 0 while free) and its count. No lock.
#[cfg(feature = "diagnostics")]
struct Askers([(AtomicUsize, AtomicU64); 32]);

#[cfg(feature = "diagnostics")]
impl Askers {
    const fn new() -> Askers {
        Askers([const { (AtomicUsize::new(0), AtomicU64::new(0)) }; 32])
    }

    fn note(&self, at: &'static std::panic::Location<'static>, n: u64) {
        let key = std::ptr::from_ref(at) as usize;
        for slot in &self.0 {
            let held = slot.0.load(Relaxed);
            let ours = held == key
                || (held == 0 && slot.0.compare_exchange(0, key, Relaxed, Relaxed).map_or_else(|now| now == key, |_| true));
            if ours {
                slot.1.fetch_add(n, Relaxed);
                return;
            }
        }
    }

    /// The counts since the last take, largest first, as "where n".
    fn take(&self, frames: f64) -> (f64, String) {
        let mut v: Vec<(String, u64)> = self
            .0
            .iter()
            .filter_map(|slot| {
                let (key, n) = (slot.0.load(Relaxed), slot.1.swap(0, Relaxed));
                // SAFETY: a key is the address of the `&'static Location` it was stored from.
                (key != 0 && n > 0).then(|| (unsafe { &*(key as *const std::panic::Location<'static>) }.to_string(), n))
            })
            .collect();
        v.sort_by(|x, y| y.1.cmp(&x.1));
        let all = v.iter().map(|a| a.1).sum::<u64>() as f64 / frames;
        let named = v.iter().take(8).map(|(at, n)| format!("{at} {:.1}", *n as f64 / frames)).collect::<Vec<_>>().join(", ");
        (all, named)
    }
}

#[cfg(feature = "diagnostics")]
static ANSWERED: Askers = Askers::new();
#[cfg(feature = "diagnostics")]
static ARENA_ASKERS: Askers = Askers::new();
#[cfg(feature = "diagnostics")]
static WRITERS: Askers = Askers::new();
/// The first 64 KiB blocks of the arena asked for with no piece since the
/// last line.
#[cfg(feature = "diagnostics")]
static FIRST_ARENA: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// Pieces made by bind bit, since the last line.
#[cfg(feature = "diagnostics")]
static BIND_BITS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
/// Shader writes declared by the piece's bind, since the last line.
#[cfg(feature = "diagnostics")]
static WRITE_BINDS: Mutex<BTreeMap<u16, u64>> = Mutex::new(BTreeMap::new());
/// The classes of the pieces of kind "other" seen, each named once.
#[cfg(feature = "diagnostics")]
static OTHER_CLASSES: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Diagnostics, since the start: buffer objects made over bytes of a live
/// piece, by whether the bytes are the first object's exactly or only meet
/// them, and by whether the first object's header is still as it was made.
#[cfg(feature = "diagnostics")]
static OVER: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The first of them, named.
#[cfg(feature = "diagnostics")]
static OVER_NAMED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Diagnostics: buffer object `object` is made over bytes of the live
/// piece `old` at `address`: counted by what the two are, the first 24
/// named with the title's chain at the second making. A live piece's
/// object was not ended by the title (`ended`); whether it is still there
/// is read from its header: its memory (+0x18) the piece's system copy
/// and, unless it is a constant buffer (whose +0x38 is a view record), its
/// +0x38 the piece's address. A header that changed is a placed object
/// whose chunk was used again with no end.
#[cfg(feature = "diagnostics")]
#[allow(clippy::too_many_arguments)]
fn made_over(address: u64, old: &Piece, made: u64, object: usize, vtable: usize, system: usize, len: usize, bind: u16) {
    let word = |at: usize| {
        let mut held = [0u8; 8];
        crate::host::read_title((old.object + at) as *const u8, &mut held).then(|| u64::from_le_bytes(held))
    };
    let as_made = word(0x18) == Some(old.system as u64) && (old.bind & 4 != 0 || word(0x38) == Some(address));
    let same_bytes = old.system == system && old.used == len;
    let case = usize::from(!same_bytes) * 2 + usize::from(!as_made);
    OVER[case].fetch_add(1, Relaxed);
    static NAMED: AtomicU64 = AtomicU64::new(0);
    if NAMED.fetch_add(1, Relaxed) < 24 {
        OVER_NAMED.lock().unwrap_or_else(|e| e.into_inner()).push(format!(
            "first: object {:#x} {:?} bind {:#x} memory {:#x}+{:#x} made {} makings ago, its header {}; second: \
             object {object:#x} {:?} bind {bind:#x} memory {system:#x}+{len:#x}; by {}",
            old.object,
            old.kind,
            old.bind,
            old.system,
            old.used,
            made.saturating_sub(old.id),
            if as_made { "as it was made" } else { "changed" },
            kind_of(vtable),
            crate::writers::chain_text(&crate::writers::title_chain()),
        ));
    }
}

/// Diagnostics: a piece made with bind `bind`: counted by bit; one with a
/// vertex or index bit and the constant-buffer bit (its +0x38 a record,
/// which the rewritten loads would bind as an address) is named once; a
/// class of kind "other" is named once.
#[cfg(feature = "diagnostics")]
fn made_bind(bind: u16, kind: Kind, vtable: usize) {
    for (bit, n) in BIND_BITS.iter().enumerate() {
        if bind >> bit & 1 != 0 {
            n.fetch_add(1, Relaxed);
        }
    }
    if bind & 3 != 0 && bind & 4 != 0 {
        add(VERTEX_CONSTANT, 1);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                bind = format_args!("{bind:#x}"),
                vtable = format_args!("{vtable:#x}"),
                "pieces: a buffer with a vertex or index bind and the constant-buffer bit has a piece; its +0x38 is a \
                 view record, which the root view loads take for an address (said once; counted)"
            )
        });
    }
    if kind == Kind::Other {
        let mut seen = OTHER_CLASSES.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&vtable) {
            seen.push(vtable);
            tracing::debug!(
                vtable = format_args!("{vtable:#x}"),
                bind = format_args!("{bind:#x}"),
                "pieces: a piece of a buffer object of another class than placed buffers and vertex buffers (said once \
                 per class)"
            );
        }
    }
}

/// The frame lines (diagnostics), with the range open.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    if RANGE[1].load(Relaxed) == 0 {
        return;
    }
    let c: [u64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed));
    let per = |i: usize| c[i] as f64 / frames;
    let mb = |i: usize| c[i] as f64 / 1e6 / frames;
    let (live, live_bytes, large, own, resting, waiting) = state().as_ref().map_or((0, 0, 0, 0, 0, 0), |s| {
        (
            s.pieces.len(),
            s.pieces.values().map(|p| p.len).sum::<u64>(),
            s.buffers.values().filter(|b| b.free.is_some()).count(),
            s.buffers.values().filter(|b| b.free.is_none()).count(),
            s.resting.len() + s.held.len(),
            s.bytes,
        )
    });
    tracing::debug!(
        "  pieces per frame: made {:.2} placed, {:.2} vertex copies, {:.2} other ({:.2} MB, {:.2} ms on the making \
         threads); vertex copies' fills {:.2} ({:.3} MB), fills with no piece {:.2}; copies sent up {:.2} ({:.2} MB); \
         released by the allocator {:.2}, at their object's end {:.2} (ends of objects in the arena with no piece \
         {:.2}), at their object's making again {:.2}; spaces free again once the submissions started at their \
         release finished {:.2}; buffer objects made over bytes a live piece has {:.2} ({:.3} MB of such bytes); large \
         buffers made {:.3}, own buffers made {:.3}; now \
         {live} pieces ({} MB), {large} large buffers, {own} own buffers, {resting} spaces waiting, {:.1} MB up \
         waiting; refused (served from title memory) {}: no slot {}, no buffer {}; upload memory refused {}, reads \
         not all there {}, waits for upload memory {:.2} ({:.2} gave up after 1 s)",
        per(MADE),
        per(MADE + 1),
        per(MADE + 2),
        mb(MADE_BYTES),
        c[MADE_US] as f64 / 1e3 / frames,
        per(FILLS),
        mb(FILL_BYTES),
        per(FILLS_NO_PIECE),
        per(UPLOADED),
        mb(UPLOADED_BYTES),
        per(RELEASED),
        per(ENDED),
        per(ENDED_NO_PIECE),
        per(REMADE),
        per(SETTLED),
        per(OVER_LIVE),
        mb(OVER_BYTES),
        per(LARGE_MADE),
        per(OWN_MADE),
        live_bytes >> 20,
        waiting as f64 / 1e6,
        c[REFUSED],
        c[NO_SLOT],
        c[NO_BUFFER],
        c[NO_UPLOAD],
        c[UNREADABLE],
        per(WAITS),
        per(WAIT_TIMEOUTS),
    );
    let n = crate::sparse::counts(crate::sparse::Class::Geometry);
    let mib = |b: u64| b as f64 / (1 << 20) as f64;
    // What the live pieces would hold with memory in steps of each size:
    // the steps any piece lies on (the pieces are in address order).
    const STEPS: [u64; 4] = [64 << 10, 256 << 10, 1 << 20, 4 << 20];
    let on_steps: [u64; 4] = state().as_ref().map_or([0; 4], |s| {
        let mut held = [0u64; 4];
        let mut next = [0u64; 4];
        for (&address, p) in &s.pieces {
            for (i, step) in STEPS.iter().enumerate() {
                let first = (address / step).max(next[i]);
                let end = (address + p.len).div_ceil(*step);
                if end > first {
                    held[i] += (end - first) * step;
                    next[i] = end;
                }
            }
        }
        held
    });
    tracing::debug!(
        "  pieces, the large buffers as reserved buffers with memory where pieces lie (tiled resources tier {}; from \
         tier 2): {} alive ({:.0} MB reserved, {:.1} MB with memory in {} chunks mapped); per frame: chunks mapped \
         {:.2}, unmapped {:.2}, the copy queue told to wait for mappings {:.2}; since the start: pieces refused for \
         want of a chunk's memory {} (expected 0), large buffers made whole instead {}; the live pieces lie on {:.0} \
         MB in steps of 64 KiB, {:.0} of 256 KiB, {:.0} of 1 MiB, {:.0} of 4 MiB (own buffers with them)",
        n.tier,
        n.buffers,
        mib(n.reserved),
        mib(n.held),
        n.mapped,
        n.maps as f64 / frames,
        n.unmaps as f64 / frames,
        per(COPY_WAITS),
        n.refused,
        n.whole,
        mib(on_steps[0]),
        mib(on_steps[1]),
        mib(on_steps[2]),
        mib(on_steps[3]),
    );
    let (answered, answerers) = ANSWERED.take(frames);
    let (arena, arena_askers) = ARENA_ASKERS.take(frames);
    let first: Vec<u64> = std::mem::take(&mut *FIRST_ARENA.lock().unwrap_or_else(|e| e.into_inner()));
    tracing::debug!(
        "  pieces per frame, lookups answered from pieces {answered:.0} ({answerers}; a bind kept by a draw's memo or \
         a staged view asks once); arena addresses with no piece \
         answered as title memory {arena:.1} ({arena_askers}; the first blocks: {})",
        first.iter().map(|b| format!("{:#x}", b << 16)).collect::<Vec<_>>().join(", "),
    );
    let (writes, writers) = WRITERS.take(frames);
    let binds: BTreeMap<u16, u64> = std::mem::take(&mut *WRITE_BINDS.lock().unwrap_or_else(|e| e.into_inner()));
    tracing::debug!(
        "  pieces per frame, shader writes declared into pieces {writes:.2} ({writers}; {:.2} MB), by kind {}, by bind \
         {}; into the range with no piece {:.2}",
        mb(WRITE_BYTES),
        KINDS.iter().enumerate().map(|(i, k)| format!("{k} {:.2}", per(WRITES + i))).collect::<Vec<_>>().join(", "),
        binds.iter().map(|(b, n)| format!("{b:#x} {:.2}", *n as f64 / frames)).collect::<Vec<_>>().join(", "),
        per(WRITES_NO_PIECE),
    );
    tracing::debug!(
        "  pieces per frame, the layer's reads at a piece's address, from its system copy: {}; of pieces a program was \
         declared to write (the card's bytes differ): {}; at an address of the range with no piece {:.2}; rectangles \
         whose system copy was gone at submission (not drawn) {:.2}; writes of ours refused (expected 0): {}; \
         writes of ours into a live piece's system copy (expected 0): bottom-of-pipe \
         {:.2}, title copies {:.2}",
        READERS.iter().enumerate().map(|(i, r)| format!("{r} {:.2}", per(READS + i))).collect::<Vec<_>>().join(", "),
        READERS
            .iter()
            .enumerate()
            .map(|(i, r)| format!("{r} {:.2}", per(READS_WRITTEN + i)))
            .collect::<Vec<_>>()
            .join(", "),
        per(READ_NO_PIECE),
        per(RECTS_GONE),
        REFUSALS.iter().enumerate().map(|(i, r)| format!("{r} {:.2}", per(REFUSED_WRITES + i))).collect::<Vec<_>>().join(", "),
        per(OURS),
        per(OURS + 1),
    );
    let bits: Vec<String> = BIND_BITS
        .iter()
        .enumerate()
        .filter_map(|(bit, n)| {
            let n = n.swap(0, Relaxed);
            (n > 0).then(|| format!("{:#x} {:.2}", 1u32 << bit, n as f64 / frames))
        })
        .collect();
    tracing::debug!(
        "  pieces per frame, the title's premises: pieces made by bind bit {}; with a vertex or index bit and the \
         constant-buffer bit {:.2} (expected 0); vertex copies filled again after a lookup answered from them {:.2} (expected 0); \
         ray-tracing vertex headers outside the vertex buffer's piece {:.2}; compute graph sources with no piece \
         {:.2}, asking past their piece's end {:.2}",
        if bits.is_empty() { "none".to_owned() } else { bits.join(", ") },
        per(VERTEX_CONSTANT),
        per(FILLED_BOUND),
        per(HEADER_OUTSIDE),
        per(ALIAS_NO_PIECE),
        per(ALIAS_PAST_END),
    );
    let over: Vec<u64> = OVER.iter().map(|n| n.load(Relaxed)).collect();
    if over.iter().any(|&n| n > 0) {
        tracing::debug!(
            "  pieces, buffer objects made over bytes of a live piece since the start: over the same bytes, the first \
             object's header as it was made {}, changed {}; over other bytes that meet them, as it was made {}, \
             changed {}",
            over[0],
            over[1],
            over[2],
            over[3],
        );
        for line in std::mem::take(&mut *OVER_NAMED.lock().unwrap_or_else(|e| e.into_inner())).iter() {
            tracing::debug!("  pieces, a buffer object made over bytes of a live piece: {line}");
        }
    }
}

#[cfg(test)]
mod small_card_tests {
    use std::ffi::OsStr;

    use super::{
        CHUNK, CHUNK_SMALL_CARD, OWN_UPLOAD, OWN_UPLOAD_SMALL_CARD, UPLOAD, UPLOAD_SMALL_CARD,
        parse_geometry_chunk_mb, upload_sizes,
    };

    #[test]
    fn geometry_chunk_and_upload_arenas_scale_for_small_card_and_respect_env_override() {
        assert_eq!(parse_geometry_chunk_mb(None, false), CHUNK);
        assert_eq!(parse_geometry_chunk_mb(None, true), CHUNK_SMALL_CARD);
        assert_eq!(parse_geometry_chunk_mb(Some(OsStr::new("1")), false), 1 << 20);
        assert_eq!(parse_geometry_chunk_mb(Some(OsStr::new(" 2 ")), true), 2 << 20);
        assert_eq!(parse_geometry_chunk_mb(Some(OsStr::new("4")), true), 4 << 20);
        assert_eq!(parse_geometry_chunk_mb(Some(OsStr::new("8")), true), CHUNK_SMALL_CARD);
        assert_eq!(parse_geometry_chunk_mb(Some(OsStr::new("bad")), false), CHUNK);

        assert_eq!(upload_sizes(false), (UPLOAD, OWN_UPLOAD));
        assert_eq!(upload_sizes(true), (UPLOAD_SMALL_CARD, OWN_UPLOAD_SMALL_CARD));
    }

    #[test]
    fn choose_free_slot_prefers_already_mapped_chunks_with_fallback() {
        use std::collections::BTreeMap;
        use super::{choose_free_slot, take_at};

        let mut b0 = BTreeMap::from([(0, 8), (16, 8)]);
        let b1 = BTreeMap::from([(4, 12)]);
        // Prefer (1, 4) when only slot 1 offset 4 is already mapped.
        let picked = choose_free_slot([(0, &b0), (1, &b1)], 6, |slot, first| slot == 1 && first == 4);
        assert_eq!(picked, Some((1, 4)));
        // Fall back to the first fitting run when no chunks are pre-mapped.
        let fallback = choose_free_slot([(0, &b0), (1, &b1)], 6, |_, _| false);
        assert_eq!(fallback, Some((0, 0)));
        assert_eq!(take_at(&mut b0, 0, 6), Some(0));
        assert_eq!(b0.get(&6), Some(&2));
    }
}

#[cfg(test)]
mod held_tests {
    use std::sync::{MutexGuard, Weak};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::descriptor::stage::{LIVE_TEST_LOCK, Live};
    use crate::host::RetireTestGuard;

    const LEN: u64 = 16 * UNIT;
    const ADDRESS: u64 = 0x10_0000_0000;

    fn mock_resource() -> ID3D12Resource {
        use std::ffi::c_void;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BOX, D3D12_HEAP_FLAGS, D3D12_HEAP_PROPERTIES, D3D12_RANGE, D3D12_RESOURCE_DESC,
            ID3D12DeviceChild_Vtbl, ID3D12Object_Vtbl, ID3D12Pageable_Vtbl, ID3D12Resource_Vtbl,
        };
        use windows::core::{GUID, HRESULT, IUnknown_Vtbl, Interface, PCWSTR};

        type Ptr = *mut c_void;
        extern "system" fn reference(_: Ptr) -> u32 {
            1
        }
        extern "system" fn gpu_va(_: Ptr) -> u64 {
            0x1_0000_0000
        }
        macro_rules! unused {
            ($result:ty, $($arg:ty),*) => {{
                extern "system" fn unused(_: Ptr, $(_: $arg),*) -> $result { std::process::abort() }
                unused
            }};
        }
        static BUFFER: &ID3D12Resource_Vtbl = &ID3D12Resource_Vtbl {
            base__: ID3D12Pageable_Vtbl {
                base__: ID3D12DeviceChild_Vtbl {
                    base__: ID3D12Object_Vtbl {
                        base__: IUnknown_Vtbl {
                            QueryInterface: unused!(HRESULT, *const GUID, *mut Ptr),
                            AddRef: reference,
                            Release: reference,
                        },
                        GetPrivateData: unused!(HRESULT, *const GUID, *mut u32, Ptr),
                        SetPrivateData: unused!(HRESULT, *const GUID, u32, *const c_void),
                        SetPrivateDataInterface: unused!(HRESULT, *const GUID, Ptr),
                        SetName: unused!(HRESULT, PCWSTR),
                    },
                    GetDevice: unused!(HRESULT, *const GUID, *mut Ptr),
                },
            },
            Map: unused!(HRESULT, u32, *const D3D12_RANGE, *mut Ptr),
            Unmap: unused!((), u32, *const D3D12_RANGE),
            GetDesc: unused!((), *mut D3D12_RESOURCE_DESC),
            GetGPUVirtualAddress: gpu_va,
            WriteToSubresource: unused!(HRESULT, u32, *const D3D12_BOX, *const c_void, u32, u32),
            ReadFromSubresource: unused!(HRESULT, Ptr, u32, u32, u32, *const D3D12_BOX),
            GetHeapProperties: unused!(HRESULT, *mut D3D12_HEAP_PROPERTIES, *mut D3D12_HEAP_FLAGS),
        };
        // SAFETY: static interface pointer with a valid vtable whose AddRef/Release are no-ops.
        unsafe { ID3D12Resource::from_raw((&raw const BUFFER).cast_mut().cast()) }
    }

    struct PiecesTestGuard {
        // Lock order matches `descriptor.rs`: `LIVE_TEST_LOCK` before `RetireTestGuard`.
        _live_lock: MutexGuard<'static, ()>,
        retire: RetireTestGuard,
        prev_range: [u64; 2],
        prev_shadows: Vec<Option<Arc<Shadow>>>,
        prev_state: Option<State>,
        prev_has_copies: bool,
        prev_lists_ended: bool,
        prev_next_rest: u64,
    }

    impl PiecesTestGuard {
        fn enter(started: u64, finished: u64) -> Self {
            let live_lock = LIVE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let retire = RetireTestGuard::enter(started, finished);
            let prev_range = [RANGE[0].swap(ADDRESS, Relaxed), RANGE[1].swap(LARGE * 4, Relaxed)];
            let prev_shadows = {
                let mut shadows = SHADOWS.write().unwrap_or_else(|e| e.into_inner());
                std::mem::replace(&mut *shadows, vec![None; 4])
            };
            let prev_has_copies = HAS_COPIES.swap(false, Ordering::SeqCst);
            let prev_lists_ended = LISTS_ENDED.swap(false, Ordering::SeqCst);
            let prev_next_rest = NEXT_REST.swap(u64::MAX, Ordering::SeqCst);
            let mut s = State { taken: vec![false; 4], ..State::default() };
            s.taken[0] = true;
            s.buffers.insert(
                0,
                Buffer {
                    resource: mock_resource(),
                    slots: 1,
                    free: Some(BTreeMap::from([(0, UNITS)])),
                    sparse: None,
                },
            );
            let prev_state = state().replace(s);
            Self {
                _live_lock: live_lock,
                retire,
                prev_range,
                prev_shadows,
                prev_state,
                prev_has_copies,
                prev_lists_ended,
                prev_next_rest,
            }
        }
    }

    impl Drop for PiecesTestGuard {
        fn drop(&mut self) {
            let dropped_state = state().take();
            if let Some(prev) = self.prev_state.take() {
                *state() = Some(prev);
            }
            drop(dropped_state);
            let dropped_shadows = {
                let mut shadows = SHADOWS.write().unwrap_or_else(|e| e.into_inner());
                std::mem::replace(&mut *shadows, std::mem::take(&mut self.prev_shadows))
            };
            drop(dropped_shadows);
            RANGE[0].store(self.prev_range[0], Relaxed);
            RANGE[1].store(self.prev_range[1], Relaxed);
            HAS_COPIES.store(self.prev_has_copies, Ordering::SeqCst);
            LISTS_ENDED.store(self.prev_lists_ended, Ordering::SeqCst);
            NEXT_REST.store(self.prev_next_rest, Ordering::SeqCst);
        }
    }

    fn put(s: &mut State, slot: u32, offset: u64, len: u64, span: Option<crate::sparse::Span>) -> u64 {
        s.next_id += 1;
        let address = slot_address(slot) + offset;
        let piece = Piece {
            id: s.next_id,
            slot,
            offset,
            len,
            system: 0x1000,
            used: len as usize,
            object: 0,
            bind: 0,
            kind: Kind::Other,
            written: false,
            span,
            #[cfg(feature = "diagnostics")]
            bound: false,
        };
        assert!(s.pieces.insert(address, piece).is_none());
        address
    }

    fn place() -> (u64, Weak<crate::sparse::Sparse>) {
        let (span, weak) = crate::sparse::Span::unregistered();
        let (settled_drop, address) = {
            let mut g = state();
            let s = g.as_mut().unwrap();
            let settled_drop = s.settle();
            let Some(RoomPlan::Ready { slot, offset }) = s.plan_room(LEN) else {
                panic!("room in the large buffer");
            };
            let address = put(s, slot, offset, LEN, Some(span));
            (settled_drop, address)
        };
        drop(settled_drop);
        (address, weak)
    }

    fn release_piece(address: u64) {
        state().as_mut().unwrap().release(address);
    }

    fn wait_weak_gone<T>(weak: &Weak<T>) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while weak.upgrade().is_some() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    #[test]
    fn two_boundary_k_to_k1_retirement_with_reverse_list_end_and_newer_list() {
        let guard = PiecesTestGuard::enter(10, 10);
        let (first, span_first) = place();
        let (second, span_second) = place();

        let (mut old_a, mut old_b, mut newer) = (Live::default(), Live::default(), Live::default());
        old_a.begin();
        release_piece(first);
        old_b.begin();
        release_piece(second);
        // Newer list started after both releases stays live across both boundaries.
        newer.begin();

        // k/k: prior submissions already finished, but old_a and old_b are still live.
        assert!(take().is_empty());
        assert_eq!(state().as_ref().unwrap().held.len(), 2);
        assert!(state().as_ref().unwrap().resting.is_empty());
        let (third, _) = place();
        assert_ne!(third, first, "first units must stay held while old_a is live");
        assert_ne!(third, second, "second units must stay held while old_a/old_b are live");
        assert!(span_first.upgrade().is_some(), "first span must stay alive while old_a is live");
        assert!(span_second.upgrade().is_some(), "second span must stay alive while old_b is live");

        // Ending the later old list first (reverse order) must keep BOTH releases held.
        old_b.end();
        assert!(take().is_empty());
        assert_eq!(state().as_ref().unwrap().held.len(), 2);
        assert!(state().as_ref().unwrap().resting.is_empty());
        assert!(span_first.upgrade().is_some());
        assert!(span_second.upgrade().is_some());

        // k+1/k: submission 11 starts before old_a ends; newer list remains live.
        guard.retire.set_started(11);
        old_a.end();
        assert!(LISTS_ENDED.load(Ordering::Acquire));

        // take() transitions both held entries to resting at post-live stamp k+1 (11),
        // even though `newer` is still active. Units and spans remain protected until k+1/k+1.
        assert!(take().is_empty());
        assert!(!LISTS_ENDED.load(Ordering::Acquire));
        assert!(state().as_ref().unwrap().held.is_empty());
        assert_eq!(state().as_ref().unwrap().resting.len(), 2);
        assert_eq!(state().as_ref().unwrap().resting[0].0, 11);
        assert_eq!(state().as_ref().unwrap().resting[1].0, 11);
        assert_eq!(NEXT_REST.load(Ordering::Acquire), 11);

        let (fourth, _) = place();
        assert_ne!(fourth, first, "first units must stay resting until submission k+1 finishes");
        assert_ne!(fourth, second, "second units must stay resting until submission k+1 finishes");
        assert!(span_first.upgrade().is_some());
        assert!(span_second.upgrade().is_some());

        // k+1/k+1: submission 11 finishes -> both settle, spans drop, units reuse deterministically.
        guard.retire.finish_and_bury(11);
        assert!(take().is_empty());
        assert!(state().as_ref().unwrap().held.is_empty());
        assert!(state().as_ref().unwrap().resting.is_empty());
        assert_eq!(NEXT_REST.load(Ordering::Acquire), u64::MAX);
        assert!(wait_weak_gone(&span_first), "first span dropped after both boundaries");
        assert!(wait_weak_gone(&span_second), "second span dropped after both boundaries");
        assert_eq!(place().0, first, "first units cleanly reused after both boundaries");
        assert_eq!(place().0, second, "second units cleanly reused after both boundaries");

        newer.end();
    }

    #[test]
    fn empty_fast_path_take_wakes_and_settles_newly_ready_held_entry() {
        let _guard = PiecesTestGuard::enter(20, 20);
        let (first, span_weak) = place();

        let mut list = Live::default();
        list.begin();
        release_piece(first);

        // Pre-condition: 0 queued copies and NEXT_REST == u64::MAX.
        assert!(!HAS_COPIES.load(Ordering::Acquire));
        assert_eq!(NEXT_REST.load(Ordering::Acquire), u64::MAX);
        assert!(!LISTS_ENDED.load(Ordering::Acquire));
        assert!(take().is_empty());
        assert_eq!(state().as_ref().unwrap().held.len(), 1);
        assert!(span_weak.upgrade().is_some());

        // Ending the list raises LISTS_ENDED while HAS_COPIES is still false and NEXT_REST is u64::MAX.
        list.end();
        assert!(!HAS_COPIES.load(Ordering::Acquire));
        assert_eq!(NEXT_REST.load(Ordering::Acquire), u64::MAX);
        assert!(LISTS_ENDED.load(Ordering::Acquire));

        // take() must NOT skip settling on the empty fast path.
        assert!(take().is_empty());
        assert!(!LISTS_ENDED.load(Ordering::Acquire));
        assert!(state().as_ref().unwrap().held.is_empty());
        assert!(state().as_ref().unwrap().resting.is_empty());
        assert!(wait_weak_gone(&span_weak), "span dropped once fast-path wakeup settles");
        assert_eq!(place().0, first);
    }

    #[test]
    fn own_slot_and_span_drop_after_both_boundaries_outside_locks() {
        let guard = PiecesTestGuard::enter(30, 30);
        let (unit_addr, span_weak) = place();

        let (own_addr, shadow_weak) = {
            let res = mock_resource();
            let shadow = Arc::new(Shadow::pieces(res.clone(), slot_address(1), LARGE));
            let weak = Arc::downgrade(&shadow);
            {
                let mut shadows = SHADOWS.write().unwrap_or_else(|e| e.into_inner());
                shadows[1] = Some(shadow);
            }
            let mut g = state();
            let s = g.as_mut().unwrap();
            s.taken[1] = true;
            s.buffers.insert(1, Buffer { resource: res, slots: 1, free: None, sparse: None });
            let addr = put(s, 1, 0, OWN + UNIT, None);
            (addr, weak)
        };

        let mut list = Live::default();
        list.begin();
        release_piece(own_addr);
        release_piece(unit_addr);

        // Boundary 1 still active: own buffer, taken slot, shadow, and span stay live.
        assert!(take().is_empty());
        assert!(state().as_ref().unwrap().buffers.contains_key(&1));
        assert_eq!(state().as_ref().unwrap().free_slots(1), Some(2));
        assert!(shadow_weak.upgrade().is_some());
        assert!(span_weak.upgrade().is_some());

        // Boundary 1 passes with submission 31 in flight: moved to resting, still live.
        guard.retire.set_started(31);
        list.end();
        assert!(take().is_empty());
        assert!(state().as_ref().unwrap().held.is_empty());
        assert_eq!(state().as_ref().unwrap().resting.len(), 2);
        assert!(state().as_ref().unwrap().buffers.contains_key(&1));
        assert_eq!(state().as_ref().unwrap().free_slots(1), Some(2));
        assert!(shadow_weak.upgrade().is_some());
        assert!(span_weak.upgrade().is_some());

        // Boundary 2 passes: settle() clears table/SHADOWS under lock, but defers
        // dropping Buffer, Shadow, and Span until AFTER STATE and SHADOWS unlock.
        guard.retire.finish_and_bury(31);
        let settled_drop = {
            let mut g = state();
            let s = g.as_mut().unwrap();
            let dropped = s.settle();
            assert!(!s.buffers.contains_key(&1));
            assert_eq!(s.free_slots(1), Some(1));
            assert!(SHADOWS.read().unwrap_or_else(|e| e.into_inner())[1].is_none());
            // Still alive while STATE is held!
            assert!(shadow_weak.upgrade().is_some(), "Shadow must not drop under STATE/SHADOWS");
            assert!(span_weak.upgrade().is_some(), "Span must not drop under STATE");
            dropped
        };
        // Now outside all locks: STATE and SHADOWS are acquirable and dropping releases both.
        assert!(STATE.try_lock().is_ok());
        assert!(SHADOWS.try_write().is_ok());
        drop(settled_drop);
        assert!(shadow_weak.upgrade().is_none(), "Shadow drops cleanly outside locks");
        assert!(span_weak.upgrade().is_none(), "Span drops cleanly outside locks");

        // Synchronous no-live-list release path must not deadlock STATE and settles cleanly.
        let (sync_addr, sync_span) = place();
        release_piece(sync_addr);
        assert!(LISTS_ENDED.load(Ordering::Acquire));
        assert!(take().is_empty());
        assert!(wait_weak_gone(&sync_span));
        assert_eq!(place().0, sync_addr);
    }

    #[test]
    fn sentinel_boundary_stamps_zero_and_u64_max_settle_without_collision() {
        // Stamp 0: STARTED == 0, FINISHED == 0.
        {
            let _guard = PiecesTestGuard::enter(0, 0);
            let (first, span_weak) = place();
            let mut list = Live::default();
            list.begin();
            release_piece(first);
            list.end();
            assert!(take().is_empty());
            assert!(state().as_ref().unwrap().held.is_empty());
            assert!(state().as_ref().unwrap().resting.is_empty());
            assert!(wait_weak_gone(&span_weak));
            assert_eq!(place().0, first);
        }

        // Stamp u64::MAX: must not collide with any "unsettled" sentinel.
        {
            let guard = PiecesTestGuard::enter(u64::MAX, u64::MAX - 1);
            let (first, span_weak) = place();
            let mut list = Live::default();
            list.begin();
            release_piece(first);
            list.end();

            // Moves out of held into resting at stamp u64::MAX, waits for FINISHED == u64::MAX.
            assert!(take().is_empty());
            assert!(state().as_ref().unwrap().held.is_empty());
            assert_eq!(state().as_ref().unwrap().resting.front().map(|r| r.0), Some(u64::MAX));
            assert!(span_weak.upgrade().is_some());
            assert_ne!(place().0, first);

            guard.retire.finish_and_bury(u64::MAX);
            assert!(take().is_empty());
            assert!(state().as_ref().unwrap().resting.is_empty());
            assert!(wait_weak_gone(&span_weak));
            assert_eq!(place().0, first);
        }
    }

    #[test]
    fn delayed_heapless_vbib_and_indirect_lists_protect_pieces_across_free_and_unrelated_submissions() {
        let guard = PiecesTestGuard::enter(50, 50);
        let (vbib_addr, vbib_span) = place();
        let (indirect_addr, indirect_span) = place();

        // Both draw states have NO descriptor heaps bound (`heaps == [0; 2]`),
        // matching heapless VB/IB binds and pre-bind indirect argument lookups.
        let mut heapless_vbib = crate::draw::State::default();
        assert_ne!(heapless_vbib.begin_piece_use(), 0);
        let mut indirect_list = crate::draw::State::default();
        assert_ne!(indirect_list.begin_piece_use(), 0);

        // Free both pieces while both delayed lists are still recording.
        release_piece(vbib_addr);
        release_piece(indirect_addr);

        // Unrelated submissions start and complete while both lists remain open.
        for sub in 51..=55 {
            guard.retire.set_started(sub);
            guard.retire.finish_and_bury(sub);
            assert!(take().is_empty());
            let (probe, _) = place();
            assert_ne!(probe, vbib_addr, "heapless VB/IB piece must not recycle while list is live");
            assert_ne!(probe, indirect_addr, "indirect piece must not recycle while list is live");
            release_piece(probe);
        }
        assert!(vbib_span.upgrade().is_some());
        assert!(indirect_span.upgrade().is_some());

        // Ending the indirect list first still keeps pieces held while the earlier
        // heapless VB/IB list remains live.
        indirect_list.tables_done();
        guard.retire.set_started(56);
        guard.retire.finish_and_bury(56);
        assert!(take().is_empty());
        assert!(vbib_span.upgrade().is_some());
        assert!(indirect_span.upgrade().is_some());

        // Ending the heapless VB/IB list latches submission 57; once 57 finishes,
        // both spans drop and both freed unit ranges can be safely reused.
        guard.retire.set_started(57);
        heapless_vbib.tables_done();
        assert!(take().is_empty());
        assert!(vbib_span.upgrade().is_some(), "must wait for post-live submission 57");
        assert!(indirect_span.upgrade().is_some(), "must wait for post-live submission 57");

        guard.retire.finish_and_bury(57);
        assert!(take().is_empty());
        assert!(wait_weak_gone(&vbib_span));
        assert!(wait_weak_gone(&indirect_span));
        assert_eq!(place().0, vbib_addr);
        assert_eq!(place().0, indirect_addr);
    }

    #[test]
    fn make_with_unlocks_state_for_own_buffer_and_rolls_back_taken_on_failure() {
        let _guard = PiecesTestGuard::enter(10, 10);
        let own_len = (OWN + UNIT) as usize;
        let own_plen = own_len as u64;

        let entered = Arc::new(std::sync::Barrier::new(2));
        let proceed = Arc::new(std::sync::Barrier::new(2));
        let entered_bg = entered.clone();
        let proceed_bg = proceed.clone();

        let t = std::thread::spawn(move || {
            make_with(
                0x1111,
                0,
                0x10_0000,
                own_len,
                0,
                Kind::Placed,
                own_plen,
                |slot, _size, large| {
                    assert!(!large);
                    assert_eq!(slot, 1);
                    assert!(STATE.try_lock().is_ok(), "STATE must be unlocked during own buffer creation");
                    {
                        let g = state();
                        assert!(g.as_ref().unwrap().taken[1], "reserved slot must block concurrent callers");
                        assert!(!g.as_ref().unwrap().buffers.contains_key(&1));
                    }
                    assert!(SHADOWS.read().unwrap_or_else(|e| e.into_inner())[1].is_none());
                    entered_bg.wait();
                    proceed_bg.wait();
                    None
                },
                |_, _, _| unreachable!(),
            )
        });

        entered.wait();
        // While thread `t` is unlocked in D3D12 buffer creation, `take()`, `readable()`, and a
        // concurrent own-buffer `make_with` must proceed without blocking and pick slot 2.
        assert!(take().is_empty());
        assert_eq!(readable(slot_address(0), 16, Reader::Fill), slot_address(0));
        let second = make_with(
            0x2222,
            0,
            0x20_0000,
            own_len,
            0,
            Kind::Placed,
            own_plen,
            |slot, size, large| {
                assert!(!large);
                assert_eq!(slot, 2, "concurrent allocation must skip reserved slot 1");
                assert!(STATE.try_lock().is_ok());
                let res = mock_resource();
                let shadow = Arc::new(Shadow::pieces(res.clone(), slot_address(slot), size));
                Some(MadeBuffer { resource: res, shadow, sparse: None })
            },
            |_, _, _| unreachable!(),
        );
        assert_eq!(second.map(|(addr, _)| addr), Some(slot_address(2)));

        proceed.wait();
        assert!(t.join().unwrap().is_none(), "failed own buffer creation must return None");

        // Slot 1 must be cleanly unreserved while slot 2 stays published.
        let g = state();
        let s = g.as_ref().unwrap();
        assert!(!s.taken[1], "failed own buffer must roll back taken[1]");
        assert!(s.taken[2]);
        assert!(!s.buffers.contains_key(&1));
        assert!(s.buffers.contains_key(&2));
        drop(g);
        assert!(SHADOWS.read().unwrap_or_else(|e| e.into_inner())[1].is_none());
        assert!(SHADOWS.read().unwrap_or_else(|e| e.into_inner())[2].is_some());
    }

    #[test]
    fn make_with_unlocks_state_for_sparse_span_and_rolls_back_free_units_on_failure() {
        let _guard = PiecesTestGuard::enter(10, 10);
        // Make slot 0 a reserved (sparse) large buffer.
        state().as_mut().unwrap().buffers.get_mut(&0).unwrap().sparse = Some(crate::sparse::Sparse::unregistered());

        let plen = 4096u64;
        let units = (plen / UNIT) as u32;

        // Single failing span must coalesce free units back to full `[0..UNITS)`.
        let failed = make_with(
            0x3333,
            0,
            0x30_0000,
            plen as usize,
            0,
            Kind::Placed,
            plen,
            |_, _, _| unreachable!(),
            |_sparse, offset, len| {
                assert_eq!(offset, 0);
                assert_eq!(len, plen);
                assert!(STATE.try_lock().is_ok(), "STATE must be unlocked during sparse.span");
                None
            },
        );
        assert!(failed.is_none());
        assert_eq!(
            state().as_ref().unwrap().buffers.get(&0).unwrap().free.as_ref().unwrap(),
            &BTreeMap::from([(0, UNITS)]),
            "failed sparse.span must return claimed units to free list"
        );

        // Concurrent allocation while first thread is unlocked in `sparse.span`:
        // second thread takes `[units..2*units)` and succeeds; first thread fails and returns `[0..units)`.
        let entered = Arc::new(std::sync::Barrier::new(2));
        let proceed = Arc::new(std::sync::Barrier::new(2));
        let entered_bg = entered.clone();
        let proceed_bg = proceed.clone();

        let t = std::thread::spawn(move || {
            make_with(
                0x4444,
                0,
                0x40_0000,
                plen as usize,
                0,
                Kind::Placed,
                plen,
                |_, _, _| unreachable!(),
                |_sparse, offset, _len| {
                    assert_eq!(offset, 0);
                    assert!(STATE.try_lock().is_ok());
                    entered_bg.wait();
                    proceed_bg.wait();
                    None
                },
            )
        });

        entered.wait();
        let second = make_with(
            0x5555,
            0,
            0x50_0000,
            plen as usize,
            0,
            Kind::Placed,
            plen,
            |_, _, _| unreachable!(),
            |_sparse, offset, _len| {
                assert_eq!(offset, plen, "concurrent caller must claim disjoint units while first is unlocked");
                assert!(STATE.try_lock().is_ok());
                Some(crate::sparse::Span::unregistered().0)
            },
        );
        assert_eq!(second.map(|(addr, _)| addr), Some(slot_address(0) + plen));

        proceed.wait();
        assert!(t.join().unwrap().is_none());

        let free = state().as_ref().unwrap().buffers.get(&0).unwrap().free.as_ref().unwrap().clone();
        assert_eq!(free, BTreeMap::from([(0, units), (units * 2, UNITS - units * 2)]));
    }

    #[test]
    fn make_with_new_large_buffer_rolls_back_slot_on_alloc_failure_and_keeps_buffer_on_span_failure() {
        let _guard = PiecesTestGuard::enter(10, 10);
        // Empty slot 0's free list so the next small piece must allocate a new large buffer in slot 1.
        state().as_mut().unwrap().buffers.get_mut(&0).unwrap().free.as_mut().unwrap().clear();

        let plen = 4096u64;
        // 1. Buffer creation fails -> slot 1 rolled back cleanly.
        let res = make_with(
            0x6666,
            0,
            0x60_0000,
            plen as usize,
            0,
            Kind::Placed,
            plen,
            |slot, size, large| {
                assert!(large);
                assert_eq!(slot, 1);
                assert_eq!(size, LARGE);
                assert!(STATE.try_lock().is_ok());
                None
            },
            |_, _, _| unreachable!(),
        );
        assert!(res.is_none());
        assert!(!state().as_ref().unwrap().taken[1], "failed new large buffer must unreserve slot 1");
        assert!(!state().as_ref().unwrap().buffers.contains_key(&1));

        // 2. Buffer creation succeeds (reserved) but initial span fails -> slot 1 published with all UNITS free.
        let res = make_with(
            0x7777,
            0,
            0x70_0000,
            plen as usize,
            0,
            Kind::Placed,
            plen,
            |slot, size, large| {
                assert!(large);
                assert_eq!(slot, 1);
                assert!(STATE.try_lock().is_ok());
                let res = mock_resource();
                let shadow = Arc::new(Shadow::pieces(res.clone(), slot_address(slot), size));
                Some(MadeBuffer { resource: res, shadow, sparse: Some(crate::sparse::Sparse::unregistered()) })
            },
            |_sparse, offset, len| {
                assert_eq!(offset, 0);
                assert_eq!(len, plen);
                assert!(STATE.try_lock().is_ok());
                None
            },
        );
        assert!(res.is_none());
        let g = state();
        let s = g.as_ref().unwrap();
        assert!(s.taken[1]);
        assert_eq!(
            s.buffers.get(&1).and_then(|b| b.free.as_ref()),
            Some(&BTreeMap::from([(0, UNITS)])),
            "published reserved large buffer must keep all units free when initial span fails"
        );
    }
}

#[cfg(test)]
mod system_query_tests {
    use super::*;

    fn put(s: &mut State, address: u64, system: usize, used: usize) {
        let p = Piece {
            id: address,
            slot: 0,
            offset: 0,
            len: used as u64,
            system,
            used,
            object: 0,
            bind: 0,
            kind: Kind::Other,
            written: false,
            span: None,
            #[cfg(feature = "diagnostics")]
            bound: false,
        };
        assert!(s.pieces.insert(address, p).is_none());
        for part in system / REACH..=(system + used.max(1) - 1) / REACH {
            s.by_system.entry(part).or_default().push(address);
        }
    }

    fn reference(s: &State, a: usize, b: usize) -> Vec<u64> {
        let mut found = Vec::new();
        for part in a / REACH..=(b.max(a + 1) - 1) / REACH {
            let Some(there) = s.by_system.get(&part) else { continue };
            found.extend(
                there
                    .iter()
                    .copied()
                    .filter(|address| s.pieces.get(address).is_some_and(|p| p.meets(a, b))),
            );
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    #[test]
    fn system_queries_match_bucket_reference() {
        let mut s = State::default();
        for i in 0..250 {
            let k = (i * 173) % 250;
            put(&mut s, k as u64, k * 19731, (i * 10229) % (3 * REACH));
        }
        put(&mut s, 500, 3 * REACH - 1, 2 * REACH + 2);
        put(&mut s, 501, 5 * REACH, 0);
        put(&mut s, 502, usize::MAX - 2 * REACH, 2 * REACH - 1);
        s.by_system.entry(3).or_default().extend([999, 500]);
        for pass in 0..5 {
            for i in 0..3000 {
                let a = (i * 36557) % (128 * REACH);
                let b = match i % 7 {
                    0 => a,
                    1 => a.saturating_sub(1),
                    2 => a + 1,
                    3 => a + REACH,
                    4 => a + 8 * REACH,
                    5 => a + 128 * REACH,
                    _ => a + 2048 * REACH,
                };
                let expected = reference(&s, a, b);
                assert_eq!(s.meeting(a, b), expected, "{a} {b}");
                #[cfg(feature = "diagnostics")]
                assert_eq!(s.has_meeting(a, b), !expected.is_empty());
            }
            for (a, b) in [
                (0, REACH),
                (3 * REACH - 1, 3 * REACH),
                (3 * REACH, 5 * REACH),
                (5 * REACH, 5 * REACH + 1),
                (usize::MAX - 2 * REACH, usize::MAX - 1),
                (5 * REACH, 5 * REACH),
            ] {
                let expected = reference(&s, a, b);
                assert_eq!(s.meeting(a, b), expected);
                #[cfg(feature = "diagnostics")]
                assert_eq!(s.has_meeting(a, b), !expected.is_empty());
            }
            for address in pass * 50..(pass + 1) * 50 {
                let p = s.pieces.remove(&(address as u64)).unwrap();
                for part in p.system / REACH..=(p.system + p.used.max(1) - 1) / REACH {
                    if let Some(there) = s.by_system.get_mut(&part) {
                        there.retain(|&a| a != address as u64);
                        if there.is_empty() {
                            s.by_system.remove(&part);
                        }
                    }
                }
            }
        }
        let empty = State::default();
        assert_eq!(empty.meeting(0, REACH << 20), reference(&empty, 0, REACH << 20));
        #[cfg(feature = "diagnostics")]
        assert!(!empty.has_meeting(0, REACH << 20));
    }

    #[test]
    fn spanning_query_keeps_one_candidate_per_piece() {
        let mut s = State::default();
        put(&mut s, 1, 0, 64 * REACH);
        for i in 0..64 {
            put(&mut s, i + 2, (i as usize + 100) * REACH, 1);
        }
        let found = s.meeting(REACH, 64 * REACH);
        assert_eq!(found, [1]);
        assert!(found.capacity() < 64, "repeated bucket IDs filled the result buffer");
        assert_eq!(s.meeting(0, REACH << 20), reference(&s, 0, REACH << 20));
    }

    #[test]
    fn take_preserves_in_flight_bytes_and_release_room_wakes() {
        // Simulate an in-flight `go_up` holding 4096 bytes while no copies are queued:
        // `take()` must keep those 4096 bytes counted, and `release_room()` must release them.
        {
            let mut g = state();
            let s = g.get_or_insert_with(State::default);
            s.bytes = 4096;
            HAS_COPIES.store(true, Ordering::Release);
        }
        let taken = take();
        assert!(taken.is_empty());
        assert_eq!(state().as_ref().unwrap().bytes, 4096);
        release_room(state(), 4096);
        assert_eq!(state().as_ref().unwrap().bytes, 0);
    }
}
