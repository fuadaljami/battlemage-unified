//! Streamed mip levels held on the card only, under handles.
//!
//! The title's mip streaming kept the address of a range of its memory in a
//! texture's memory field (+0x18) and in a job entry, read the levels' bytes
//! into that range and made its views at the address. Its functions that did
//! so are replaced whole (`apps/larp` `mips.rs`) and ask this module for a
//! handle where they asked the pager for a range: the levels' bytes pass
//! through a buffer of this module's for the time of their read, are detiled
//! into upload memory and copied into a host texture, and the title's views
//! of the texture are host views of the handle's texture.
//!
//! A mip handle is one range of the title's: a level set the title loads whole
//! into a range of its own ([`Kind::Whole`]: one handle per load), or a
//! texture's in-place memory from its first in-place residency to its
//! release ([`Kind::InPlace`]: the handle stays while the level set changes
//! under it, [`set_levels`]). A piece of a range is named by its offset from
//! the value the title's memory field held for the range; nothing is added
//! to a handle.
//!
//! Every function here may be called on any thread and takes no lock of the
//! title's; none calls into the title. The title's mip functions call them
//! on the stream tick's thread under `g_tex_mip_lock`, the view writers on
//! whatever thread makes or views a texture.
//!
//! **Handles.** Bit 62 ([`HANDLE`]), a generation of 16 bits and an index of
//! 24 bits (bits 24-39 and 0-23); the bits between are 0, as a view's
//! record carries the 40 below them where a placed view has its address
//! (`crate::descriptor` `MIP`). An index goes back to the end of a queue at
//! its handle's release and its generation moves on (never to 0), so a
//! handle used after its release names no record (counted), and generation
//! 0 names none ever: a value of another shape is recorded so.
//!
//! **Changes.** A handle's level set changes only through a change: the
//! hand-out's (the levels from `first`), or one [`set_levels`] opens. Each
//! has a host texture of its own (`crate::texevents::Hosted`, made by the
//! first that needs it) of the levels from its first on, and the new levels
//! (those the handle did not hold before it: all of a hand-out's). A read
//! of the change ([`read_into`]) gets a buffer of the read's size; when all
//! its bytes have landed, the levels of the change whose bytes lie whole in
//! it (by the class layout's offsets, slice after slice) are detiled into
//! upload memory and their uploads into the change's texture queued, on the
//! thread that landed the last bytes. A change is complete when it was
//! [`issued`] and all its buffers are detiled, and the changes of a handle
//! complete in the order they were opened (the first waits for none; a
//! later one for the one before): at completion the levels it keeps are
//! copied on the card from the texture the handle shows (the one before
//! it), its texture becomes the handle's (the registry's entry at the
//! handle, `crate::texevents::handle_shows`), and the slots showing the
//! handle are made again at the next drain, after its copies.
//!
//! A texture per change, where the console mapped pages into one range: a
//! host texture whose levels come and go in place would be a reserved
//! (tiled) one, which Direct3D 12 guarantees at this layer's floor only for
//! a single 2D texture (an array or cube with a full chain needs tier 4, a
//! volume tier 3; vkd3d-proton refuses the same). One path serves every
//! kind. The bytes are detiled on the CPU: detiling on the card would save
//! the CPU's second pass over them, not the buffer.
//!
//! **Completion.** A buffer's bytes land in pieces (a read is cut into
//! requests that finish on several workers in any order): each request
//! that names memory in a buffer says so when it ends ([`landed`], with the
//! bytes of its destination), and the buffer is complete when every byte of
//! it has landed. A byte two requests bring (requests that overlap, or one
//! said twice) counts once, and is said: the sizes said adding up to the
//! buffer's is no completion, as bytes no request has written yet would be
//! detiled. The storage queue writes a request's status entry after that
//! call, so a change is complete, and its copies queued, before the title's
//! poll can see its reads done.
//!
//! **Order.** The uploads, card copies and exchanges are one list in the
//! order they were queued (`Host::texture_send`, ahead of the submission's
//! lists): a change's uploads come before its completion, which comes after
//! the completion of the change before it, so a card copy follows its
//! source's uploads. Until the drain that sends a new texture's copies, a
//! making of a slot showing the handle finds the texture before it
//! (`crate::texevents::handle_shows`), whose copies are ahead of every list
//! sent since; a slot made again is held on its old texture until the
//! new one's copies run before every list that can read it
//! (`crate::texevents::hold`).
//!
//! **Locks.** One lock over the handles and their buffers, taken before the
//! registry's and the upload queue's, never under either. The detiling runs
//! with no lock; what it made is queued under the handles' lock, with the
//! completion that may follow.
//!
//! **Release.** The record goes, and the entry with it
//! (`crate::texevents::handle_released`): the slots showing its texture keep
//! it until their lists have finished (`crate::texevents::linger`), and the
//! texture is retired when no list, slot or queued copy holds it
//! (`crate::host::retire`). Buffers of a released handle are kept until
//! their bytes have landed, and dropped then.
//!
//! A buffer's memory is not dropped with the buffer: what holds it is the
//! buffer (until every byte has landed) and each storage request that names
//! memory in it, from the request's enqueue, where its destination is asked
//! ([`destination`], a [`Hold`]), to its end ([`landed`], or the request
//! dropped unrun). It is freed with the last of them, so a request still to
//! start or still writing never writes memory that is gone, whatever the
//! bytes said landed; and while a request holds it no other buffer is made
//! at its address, so a request's end names its own buffer.
//!
//! **Kept textures.** A mip handle's texture is named by its content
//! ([`Name`]): the hash of its mip file's path (the file record's +36), the
//! texinfo's index in that file, and the first title level it holds; what
//! names the bytes of a level set for the whole run.
//! Not the file's index or the texinfo's address (reused
//! after an unregister), not the texture's key alone (two files may hold
//! it). The name has no kind: a level's texels on the card are the same
//! whichever read brought them, whole or in place, shifted or not (the
//! host texture of a description and first level is one shape,
//! `crate::texevents::handle_shape`; the kind and `shifted` change only
//! where the read's bytes lie, which the detiling undoes). That is a
//! premise, checked by `LARP_KEPT_CHECK` ([`kept_check`]).
//!
//! The store ([`Store`], under the handles' lock) indexes every complete
//! such texture on the card by its name, with its users: the handles that
//! show it and the open changes that took it. A texture enters it when a
//! change that made it completes with every piece of its levels in it (its
//! own reads and the card copies of the levels it keeps, from a texture
//! that was whole too); one of a name whose texture a handle shows already
//! is shown, not indexed, and retired as before. A texture whose users are
//! gone is kept (the kept side): where it was retired before, at its
//! handle's release and when a completed change puts another texture in
//! its place. One the host never made is not kept; one the title's CPU
//! reads (`cpu_read`) is never named. Loaded handles have no name.
//!
//! Where a change is opened ([`hand_out`], [`set_levels`]) the store is
//! asked for the name at the change's first level. Found (shown, or kept:
//! the kept one goes back to the shown side), the change takes that
//! texture as a user: no buffer, no read, no detiling, no upload, no card
//! copy, and it is complete when it is [`issued`] (in its turn among the
//! handle's changes, as a drop in place is). The front end asks
//! ([`wants_reads`]) and makes no storage read for such a change; the
//! job's stamp, lists and the pool's count stay the title's. Not found, the
//! change is as before.
//!
//! The order that makes a found texture safe to show: a texture is in the
//! store only once the change that made it completed, and that change
//! queued every op that writes the texture (its uploads, the card copies
//! into it) before its own exchange, under the queue's lock; nothing writes
//! a texture after that. The found change's exchange is queued after them,
//! so the drain sends the texture's copies (if they are still queued: a
//! texture shown, or kept, before its first drain) ahead of the exchange
//! and of the slots it makes again; the texture's `sent` is its first
//! drain's, kept (`crate::texevents::Hosted::set_sent`), so a slot made
//! to show a texture drained long ago is not held, and one drained in the
//! same submission is held until that submission's lists are behind it, as
//! any new texture. A texture shown by two handles is two registry entries
//! of one `Hosted` (`crate::texevents::handle_shows`): the `Arc` is the
//! card resource and its drain state, shared; what is per entry (its
//! slots, their holds and lingers) is the registry's, by handle.
//!
//! **The limit.** The kept textures are a cache of the card's budget
//! (`crate::cardmem`): they may hold what the target leaves. While the
//! card's use is far under the target nothing is dropped, and the host
//! textures' heaps grow as they fill (`crate::texheap`). Near it they stop
//! growing, and the kept side is dropped least recently kept first until
//! the heaps' free space is the budget's reserve and what the use is past
//! the target less the reserve: `free >= use + reserve - target`, so that
//! what is in use and not free space fits under the target with the
//! reserve, which the next textures take. With the use past the target
//! from other pools that asks for more free space than the reserve, down
//! to nothing kept: a heap all of whose textures went is given back to the
//! system by the allocator. The measure is the heaps' free space and not
//! the system's figure alone, because a dropped texture's piece goes back
//! to its heap and the heap stays while a texture is in it: the memory in
//! use does not fall at once, and dropping while it is above a limit
//! emptied the store (in a driven run with a limit of 15 GB, 3.4 GB of kept
//! textures went in six seconds with the use unchanged, and nothing was
//! kept after). Looked
//! at once a frame, where a texture is kept or a submission is sent
//! ([`submission`]); the bytes dropped count as free until their textures
//! can have gone. Nothing a user holds is dropped. The title's pool count never holds a kept texture: the release
//! counts as before.
//!
//! **Loaded handles.** A third kind beside the two above: a loaded
//! texture's (one whose place constructor is `tex_init_loaded_q`, replaced
//! whole in the front end), from its place to its release. Its bytes come
//! with its resource's physical chunk, read into the arena before the place,
//! so the handle is handed out with them ([`hand_out_loaded`]): they are
//! detiled there, on the placing thread, by the full layout of the
//! description, its upload queued with the handle's exchange, and the handle
//! is complete at once and never changes its level set (the mip handles'
//! calls refuse it, counted). Its views are the handle's as for the other
//! kinds. Its texture rests in the shader-read and copy-source states
//! (`crate::texevents::Hosted::for_loaded`): a view and a copy out of it
//! both read it there with no move.
//!
//! The handle lives while the texture's memory field or a resource object
//! of the layer's names it: the field by the front end's word
//! ([`field_names`]: once `tex_create_d3d_resource` returned, and at the
//! replaced `tex_release`), an object from its making at the handle
//! ([`object_asked`], `crate::resource` `at_handle`: its texture is the
//! handle's, which a list moves for a use its resting state does not hold
//! and back before it closes, `HostList::own_use`) to its last Release
//! ([`object_gone`]). One that nothing names when the field is first said
//! is released there, counted.
//!
//! A CPU reader's image of a level ([`level_image`]) is made when it
//! asks, since which textures are read is known only then: from the
//! upload memory while the upload has not gone to the queue, else by a copy
//! on the card into a read-back buffer that the asking thread waits for. A
//! texture with an object is refused there (said): its state between lists
//! is the title's lists' to change.
//!
//! The arena pages that hold nothing but loaded textures' bytes are given
//! up at the end of the place ([`placed_pages`], `crate::streamed::placed`):
//! the ranges handed out on the placing thread are noted until then.
//!
//! **Premises.** What the design takes from the title and could be wrong is
//! counted and said once per kind in every build, with the counts in the
//! periodic line ([`line`]): a handle not known, or used after its release;
//! a view or object of another description than the handle's; bytes
//! landing past a buffer, at a handle, or twice in a buffer (requests that
//! overlap); a buffer never completed (a view naming levels whose
//! reads have not landed, a release with reads still to land, a read that
//! failed); a level's place in the layout disagreeing with a read's or a
//! loaded texture's bytes or size; a read with no change open; a handle of
//! one kind used as the other; an object at a loaded handle in a layout
//! that writes, or mapped; a texture view or object in a resource's chunk
//! of the streaming arena;
//! a CPU reader's texture with an object; a level not read back; pages the
//! system would not take back; of the kept textures: a mip texture with no
//! name; a name found with another description than the change's (the name
//! does not name one texture); a read made for a change answered from the
//! store; levels detiled again that differ from what filled the found
//! texture (`LARP_KEPT_CHECK`); no budget reported for the card.

mod maintenance;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;

use crate::descriptor::View;
use crate::texevents::{Hosted, Shape};

/// The bit every handle has set and no address has.
pub const HANDLE: u64 = 1 << 62;

/// Whether `value`, read where the title keeps a texture's memory, is a
/// handle (of this module's making or not: [`view`] and the others count one
/// they do not know).
pub const fn is_handle(value: u64) -> bool {
    value & HANDLE != 0
}

/// Bits of a handle's index, and of its generation above it.
const INDEX_BITS: u32 = 24;
const GENERATION_BITS: u32 = 16;
/// The bits of a handle a view's record carries (`crate::descriptor`).
pub(crate) const RECORD_BITS: u32 = INDEX_BITS + GENERATION_BITS;
const RECORD_MASK: u64 = (1 << RECORD_BITS) - 1;

fn handle_of(index: u32, generation: u16) -> u64 {
    HANDLE | u64::from(generation) << INDEX_BITS | u64::from(index)
}

/// The index and generation of `value`, if it has a handle's shape.
fn parts(value: u64) -> Option<(u32, u16)> {
    if !is_handle(value) || value & !(HANDLE | RECORD_MASK) != 0 {
        return None;
    }
    Some(((value & ((1 << INDEX_BITS) - 1)) as u32, (value >> INDEX_BITS) as u16))
}

/// The bits a view's record carries for `value` (a handle where a view's
/// address was): a value of another shape is recorded with generation 0,
/// which no handle has.
pub(crate) fn to_record(value: u64) -> u64 {
    match parts(value) {
        Some(_) => value & RECORD_MASK,
        None => value & ((1 << INDEX_BITS) - 1),
    }
}

/// The handle a view's record names by [`to_record`]'s bits.
pub(crate) fn from_record(bits: u64) -> u64 {
    HANDLE | bits & RECORD_MASK
}

/// What a handle stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A level set read whole into a range of its own (the title's fresh
    /// range): the levels from `first` on, laid out from offset 0.
    Whole,
    /// A texture's in-place memory: every level at its place in the full
    /// layout, per slice, of which the levels from `first` on are resident.
    InPlace,
}

/// A range the title asks for.
#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub kind: Kind,
    /// The title's texinfo (its address: a name for the diagnostics).
    pub texinfo: usize,
    /// The class's key (the class table entry's first qword).
    pub class: u64,
    /// The console description of the class's full texture, as the title's
    /// `tex_desc_to_d3d_desc_thunk(class + 8, bind 8, allow_swizzle 1)`
    /// writes it and as the title's views of the texture carry it.
    pub desc: [u32; 14],
    /// The first title level (of `desc`'s levels) the range will hold when
    /// its reads have landed.
    pub first: u32,
    /// The bytes the title asked its allocator for.
    pub size: u64,
    /// The title's CPU reads this texture's finest level
    /// ([`cpu_image`]): a plain image of level 0 is kept when it is detiled.
    pub cpu_read: bool,
    /// A whole range whose bytes are the image of the description shifted
    /// to start at `first` (width and height halved `first` times, `first`
    /// levels fewer), not a prefix of the full description's image: the
    /// title's cube view of a whole range (`desc_rewrite_texture_srv_mip_range`
    /// 0x144ECC6C6), whose faces lie one such image apart.
    pub shifted: bool,
    /// What names its content but the first level ([`Name`]); none where
    /// the front end found no file record for the texinfo.
    pub content: Option<Content>,
}

/// A mip texture's content but its first level: the hash of its mip file's
/// path (the file record's +36) and the texinfo's index in that file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Content {
    pub path: u32,
    pub index: u32,
}

/// What names a mip handle's texture: its content and the first title level
/// it holds (module comment, "Kept textures").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Name {
    path: u32,
    index: u32,
    first: u32,
}

/// With [`kept_check`]: a hash of the detiled bytes of each (level, slice)
/// piece of a texture, with the kind and `shifted` of the handle whose read
/// brought it.
type Hashes = BTreeMap<(u32, u32), (u64, Kind, bool)>;

/// A change of a handle's level set ([`hand_out`], [`set_levels`]).
struct Change {
    /// Its number in the handle's changes.
    id: u64,
    /// The first title level the handle holds once it is complete.
    first: u32,
    /// The title levels it brings, `[from, to)`: those the handle did not
    /// hold before it (none for a drop).
    new: (u32, u32),
    /// The texture of its levels; none where the layout library does not
    /// know the description, or the host makes no such texture.
    shape: Option<Arc<Shape>>,
    hosted: Option<Arc<Hosted>>,
    /// Its buffers not yet landed and detiled.
    open: u32,
    issued: bool,
    /// One mask per slice, with a bit set for each detiled mip level.
    done: PieceMasks,
    /// Whether any read of this change failed, was misplaced, or yielded no
    /// usable pieces.
    lost: bool,
    /// Whether this change expanded its read range to repair an earlier gap.
    again: bool,
    /// The name of its texture, if the handle's content has one.
    name: Option<Name>,
    /// Its texture was found in the store ([`Store::find`]): the change is
    /// one of its users and reads nothing (but with [`kept_check`]); with
    /// the texture's hashes.
    found: bool,
    found_hashes: Option<Arc<Hashes>>,
    /// With [`kept_check`]: the hashes of the pieces its reads brought.
    hashes: Hashes,
}

/// Monotonic non-reused epoch for [`Record::mutation_epoch`]: distinguishes
/// any exposure, write, change, upload completion, or handle recycling even
/// across 16-bit slot generation wrap-around.
static NEXT_MUTATION_EPOCH: AtomicU64 = AtomicU64::new(1);

fn next_mutation_epoch() -> u64 {
    NEXT_MUTATION_EPOCH.fetch_add(1, Relaxed)
}

/// A handle's record.
struct Record {
    range: Range,
    /// `range.desc` as the views' descriptions are compared
    /// (`crate::resource::placed_desc_key`).
    key: [u32; 14],
    /// The texture the handle shows (the registry's entry at the handle):
    /// its first title level, shape and texture. None before the first
    /// change is complete.
    shown: Option<(u32, Arc<Shape>, Arc<Hosted>)>,
    /// The name under which the store has the texture shown, if it is the
    /// store's (the handle is one of its users); whether it holds every
    /// piece of its levels; with [`kept_check`], its pieces' hashes.
    shown_name: Option<Name>,
    shown_whole: bool,
    shown_hashes: Option<Arc<Hashes>>,
    /// The first level of the last change opened.
    target: u32,
    /// Changes not complete, oldest first.
    changes: VecDeque<Change>,
    next_change: u64,
    /// Non-reused epoch bumped on creation, change, exchange, loaded exposure,
    /// release, and upload completion so background compaction revalidation
    /// rejects any transient mutation or recycled handle.
    mutation_epoch: u64,
    /// Failed repair attempts since the last whole recovery or sufficient drop.
    short: u32,
    /// With `range.cpu_read`: level 0's slices detiled so far, and the
    /// image once they all are.
    cpu_slices: BTreeMap<u32, Vec<u8>>,
    cpu_image: Option<CpuImage>,
    /// A loaded handle's own ([`hand_out_loaded`]); none for a mip handle.
    /// A loaded handle's `range` is its texture as one load: the texture
    /// object for the texinfo, no class, kind [`Kind::Whole`] from level 0,
    /// its bytes' size; it has no changes, and shows its one texture from
    /// its hand-out on.
    loaded: Option<Box<Loading>>,
    /// Most recent frame on which this handle was actively demanded (`hand_out`,
    /// `set_levels`, `view_of`), used to separate active demand from cold textures.
    demand_frame: u64,
    /// Monotonic sequence assigned when this handle first became eligible to
    /// return from `ASIDE -> Card` (0 while on Card); preserved across steady
    /// requests so an old binding never starves behind newer arrivals.
    return_eligible_seq: u64,
}

impl Record {
    fn bump_mutation_epoch(&mut self) {
        self.mutation_epoch = next_mutation_epoch();
    }
}

/// A transient buffer: the destination of one read of a handle.
struct Buffer {
    handle: u64,
    /// The change it was asked for; none: its bytes are dropped (a handle
    /// not known, or with no change open).
    change: Option<u64>,
    /// Its place in the range's image (from the value of the memory field).
    offset: u64,
    /// Its bytes: the map's reference, given up when every byte has landed
    /// (module comment, "Release").
    memory: Arc<Memory>,
    /// The pieces said landed ([`landed`]): disjoint ranges from its start,
    /// start to end, those that meet or touch joined; the bytes they cover;
    /// whether a request into it failed.
    landed: BTreeMap<usize, usize>,
    covered: usize,
    failed: bool,
    /// With [`kept_check`], a read of a change answered from the store:
    /// what its bytes are compared with.
    check: Option<Box<Check>>,
}

/// A transient buffer's bytes, freed with the last reference to them: the
/// map's, and one per storage request that names memory in them, from the
/// request's enqueue to its end ([`Hold`]).
struct Memory {
    at: *mut u8,
    len: usize,
}

// SAFETY: plain heap memory, written by the storage workers through their
// requests' destinations (each request its own bytes) and read by the
// detiling once every byte has landed.
unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

impl Memory {
    /// `len` zeroed bytes.
    fn zeroed(len: usize) -> Arc<Memory> {
        let at = Box::into_raw(vec![0u8; len].into_boxed_slice()).cast::<u8>();
        Arc::new(Memory { at, len })
    }

    /// The bytes, to read.
    ///
    /// # Safety
    /// Every byte has landed: no request writes them but one that brings
    /// bytes already landed again (said, [`OUTSIDE`]).
    unsafe fn bytes(&self) -> &[u8] {
        // SAFETY: `zeroed`'s allocation, live while `self` is; the caller's.
        unsafe { std::slice::from_raw_parts(self.at, self.len) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: the box `zeroed` made, freed only here.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(self.at, self.len)) });
    }
}

/// What a storage request whose destination lies in a transient buffer
/// holds, from its enqueue ([`destination`]) to its end ([`landed`], or the
/// request dropped unrun): the buffer's memory, and the bytes of it the
/// request writes, `[from, from + len)` from its start.
pub struct Hold {
    memory: Arc<Memory>,
    from: usize,
    len: usize,
}

/// A read made only for [`kept_check`]: the found texture and what filled
/// it, and what the read brings had the change not been found.
struct Check {
    name: Name,
    key: [u32; 14],
    kind: Kind,
    shifted: bool,
    first: u32,
    new: (u32, u32),
    shape: Arc<Shape>,
    hosted: Arc<Hosted>,
    expected: Option<Arc<Hashes>>,
}

/// An index of handles: its next handle's generation and its record.
struct Slot {
    generation: u16,
    record: Option<Record>,
}

#[derive(Default)]
struct Mips {
    slots: Vec<Slot>,
    free: VecDeque<u32>,
    /// By the address of their bytes.
    buffers: BTreeMap<usize, Buffer>,
    store: Store,
    /// Fence-tracked in-flight drains and pending promotions (`3C-08`).
    reclaim: ReclaimState,
}

impl Mips {
    fn retire_reclaim(&mut self, completed: crate::host::QueueFences, frame: u64) {
        self.reclaim.retire(completed);
        self.store.retire_going(completed, frame);
    }
}

/// Frames within which a handle's last `view_of`/`set_levels`/`hand_out` counts
/// as active demand when ordering `ASIDE -> Card` return candidates.
const ACTIVE_DEMAND_WINDOW: u64 = 60;

/// Globally monotonic batch id for unstamped drains/promotions so a later
/// entry can never share or fall below an earlier submission watermark.
static NEXT_RECLAIM_BATCH_ID: AtomicU64 = AtomicU64::new(1);
static PENDING_FENCE_WATERMARK: AtomicU64 = AtomicU64::new(0);
static HAS_UNSTAMPED_FENCES: AtomicBool = AtomicBool::new(false);

pub(super) fn publish_pending_fence_watermark(batch_id: u64) {
    PENDING_FENCE_WATERMARK.fetch_max(batch_id, Ordering::Release);
    HAS_UNSTAMPED_FENCES.store(true, Ordering::Release);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlightDrain {
    source_key: usize,
    dest_key: usize,
    source_heap: u64,
    bytes: u64,
    batch_id: u64,
    fences: Option<crate::host::QueueFences>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPromotion {
    dest_key: usize,
    bytes: u64,
    batch_id: u64,
    fences: Option<crate::host::QueueFences>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrackedEviction {
    bytes: u64,
    fences: crate::host::QueueFences,
    /// Frame when all queue fences were first observed retired (`None` until then).
    retired_frame: Option<u64>,
}

#[derive(Default)]
struct ReclaimState {
    drains: Vec<InFlightDrain>,
    promotions: Vec<PendingPromotion>,
    next_return_seq: u64,
}

impl ReclaimState {
    fn alloc_return_seq(&mut self) -> u64 {
        self.next_return_seq = self.next_return_seq.saturating_add(1);
        self.next_return_seq
    }

    pub(super) fn note_drain(
        &mut self,
        source_key: usize,
        dest_key: usize,
        source_heap: u64,
        bytes: u64,
    ) -> u64 {
        let batch_id = NEXT_RECLAIM_BATCH_ID.fetch_add(1, Ordering::Relaxed);
        self.drains.push(InFlightDrain {
            source_key,
            dest_key,
            source_heap,
            bytes,
            batch_id,
            fences: None,
        });
        batch_id
    }

    fn note_promotion(&mut self, dest_key: usize, bytes: u64) -> u64 {
        let batch_id = NEXT_RECLAIM_BATCH_ID.fetch_add(1, Ordering::Relaxed);
        self.promotions.push(PendingPromotion {
            dest_key,
            bytes,
            batch_id,
            fences: None,
        });
        batch_id
    }

    fn stamp_submitted_fences(&mut self, watermark: u64, fences: crate::host::QueueFences) {
        for d in &mut self.drains {
            if d.batch_id <= watermark && d.fences.is_none() {
                d.fences = Some(fences);
            }
        }
        for p in &mut self.promotions {
            if p.batch_id <= watermark && p.fences.is_none() {
                p.fences = Some(fences);
            }
        }
    }

    fn has_unstamped(&self) -> bool {
        self.drains.iter().any(|d| d.fences.is_none())
            || self.promotions.iter().any(|p| p.fences.is_none())
    }

    /// Retires in-flight drains and pending promotions ONLY once stamped with
    /// real submission fences AND EVERY queue in `fences` has retired (handling
    /// cross-queue lag). Unstamped (`None`) entries are always treated as in-flight.
    pub(super) fn retire(&mut self, completed: crate::host::QueueFences) {
        self.drains
            .retain(|d| !d.fences.is_some_and(|f| completed.retired(f)));
        self.promotions
            .retain(|p| !p.fences.is_some_and(|f| completed.retired(f)));
    }

    fn pending_promotion_bytes(&self) -> u64 {
        self.promotions.iter().fold(0u64, |acc, p| acc.saturating_add(p.bytes))
    }

    fn in_flight_drain_bytes(&self) -> u64 {
        self.drains.iter().fold(0u64, |acc, d| acc.saturating_add(d.bytes))
    }

    pub(super) fn is_heap_draining(&self, heap: u64) -> bool {
        heap != 0 && self.drains.iter().any(|d| d.source_heap == heap)
    }

    pub(super) fn is_texture_draining(&self, key: usize) -> bool {
        self.drains.iter().any(|d| d.source_key == key || d.dest_key == key)
    }
}

/// Priority metadata for anti-starvation `ASIDE -> Card` return ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReturnPriority {
    active_demand: bool,
    eligible_seq: u64,
    last_demand: u64,
    tie_key: u64,
}

/// Orders return/promotion candidates so active demand is always served before
/// inactive work, and within each tier guarantees `reserve = max(1, max_batch / 4)`
/// slots for the oldest-eligible work (smallest `eligible_seq`) BEFORE sorting
/// remaining ties newest-first (recency). Prevents starvation of an old
/// continuously requested mip under steady new arrivals.
fn order_return_candidates<T>(items: Vec<(ReturnPriority, T)>, max_batch: usize) -> Vec<T> {
    let (mut active, mut inactive): (Vec<_>, Vec<_>) =
        items.into_iter().partition(|(p, _)| p.active_demand);
    let mut out = order_tier_anti_starvation(&mut active, max_batch);
    out.extend(order_tier_anti_starvation(&mut inactive, max_batch));
    out
}

fn order_tier_anti_starvation<T>(tier: &mut Vec<(ReturnPriority, T)>, max_batch: usize) -> Vec<T> {
    if tier.len() <= 1 {
        return tier.drain(..).map(|(_, item)| item).collect();
    }
    let reserve = if max_batch == 0 {
        0
    } else {
        (max_batch / 4).max(1).min(tier.len())
    };
    // Oldest-eligible first for the reserved guarantee slots.
    tier.sort_unstable_by_key(|(p, _)| (p.eligible_seq, p.tie_key));
    let mut rest = tier.split_off(reserve);
    // Recency / newest-first for remaining ties after the reserved oldest-eligible slice.
    rest.sort_unstable_by_key(|(p, _)| {
        (std::cmp::Reverse(p.last_demand), std::cmp::Reverse(p.eligible_seq), p.tie_key)
    });
    let mut out = Vec::with_capacity(tier.len() + rest.len());
    out.extend(tier.drain(..).map(|(_, item)| item));
    out.extend(rest.into_iter().map(|(_, item)| item));
    out
}

static MIPS: Mutex<Option<Mips>> = Mutex::new(None);

fn with_mips<R>(f: impl FnOnce(&mut Mips) -> R) -> R {
    let mut g = if larp_tracy::connected() {
        match MIPS.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => {
                let _wait = larp_tracy::zone!("mips: wait for the mip store");
                MIPS.lock().unwrap_or_else(|e| e.into_inner())
            }
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        }
    } else {
        MIPS.lock().unwrap_or_else(|e| e.into_inner())
    };
    f(g.get_or_insert_with(Mips::default))
}

/// Buffers registered and not landed: with none, a request's destination
/// is title memory, with no look at the map ([`destination`]).
static BUFFERS: AtomicU64 = AtomicU64::new(0);

/// What a drain puts on the queue for the handles (`Host::texture_send`),
/// in the order queued.
pub(crate) enum Op {
    /// Detiled levels into a change's texture: per subresource, the
    /// footprint of its bytes in `buffer`.
    Upload {
        into: Arc<Hosted>,
        buffer: ID3D12Resource,
        copies: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
        /// Early copy-queue fence value (0: not sent ahead yet).
        early: std::sync::atomic::AtomicU64,
    },
    /// Levels a change keeps, from the texture the handle showed into the
    /// change's: (source subresource, destination subresource).
    Copy { from: Arc<Hosted>, into: Arc<Hosted>, subresources: Vec<(u32, u32)> },
    /// `hosted` is the handle's texture from now on: the copies before
    /// this go ahead of the submission whose drain has it, and the slots
    /// showing the handle are made again after them.
    Shows { handle: u64, hosted: Arc<Hosted> },
}
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Op {}

static OPS: Mutex<Vec<Op>> = Mutex::new(Vec::new());

const AHEAD_MAX_QUEUE: usize = 16_384;

fn ahead_pool() -> Option<&'static crate::texevents::WorkerPool<Weak<Hosted>>> {
    static POOL: OnceLock<Option<crate::texevents::WorkerPool<Weak<Hosted>>>> = OnceLock::new();
    POOL.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
        let count = crate::texevents::texevent_threads_for(logical).min(4);
        match crate::texevents::WorkerPool::start(
            count,
            "larp-mips-ahead",
            Some(AHEAD_MAX_QUEUE),
            crate::host::frame_thread,
            |weak: Weak<Hosted>| {
                if !ahead_allowed_under(crate::commit_pressure::current()) || crate::host::ending_latched() {
                    return;
                }
                if let Some(hosted) = weak.upgrade() {
                    hosted.make_ahead();
                }
            },
        ) {
            Ok(pool) => {
                tracing::info!(workers = pool.worker_count(), "mips: ahead texture worker pool started");
                Some(pool)
            }
            Err(e) => {
                tracing::warn!("mips: no ahead texture workers, drains create mip textures inline: {e}");
                None
            }
        }
    })
    .as_ref()
}

fn push_unique_ahead(hosted: &Arc<Hosted>, out: &mut Vec<Weak<Hosted>>) {
    if hosted.made().is_some() {
        return;
    }
    let ptr = Arc::as_ptr(hosted);
    if !out.iter().any(|w| Weak::as_ptr(w) == ptr) {
        out.push(Arc::downgrade(hosted));
    }
}

fn collect_ahead_op(op: &Op, out: &mut Vec<Weak<Hosted>>) {
    match op {
        Op::Upload { into, .. } | Op::Copy { into, .. } => push_unique_ahead(into, out),
        Op::Shows { hosted, .. } => push_unique_ahead(hosted, out),
    }
}

fn collect_ahead_targets(ops: &[Op], out: &mut Vec<Weak<Hosted>>) {
    for op in ops {
        collect_ahead_op(op, out);
    }
}

fn push_ahead(targets: Vec<Weak<Hosted>>) {
    if targets.is_empty()
        || crate::host::ending_latched()
        || !ahead_allowed_under(crate::commit_pressure::current())
    {
        return;
    }
    let Some(pool) = ahead_pool() else { return };
    for target in targets {
        if !pool.push(target) {
            break;
        }
    }
}

fn queue(ops: impl IntoIterator<Item = Op>, ahead: &mut Vec<Weak<Hosted>>) {
    let mut queued = OPS.lock().unwrap_or_else(|e| e.into_inner());
    for op in ops {
        collect_ahead_op(&op, ahead);
        queued.push(op);
    }
}

/// What waits for the submission about to start, in order, together with the
/// highest pending reclaim `batch_id` watermark queued ahead of it.
pub(crate) fn take() -> (Vec<Op>, u64) {
    let mut g = if larp_tracy::connected() {
        match OPS.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => {
                let _wait = larp_tracy::zone!("mips: wait for queued copies");
                OPS.lock().unwrap_or_else(|e| e.into_inner())
            }
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        }
    } else {
        OPS.lock().unwrap_or_else(|e| e.into_inner())
    };
    let ops = std::mem::take(&mut *g);
    let watermark = if HAS_UNSTAMPED_FENCES.load(Ordering::Acquire) {
        PENDING_FENCE_WATERMARK.load(Ordering::Acquire)
    } else {
        0
    };
    (ops, watermark)
}

/// Stamps actual submitted queue fences onto all unstamped reclaim drains and
/// promotions with `batch_id <= watermark`. Acquires ONLY leaf lock `MIPS`
/// (`self.submitted -> MIPS`, never `TEXHEAP`/`GATE`/`READY`).
pub(crate) fn stamp_submitted_fences(watermark: u64, fences: crate::host::QueueFences) {
    if watermark == 0 {
        return;
    }
    with_mips(|m| {
        m.reclaim.stamp_submitted_fences(watermark, fences);
        HAS_UNSTAMPED_FENCES.store(m.reclaim.has_unstamped(), Ordering::Release);
    });
}

/// Inspects the queued ops slice under `OPS`'s lock without removing them
/// (`Host::mips_early_send`).
pub(crate) fn peek_ops_slice<R>(f: impl FnOnce(&[Op]) -> R) -> R {
    let g = OPS.lock().unwrap_or_else(|e| e.into_inner());
    f(&g)
}

/// The record of `handle`, or the premise its use breaks: not of a
/// handle's shape or never handed out ([`UNKNOWN`]), released ([`STALE`]).
fn record(m: &mut Mips, handle: u64) -> Result<&mut Record, usize> {
    record_in(&mut m.slots, handle)
}

/// [`record`], in the handles' slots alone (beside the store).
fn record_in(slots: &mut [Slot], handle: u64) -> Result<&mut Record, usize> {
    let (index, generation) = parts(handle).ok_or(UNKNOWN)?;
    let slot = slots.get_mut(index as usize).ok_or(UNKNOWN)?;
    if generation == 0 {
        return Err(UNKNOWN);
    }
    if slot.generation != generation {
        return Err(STALE);
    }
    slot.record.as_mut().ok_or(STALE)
}

/// Opens a change of `r` to the levels from `first` on, bringing `new`:
/// with the store's texture of its name if it has one (no read), else a
/// texture of its own.
// Layouts have at most 16 mip levels. Keep a mask of completed title
// levels per slice, with up to four slices inline (zero extra crate deps).
// A volume uses slice 0.
#[derive(Clone, Debug)]
enum PieceMasks {
    Inline { bits: [u16; 4], len: u8 },
    Heap(Vec<u16>),
}

impl PieceMasks {
    fn new() -> Self {
        Self::Inline { bits: [0; 4], len: 0 }
    }

    fn as_slice(&self) -> &[u16] {
        match self {
            Self::Inline { bits, len } => &bits[..usize::from(*len)],
            Self::Heap(v) => v.as_slice(),
        }
    }

    fn mark(&mut self, level: u32, slice: u32) {
        let Some(bit) = 1u16.checked_shl(level) else {
            return;
        };
        let slice = slice as usize;
        match self {
            Self::Inline { bits, len } if slice < 4 => {
                if slice >= usize::from(*len) {
                    *len = (slice + 1) as u8;
                }
                bits[slice] |= bit;
            }
            Self::Inline { bits, len } => {
                let mut v = Vec::with_capacity(slice + 1);
                v.extend_from_slice(&bits[..usize::from(*len)]);
                v.resize(slice + 1, 0);
                v[slice] |= bit;
                *self = Self::Heap(v);
            }
            Self::Heap(v) => {
                if slice >= v.len() {
                    v.resize(slice + 1, 0);
                }
                v[slice] |= bit;
            }
        }
    }
}

fn mark_pieces(done: &mut PieceMasks, pieces: impl IntoIterator<Item = (u32, u32)>) {
    for (level, slice) in pieces {
        done.mark(level, slice);
    }
}

// The title can request a range extending past the layout. In particular,
// an exclusive end of 16 must include the top bit without wrapping to 0.
fn level_mask((start, end): (u32, u32)) -> u16 {
    let from = |level| u16::MAX.checked_shl(level).unwrap_or(0);
    from(start) & !from(end)
}

fn missing_in_range(done: &[u16], levels: (u32, u32), slices: u32) -> usize {
    let mask = level_mask(levels);
    let expected = levels.1.saturating_sub(levels.0) as usize * slices as usize;
    let present: usize = done
        .iter()
        .take(slices as usize)
        .map(|bits| (bits & mask).count_ones() as usize)
        .sum();
    expected - present
}

fn missing_pieces(shape: &Shape, new: (u32, u32), done: &[u16]) -> usize {
    let layout = shape.layout();
    let volume = layout.desc.dimension == larp_formats::texture::Dimension::Tex3d;
    let slices = if volume { 1 } else { layout.slices };
    missing_in_range(done, (new.0, new.1.min(layout.desc.mips)), slices)
}

/// Maximum failed + outstanding repair attempts allowed per handle before
/// waiting for a whole recovery or sufficient drop.
const MAX_REPAIR_ATTEMPTS: u32 = 2;

#[cfg(not(test))]
#[inline]
fn is_unmade(hosted: &Hosted) -> bool {
    hosted.unmade()
}

#[cfg(test)]
std::thread_local! {
    static TEST_UNMADE: std::cell::RefCell<HashSet<usize>> = std::cell::RefCell::new(HashSet::new());
}

#[cfg(test)]
fn is_unmade(hosted: &Hosted) -> bool {
    hosted.unmade()
        || TEST_UNMADE.with(|set| set.borrow().contains(&(std::ptr::from_ref(hosted) as usize)))
}

fn whole_only_layout(layout: &larp_formats::texture::Layout) -> bool {
    layout.thick
        || layout.desc.dimension == larp_formats::texture::Dimension::Tex3d
        || layout.desc.samples != 1
}

/// Computes the finest title level `covered` (`0..=mips`) from which every
/// level `covered..mips` (across all slices) is expected to be whole once all
/// queued FIFO changes in `r.changes` complete.
fn expected_whole_first(r: &Record, mips: u32, whole_only: bool) -> u32 {
    let mut covered = match &r.shown {
        Some((shown_first, _, old))
            if r.shown_whole && !is_unmade(old) && (!whole_only || *shown_first == 0) =>
        {
            (*shown_first).min(mips)
        }
        _ => mips,
    };
    for c in &r.changes {
        let (Some(shape), Some(hosted)) = (&c.shape, &c.hosted) else {
            continue;
        };
        if is_unmade(hosted) {
            continue;
        }
        if c.found {
            if !whole_only || c.first == 0 {
                covered = c.first.min(mips);
            }
            continue;
        }
        if c.lost {
            continue;
        }
        if c.issued && c.open == 0 && missing_pieces(shape, c.new, c.done.as_slice()) > 0 {
            continue;
        }
        if whole_only && c.first != 0 {
            continue;
        }
        if c.first < covered && !(c.new.0 <= c.first && c.new.1.min(mips) >= covered) {
            continue;
        }
        covered = c.first.min(mips);
    }
    covered
}

/// Exclusive repair end level for an in-place growth to `first` (strictly finer
/// than `before`), when an earlier gap leaves levels beyond `before` unheld.
fn repair_end(r: &Record, first: u32, before: u32) -> Option<u32> {
    if first >= before {
        return None;
    }
    let pending_repairs = r.changes.iter().filter(|c| c.again).count() as u32;
    if r.short.saturating_add(pending_repairs) >= MAX_REPAIR_ATTEMPTS {
        return None;
    }
    let shape0 = crate::texevents::handle_shape(&r.key, 0)?;
    let layout = shape0.layout();
    let mips = layout.desc.mips;
    if mips == 0 {
        return None;
    }
    let whole_only = whole_only_layout(layout);
    if whole_only && first != 0 {
        return None;
    }
    let covered = expected_whole_first(r, mips, whole_only);
    (covered > before).then_some(covered)
}

fn open_change(store: &mut Store, r: &mut Record, first: u32, new: (u32, u32), again: bool) {
    let shape = crate::texevents::handle_shape(&r.key, first);
    let name = r.range.content.filter(|_| !r.range.cpu_read).map(|c| Name { path: c.path, index: c.index, first });
    let found = match (&shape, name) {
        (Some(_), Some(name)) => store.find(name, &r.key, r.range.texinfo),
        _ => None,
    };
    let (hosted, found, found_hashes) = match found {
        Some((hosted, hashes)) => (Some(hosted), true, hashes),
        None => (shape.as_deref().and_then(Hosted::for_handle), false, None),
    };
    if shape.is_none() {
        premise(PLACE, || {
            format!(
                "the layout library knows no console layout of texinfo {:#x}'s description (class {:#x}): its levels \
                 are not uploaded",
                r.range.texinfo, r.range.class
            )
        });
    }
    let id = r.next_change;
    r.next_change += 1;
    r.bump_mutation_epoch();
    r.target = first;
    r.changes.push_back(Change {
        id,
        first,
        new,
        shape,
        hosted,
        open: 0,
        issued: false,
        done: PieceMasks::new(),
        lost: false,
        again,
        name,
        found,
        found_hashes,
        hashes: Hashes::new(),
    });
}

/// The levels of `r`'s description.
fn levels_of(r: &Record) -> u32 {
    crate::texevents::handle_shape(&r.key, 0).map_or(0, |s| s.layout().desc.mips)
}

/// A handle for `range`, with a host texture of its levels being filled: the
/// change is open until [`issued`]. Never 0.
pub fn hand_out(range: &Range) -> u64 {
    add(if range.kind == Kind::Whole { HANDED_WHOLE } else { HANDED_IN_PLACE }, 1);
    let key = crate::resource::placed_desc_key(&range.desc);
    if range.content.is_none() && !range.cpu_read {
        let texinfo = range.texinfo;
        premise(KEPT_UNNAMED, || format!("texinfo {texinfo:#x} handed out with no name: its textures are not kept"));
    }
    let mut record = Record {
        range: *range,
        key,
        shown: None,
        shown_name: None,
        shown_whole: false,
        shown_hashes: None,
        target: range.first,
        changes: VecDeque::new(),
        next_change: 0,
        mutation_epoch: next_mutation_epoch(),
        short: 0,
        cpu_slices: BTreeMap::new(),
        cpu_image: None,
        loaded: None,
        demand_frame: crate::frame::current(),
        return_eligible_seq: 0,
    };
    let mips = levels_of(&record);
    let mut evicted = Vec::new();
    let handle = with_mips(|m| {
        open_change(&mut m.store, &mut record, range.first, (range.first, mips.max(range.first)), false);
        insert(m, record, &mut evicted)
    });
    drop(evicted);
    handle
}

/// `record` under a handle of its own: [`HANDLE`] (no record's) when every
/// index is in use.
fn insert(m: &mut Mips, record: Record, evicted: &mut Vec<Arc<Hosted>>) -> u64 {
    let index = match m.free.pop_front() {
        Some(i) => i,
        None if m.slots.len() < 1 << INDEX_BITS => {
            m.slots.push(Slot { generation: 1, record: None });
            m.slots.len() as u32 - 1
        }
        None => {
            premise(UNKNOWN, || "every handle index is in use: a handle of no record is handed out".into());
            let_go(&mut m.store, &record, evicted);
            return HANDLE;
        }
    };
    let has_unsent = record.loaded.as_ref().is_some_and(|l| l.unsent.is_some());
    let slot = &mut m.slots[index as usize];
    slot.record = Some(record);
    if has_unsent {
        LOADED_UNSENT.fetch_add(1, Ordering::Release);
    }
    handle_of(index, slot.generation)
}

/// The record of a mip handle, or the premise its use breaks ([`record`]'s,
/// or [`OTHER_KIND`] for a loaded handle).
fn mip_record(m: &mut Mips, handle: u64) -> Result<&mut Record, usize> {
    record(m, handle).and_then(|r| if r.loaded.is_some() { Err(OTHER_KIND) } else { Ok(r) })
}

/// `handle`'s record goes and its index is free: a handle used from now on
/// names no record. Its registry entry leaves with it
/// (`crate::texevents::handle_released`, under the handles' lock: a change
/// that completes on a worker finds the record gone, and shows nothing at
/// the handle again).
fn free(m: &mut Mips, handle: u64) {
    let Some((index, _)) = parts(handle) else { return };
    let Some(slot) = m.slots.get_mut(index as usize) else { return };
    if let Some(r) = &slot.record {
        if r.loaded.as_ref().is_some_and(|l| l.unsent.is_some()) {
            LOADED_UNSENT.fetch_sub(1, Ordering::AcqRel);
        }
        notify_unstored_release(r);
    }
    slot.record = None;
    slot.generation = slot.generation.wrapping_add(1).max(1);
    m.free.push_back(index);
    crate::texevents::handle_released(handle);
}

/// The in-place handle's level set becomes the levels from `first` on
/// (fewer than it holds: a growth, whose new levels' reads follow; more: a
/// drop, with no read). The change is open until [`issued`]; the handle
/// shows its levels as before until the change is complete. A change may be
/// opened while an earlier one of the handle still waits for its reads: they
/// complete in the order they were opened.
///
/// Returns `Some(end)` (exclusive title level) on an eligible growth when an
/// earlier gap leaves levels beyond the previous target unheld and the front
/// end should expand its reads to cover `[first, end)`.
pub fn set_levels(handle: u64, first: u32) -> Option<u32> {
    with_mips(|m| {
        if let Err(kind) = mip_record(m, handle).map(|_| ()) {
            premise(kind, || format!("set_levels({handle:#x}, {first})"));
            return None;
        }
        let Ok(r) = record_in(&mut m.slots, handle) else { return None };
        r.demand_frame = crate::frame::current();
        let before = r.target;
        add(if first < before { GROWN } else { SHRUNK }, 1);
        let repair = repair_end(r, first, before);
        let new_end = repair.unwrap_or_else(|| before.max(first));
        open_change(&mut m.store, r, first, (first, new_end), repair.is_some());
        if let Some(c) = r.changes.back_mut() {
            if c.found || c.shape.is_none() || c.hosted.is_none() {
                c.new = (first, before.max(first));
                c.again = false;
                return None;
            }
            if repair.is_some() {
                return repair;
            }
        }
        None
    })
}

/// Whether the front end makes the storage reads of the handle's open
/// change: not for one whose texture was found in the store (but with
/// [`kept_check`], which reads it to compare). A handle not known reads, as
/// before ([`read_into`] counts it).
pub fn wants_reads(handle: u64) -> bool {
    with_mips(|m| match mip_record(m, handle) {
        Ok(r) => kept_check() || !r.changes.back().is_some_and(|c| !c.issued && c.found),
        Err(_) => true,
    })
}

/// The front end made no read of `len` bytes for a change answered from
/// the store (counted).
pub fn not_read(len: u64) {
    add(READS_SAVED, 1);
    add(READ_BYTES_SAVED, len);
}

/// The destination of one read of the handle's open change: real memory of
/// `len` bytes, for the bytes the title's memory held from `offset` (from
/// the value of the memory field) on. The title's read is issued with this
/// address; the bytes that land in it are this module's. Never null: for a
/// handle not known, or with no open change, the bytes are dropped when they
/// have landed (counted, said once).
pub fn read_into(handle: u64, offset: u64, len: u64) -> *mut u8 {
    if len == 0 {
        return std::ptr::NonNull::<u8>::dangling().as_ptr();
    }
    add(READS, 1);
    add(READ_BYTES, len);
    with_mips(|m| {
        let mut check = None;
        let change = match mip_record(m, handle) {
            Err(kind) => {
                premise(kind, || format!("read_into({handle:#x}, {offset:#x}, {len:#x})"));
                None
            }
            Ok(r) => {
                if offset.saturating_add(len) > r.range.size {
                    let size = r.range.size;
                    premise(PLACE, || {
                        format!("a read {offset:#x}+{len:#x} of handle {handle:#x} runs past its range of {size:#x} bytes")
                    });
                }
                let (key, kind, shifted) = (r.key, r.range.kind, r.range.shifted);
                match r.changes.back_mut().filter(|c| !c.issued) {
                    // A change answered from the store: read only for the
                    // check, which the change does not wait for.
                    Some(c) if c.found => {
                        if let (true, Some(name), Some(shape), Some(hosted)) =
                            (kept_check(), c.name, c.shape.clone(), c.hosted.clone())
                        {
                            check = Some(Box::new(Check {
                                name,
                                key,
                                kind,
                                shifted,
                                first: c.first,
                                new: c.new,
                                shape,
                                hosted,
                                expected: c.found_hashes.clone(),
                            }));
                        } else {
                            premise(KEPT_READ, || {
                                format!("read_into({handle:#x}, {offset:#x}, {len:#x}) of a change answered from the store")
                            });
                        }
                        None
                    }
                    Some(c) => {
                        c.open += 1;
                        Some(c.id)
                    }
                    None => {
                        premise(NO_CHANGE, || format!("read_into({handle:#x}, {offset:#x}, {len:#x}) with no change open"));
                        None
                    }
                }
            }
        };
        let memory = Memory::zeroed(len as usize);
        let at = memory.at;
        m.buffers.insert(
            at as usize,
            Buffer { handle, change, offset, memory, landed: BTreeMap::new(), covered: 0, failed: false, check },
        );
        BUFFERS.fetch_add(1, Relaxed);
        at
    })
}

/// Every read of the handle's open change has been asked for
/// ([`read_into`]): the change is complete when they have all landed, at
/// once if there is none.
pub fn issued(handle: u64) {
    let mut ahead = Vec::new();
    let mut evicted = Vec::new();
    with_mips(|m| {
        if let Err(kind) = mip_record(m, handle).map(|_| ()) {
            return premise(kind, || format!("issued({handle:#x})"));
        }
        let Ok(r) = record_in(&mut m.slots, handle) else { return };
        match r.changes.iter_mut().rev().find(|c| !c.issued) {
            Some(c) => c.issued = true,
            None => return premise(NO_CHANGE, || format!("issued({handle:#x}) with no change open")),
        }
        advance(&mut m.store, handle, r, &mut ahead, &mut evicted);
    });
    drop(evicted);
    push_ahead(ahead);
}

/// Whether a read into the handle is still to land (the title's question
/// before it releases or drops: `tex_mip_release_ready_q`,
/// `tex_mip_drop_ready_q` are true when this is false).
pub fn reads_pending(handle: u64) -> bool {
    with_mips(|m| match mip_record(m, handle) {
        Ok(r) => r.changes.iter().any(|c| c.open > 0),
        Err(kind) => {
            premise(kind, || format!("reads_pending({handle:#x})"));
            false
        }
    })
}

/// The handle is the title's no longer. Its texture is freed when no
/// submission in flight can read it and no slot shows it.
pub fn release(handle: u64) {
    let mut evicted = Vec::new();
    with_mips(|m| {
        let pending = match mip_record(m, handle) {
            Ok(r) => r.changes.iter().any(|c| c.open > 0),
            Err(kind) => return premise(kind, || format!("release({handle:#x})")),
        };
        if pending {
            premise(UNLANDED, || format!("handle {handle:#x} released with reads still to land (dropped as they land)"));
        }
        add(RELEASED, 1);
        if let Ok(r) = record_in(&mut m.slots, handle) {
            let_go(&mut m.store, r, &mut evicted);
        }
        free(m, handle);
    });
    drop(evicted);
}

/// The store's textures `r` uses (its found changes', the one it shows) are
/// let go: those no other user holds are kept ([`Store::release`]).
fn let_go(store: &mut Store, r: &Record, evicted: &mut Vec<Arc<Hosted>>) {
    for c in r.changes.iter().filter(|c| c.found) {
        if let (Some(name), Some(hosted)) = (c.name, &c.hosted) {
            store.release(name, hosted, evicted);
        }
    }
    if let (Some(name), Some((_, _, hosted))) = (r.shown_name, &r.shown) {
        store.release(name, hosted, evicted);
    }
}

/// The title's view write for a texture whose memory field is a handle: the
/// arguments of the console's device method 0x230 as the title's view writer
/// built them (`resource` the texture's description, `desc` the view's, with
/// the handle where the address was: words 10 and 11), and the slot. The
/// slot is made at the next submission after the texture's copies; a handle
/// with no texture yet, or not known, gets a null slot.
///
/// # Safety
/// `resource` and `desc` are readable for the call; `slot` is a descriptor
/// slot the title owns, or 0.
pub unsafe extern "system" fn view(resource: *const [u32; 14], desc: *const [u32; 16], slot: u64) {
    if resource.is_null() || desc.is_null() {
        premise(UNKNOWN, || "a view of a handle with no description".into());
        return;
    }
    // SAFETY: the caller's descriptions.
    let (resource, desc) = unsafe { (resource.read_unaligned(), desc.read_unaligned()) };
    view_of(&resource, &desc, slot, false);
}

/// [`view`], also for device method 0x230 called with a handle
/// (`via_device`: a view writer the front end does not replace; counted).
pub(crate) fn view_of(resource: &[u32; 14], desc: &[u32; 16], slot: u64, via_device: bool) {
    let _zone = larp_tracy::zone_fine!("mips: a view of a handle");
    let handle = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    add(if via_device { VIEWS_DEVICE } else { VIEWS }, 1);
    let first = crate::resource::first_mip(desc);
    with_mips(|m| match record(m, handle) {
        Err(kind) => premise(kind, || format!("a view of {handle:#x} at slot {slot:#x}")),
        Ok(r) => {
            r.demand_frame = crate::frame::current();
            if crate::resource::placed_desc_key(resource) != r.key {
                let (texinfo, class) = (r.range.texinfo, r.range.class);
                premise(OTHER_DESC, || {
                    format!(
                        "a view of handle {handle:#x} (texinfo {texinfo:#x}, class {class:#x}) with description \
                         {resource:x?}, not the handle's {:x?}",
                        r.key
                    )
                });
            }
            // Levels below those shown that a change still on its way
            // brings: the title swapped them in before their reads landed.
            if let Some((shown, ..)) = r.shown
                && first < shown
                && r.changes.iter().any(|c| c.first <= first)
            {
                premise(UNLANDED, || {
                    format!("a view of handle {handle:#x} from level {first}, whose reads have not all landed (shown from {shown})")
                });
            }
        }
    });
    if slot != 0 {
        crate::descriptor::write_mip_view(slot, View::Placed(false, *resource, *desc));
    }
}


/// Where a storage request's destination `[at, at + len)` lies.
pub enum Destination {
    /// In title memory (none of this module's).
    Title,
    /// Inside a transient buffer ([`read_into`]): written there, in the
    /// memory the hold keeps until the request has ended ([`landed`]).
    Buffer(Hold),
    /// At a handle, or partly inside a buffer: no memory to write (counted,
    /// said once).
    Refused,
}

/// Where the storage queue writes a request's bytes, asked when the request
/// is enqueued and kept with it to its end (`larp_hle` dstorage
/// `enqueue_request`, `into_destination`, [`landed`]): from then on the
/// request names the memory, so a buffer's memory is held from then on.
pub fn destination(at: usize, len: usize) -> Destination {
    if is_handle(at as u64) {
        premise(OUTSIDE, || format!("a read names {at:#x}+{len:#x}: a handle, as its destination"));
        return Destination::Refused;
    }
    if BUFFERS.load(Relaxed) == 0 {
        return Destination::Title;
    }
    let end = at.saturating_add(len);
    let found = with_mips(|m| {
        let before = m.buffers.range(..=at).next_back().filter(|&(&a, b)| a + b.memory.len > at);
        let after = m.buffers.range(at..end).next().filter(|&(&a, _)| a > at);
        match (before, after) {
            (Some((&a, b)), None) if end <= a + b.memory.len => {
                Some(Destination::Buffer(Hold { memory: b.memory.clone(), from: at - a, len }))
            }
            (None, None) => Some(Destination::Title),
            _ => None,
        }
    });
    found.unwrap_or_else(|| {
        premise(OUTSIDE, || format!("a read into {at:#x}+{len:#x} runs past a mip handle's buffer"));
        Destination::Refused
    })
}

/// Adds `[from, to)` to `landed` (a buffer's pieces landed: disjoint ranges,
/// start to end), joined with those it meets or touches: the bytes it adds
/// to those covered, and whether it meets bytes already landed.
fn cover(landed: &mut BTreeMap<usize, usize>, from: usize, to: usize) -> (usize, bool) {
    let joined: Vec<(usize, usize)> =
        landed.range(..=to).rev().take_while(|&(_, &end)| end >= from).map(|(&s, &e)| (s, e)).collect();
    let (mut start, mut end, mut before, mut twice) = (from, to, 0, false);
    for (s, e) in joined {
        landed.remove(&s);
        twice |= s < to && e > from;
        before += e - s;
        start = start.min(s);
        end = end.max(e);
    }
    landed.insert(start, end);
    (end - start - before, twice)
}

/// A storage request into `into` ended, `ok` or failed (`larp_hle`
/// dstorage, on the worker, before the status entry after it is written).
/// If that lies in a transient buffer, the bytes it names are landed; the
/// buffer whose every byte has then landed is detiled here and its uploads
/// queued, and the changes this completes are completed here. The request's
/// hold on the buffer's memory goes at the end.
pub fn landed(into: Destination, ok: bool) {
    let Destination::Buffer(hold) = into else { return };
    if hold.len == 0 {
        return;
    }
    // The buffer, once all its bytes have landed, with what its change
    // needs for the detiling (or, a read for the check, the found texture).
    enum Work {
        Change { id: u64, shape: Arc<Shape>, hosted: Arc<Hosted>, new: (u32, u32), cpu: bool, image: Image, origin: (Kind, bool) },
        Check(Box<Check>, Image),
    }
    type Image = Option<(Option<larp_formats::texture::Layout>, u32)>;
    let mut ahead_early = Vec::new();
    let mut evicted_early = Vec::new();
    let complete = with_mips(|m| {
        // The hold keeps the memory, so no other buffer starts at its
        // address: the entry there, if any, is the hold's buffer. None: every
        // byte of it had landed before, all this request's among them.
        let start = hold.memory.at as usize;
        let (from, len) = (hold.from, hold.len);
        let Some(b) = m.buffers.get_mut(&start) else {
            premise(OUTSIDE, || {
                format!("a request of {len:#x} bytes at {from:#x} of a buffer at {start:#x} landed after all its bytes had")
            });
            return None;
        };
        let size = b.memory.len;
        if from + len > size {
            // (Not by `destination`, which refuses it: its bytes are not
            // counted.)
            let handle = b.handle;
            premise(OUTSIDE, || {
                format!("a request of {len:#x} bytes at {from:#x} of handle {handle:#x}'s buffer of {size:#x} runs past it")
            });
            return None;
        }
        let (added, twice) = cover(&mut b.landed, from, from + len);
        b.covered += added;
        b.failed |= !ok;
        if twice {
            let handle = b.handle;
            premise(OUTSIDE, || {
                format!(
                    "a request of {len:#x} bytes at {from:#x} of handle {handle:#x}'s buffer of {size:#x} brings bytes \
                     that had landed (requests that overlap): counted once"
                )
            });
        }
        if b.covered < size {
            return None;
        }
        let mut b = m.buffers.remove(&start)?;
        BUFFERS.fetch_sub(1, Relaxed);
        let handle = b.handle;
        if b.failed {
            premise(UNLANDED, || format!("a read into handle {handle:#x}'s buffer failed: its levels are not uploaded"));
        }
        // A read for the check alone: compared whether the handle lives or
        // not, with no change to wait for it.
        if let Some(check) = b.check.take() {
            if b.failed {
                return None;
            }
            let image = (check.shifted && check.first > 0).then(|| (shifted_layout(&check.key, check.first), check.first));
            return Some((b, Work::Check(check, image)));
        }
        let Ok(r) = record_in(&mut m.slots, handle) else { return None };
        let id = b.change?;
        let cpu = r.range.cpu_read;
        let origin = (r.range.kind, r.range.shifted);
        let c = r.changes.iter_mut().find(|c| c.id == id)?;
        if let (Some(shape), Some(hosted), false) = (c.shape.clone(), c.hosted.clone(), b.failed) {
            let image = (r.range.shifted && c.first > 0).then(|| (shifted_layout(&r.key, c.first), c.first));
            return Some((b, Work::Change { id, shape, hosted, new: c.new, cpu, image, origin }));
        }
        // (Nothing to detile: the change goes on without it.)
        c.lost = true;
        c.open -= 1;
        advance(&mut m.store, handle, r, &mut ahead_early, &mut evicted_early);
        None
    });
    drop(evicted_early);
    push_ahead(ahead_early);
    let Some((b, work)) = complete else { return };
    let handle = b.handle;
    let shifted_image = |image: Image| match image {
        Some((Some(layout), first)) => Some((layout, first)),
        Some((None, first)) => {
            premise(PLACE, || {
                format!(
                    "the layout library knows no console layout of handle {handle:#x}'s description shifted to level \
                     {first}: its read is detiled by the full one"
                )
            });
            None
        }
        None => None,
    };
    // SAFETY: every byte of it has landed.
    let bytes = unsafe { b.memory.bytes() };
    let (id, d, shape, new, origin) = match work {
        Work::Check(check, image) => {
            let image = shifted_image(image);
            let d = detile(&check.shape, &check.hosted, check.new, b.offset, bytes, false, image.as_ref(), DETILED_BYTES, true);
            // (Its upload is not queued: the found texture stays as it is.)
            compare(&check, handle, &d.hashes);
            return;
        }
        Work::Change { id, shape, hosted, new, cpu, image, origin } => {
            let image = shifted_image(image);
            let d = detile(&shape, &hosted, new, b.offset, bytes, cpu, image.as_ref(), DETILED_BYTES, kept_check());
            (id, d, shape, new, origin)
        }
    };
    if d.misplaced {
        let (offset, size) = (b.offset, b.memory.len);
        premise(PLACE, || {
            format!(
                "a read {offset:#x}+{size:#x} of handle {handle:#x} does not hold whole the levels {}..{} it brings where \
                 the layout puts them (size {:#x}, slice size {:#x}, {} slices, {:?}, thick {}, {} samples): what it \
                 does not hold whole is not uploaded",
                new.0,
                new.1,
                shape.layout().size,
                shape.layout().slice_size,
                shape.layout().slices,
                shape.layout().desc.dimension,
                shape.layout().thick,
                shape.layout().desc.samples,
            )
        });
    }
    // The buffer goes here, its bytes in upload memory: the map's reference
    // to its memory with it, which the memory outlives while a request still
    // holds it.
    drop(b);
    let mut ahead = Vec::new();
    let mut evicted = Vec::new();
    with_mips(|m| {
        let Ok(r) = record_in(&mut m.slots, handle) else { return };
        // Queued under the handles' lock, before a completion it allows.
        if let Some(upload) = d.upload {
            queue([upload], &mut ahead);
        }
        for (slice, image) in d.cpu {
            r.cpu_slices.insert(slice, image);
        }
        if r.range.cpu_read && r.cpu_image.is_none() {
            r.cpu_image = cpu_image_of(r, &shape);
        }
        let Some(c) = r.changes.iter_mut().find(|c| c.id == id) else { return };
        let layout = shape.layout();
        let slices = if layout.desc.dimension == larp_formats::texture::Dimension::Tex3d { 1 } else { layout.slices };
        let any_valid = d.done.iter().any(|&(_, slice)| slice < slices);
        if d.misplaced || !any_valid {
            c.lost = true;
        }
        mark_pieces(&mut c.done, d.done.into_iter().filter(|&(_, slice)| slice < slices));
        c.hashes.extend(d.hashes.into_iter().map(|(piece, hash)| (piece, (hash, origin.0, origin.1))));
        c.open -= 1;
        advance(&mut m.store, handle, r, &mut ahead, &mut evicted);
    });
    drop(evicted);
    push_ahead(ahead);
}

/// `D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT`.
const PLACEMENT: u64 = 512;

/// What a buffer's detiling made.
struct Detiled {
    upload: Option<Op>,
    /// The upload memory's mapping, from the start of its buffer (the
    /// footprints' offsets are from there): null with no upload.
    base: *const u8,
    /// The pieces detiled, (level, slice).
    done: Vec<(u32, u32)>,
    /// A level the change brings lies partly in the buffer, or none whole.
    misplaced: bool,
    /// Level 0's slices as plain images, for [`cpu_image`].
    cpu: Vec<(u32, Vec<u8>)>,
    /// Asked for ([`kept_check`]): a hash of each piece detiled, (level,
    /// slice).
    hashes: Vec<((u32, u32), u64)>,
}

/// A hash of a piece detiled into upload memory at `data` (its footprint's
/// offset from there): the bytes of its rows, not the rows' padding.
///
/// # Safety
/// `data` holds the footprint.
unsafe fn piece_hash(data: *const u8, f: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT, rows: u32, row_bytes: u64) -> u64 {
    let mut h = blake3::Hasher::new();
    let (rows, pitch) = (rows as usize, f.Footprint.RowPitch as usize);
    for row in 0..f.Footprint.Depth as usize * rows {
        // SAFETY: the caller's.
        h.update(unsafe { std::slice::from_raw_parts(data.add(f.Offset as usize + row * pitch), row_bytes as usize) });
    }
    let bytes = h.finalize();
    u64::from_le_bytes(bytes.as_bytes()[..8].try_into().expect("eight bytes"))
}

/// The console layout of the description `key` shifted to start at level
/// `first`, as the title shifts it (`desc_rewrite_texture_srv_mip_range`
/// 0x144ECC6C6: the width and the height shifted right by `first`, `first`
/// levels fewer).
fn shifted_layout(key: &[u32; 14], first: u32) -> Option<larp_formats::texture::Layout> {
    let mut k = *key;
    let width = ((u64::from(k[5]) << 32) | u64::from(k[4])) >> (first & 0x3F);
    k[4] = width as u32;
    k[5] = (width >> 32) as u32;
    k[6] >>= first & 0x1F;
    let levels = ((k[7] >> 16) as u16).wrapping_sub(first as u16);
    k[7] = (k[7] & 0xFFFF) | (u32::from(levels) << 16);
    crate::resource::placed_layout(&k)
}

/// Where the layout puts level `level` of slice `slice` in the range's
/// image: `[start, end)`.
fn place(layout: &larp_formats::texture::Layout, level: u32, slice: u32) -> (u64, u64) {
    let m = &layout.mips[level as usize];
    let start = u64::from(slice) * layout.slice_size + m.offset;
    let extent = match m.tail {
        Some(_) => layout.alignment,
        None => u64::from(m.pitch) * u64::from(m.rows) * u64::from(layout.desc.element_bytes),
    };
    (start, start + extent)
}

/// The subresource of `hosted` (of `shape`) that holds title level `level`
/// of slice `slice`, if it holds it.
fn subresource(shape: &Shape, hosted: &Hosted, level: u32, slice: u32) -> Option<u32> {
    let (base, held) = shape.levels();
    if level < held.max(base) {
        return None;
    }
    let d = hosted.desc();
    let mips = u32::from(d.MipLevels).max(1);
    let slices = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(d.DepthOrArraySize).max(1) };
    (level - base < mips && slice < slices).then_some(slice * mips + level - base)
}

/// The footprint of subresource `sub` of a texture of description `d`, its
/// rows, the bytes of a row with no padding, and its bytes.
fn footprint(d: &D3D12_RESOURCE_DESC, sub: u32) -> Option<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64, u64)> {
    let host = crate::host::host()?;
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let (mut rows, mut row_bytes, mut bytes) = (0u32, 0u64, 0u64);
    // SAFETY: outputs for one subresource.
    unsafe {
        host.device.GetCopyableFootprints(
            d,
            sub,
            1,
            0,
            Some(&mut footprint),
            Some(&mut rows),
            Some(&mut row_bytes),
            Some(&mut bytes),
        );
    }
    (bytes != u64::MAX && bytes > 0).then_some((footprint, rows, row_bytes, bytes))
}

/// `layout` with the levels `pieces` names of slice `slice` placed where they
/// lie in a buffer that holds the range's image from `offset`, `len` bytes:
/// one slice of the buffer's size, those levels at their offsets in it (the
/// others at 0, never detiled from it). Its detiling of a level reads the
/// level's bytes where the full layout's would read them in the image.
fn relocated(
    layout: &larp_formats::texture::Layout,
    slice: u32,
    offset: u64,
    len: u64,
    pieces: &[(u32, u32)],
    shift: u32,
) -> larp_formats::texture::Layout {
    let mut r = layout.clone();
    r.slices = 1;
    r.slice_size = len;
    r.size = len;
    for (level, m) in r.mips.iter_mut().enumerate() {
        m.offset = if pieces.contains(&(level as u32 + shift, slice)) { place(layout, level as u32, slice).0 - offset } else { 0 };
    }
    r
}

// A CPU reader needs tight element rows (block rows for BC). Detile once
// into cached memory, then stream the same rows to the upload footprint.
// The existing CPU image represents one plane only. Leave volumes and
// incompatible footprints to the regular detile path.
fn cpu_mip0(
    layout: &larp_formats::texture::Layout,
    tiled: &[u8],
    part: &crate::texture::Part,
    row_bytes: u64,
    upload: &mut [std::mem::MaybeUninit<u8>],
) -> Option<Vec<u8>> {
    let m = layout.mips.first()?;
    let f = part.footprint.Footprint;
    let pitch = f.RowPitch as usize;
    let row = m.width as usize * layout.desc.element_bytes as usize;
    if layout.desc.dimension == larp_formats::texture::Dimension::Tex3d
        || layout.desc.samples != 1
        || f.Depth != 1
        || part.rows != m.height
        || row_bytes != row as u64
        || pitch < row
    {
        return None;
    }
    // GetCopyableFootprints need not include padding after the last row.
    let rows = m.height as usize;
    let span = (rows - 1).checked_mul(pitch)?.checked_add(row)?;
    let dst = upload.get_mut(..span)?;
    let len = row.checked_mul(rows)?;
    let mut image = vec![0; len];
    layout.detile(tiled, 0, part.slice, &mut image, row, len).ok()?;
    if pitch == row {
        dst.write_copy_of_slice(&image);
    } else {
        for (out, src) in dst.chunks_mut(pitch).zip(image.chunks_exact(row)) {
            out[..row].write_copy_of_slice(src);
        }
    }
    Some(image)
}

/// Detiles the levels of `new` whose bytes lie whole in a buffer holding the
/// range's image from `offset` (`bytes`) into upload memory, as uploads into
/// `hosted`, of `shape`. A buffer that holds the whole image is detiled by
/// the layout as it is, whatever its kind (a volume's one level set, read
/// whole). A buffer that holds a part of it is cut by the levels' places,
/// for which the layout's slices must be the title's: one after the other,
/// every level of a slice in it (not 3D, thick or several samples).
///
/// `image`: the layout the range's bytes are in and the title level its
/// level 0 is, where that is not the texture's own ([`Range::shifted`]).
/// The bytes detiled are counted in `count`. With `hashes`, each piece
/// detiled is hashed ([`Detiled::hashes`]).
#[allow(clippy::too_many_arguments)]
fn detile(
    shape: &Shape,
    hosted: &Arc<Hosted>,
    new: (u32, u32),
    offset: u64,
    bytes: &[u8],
    cpu: bool,
    image: Option<&(larp_formats::texture::Layout, u32)>,
    count: usize,
    hashes: bool,
) -> Detiled {
    let _zone = larp_tracy::zone!("mips: detile a read");
    let mut d = Detiled {
        upload: None,
        base: std::ptr::null(),
        done: Vec::new(),
        misplaced: false,
        cpu: Vec::new(),
        hashes: Vec::new(),
    };
    let (layout, shift) = match image {
        Some((layout, shift)) => (layout, *shift),
        None => (shape.layout(), 0),
    };
    let three_d = layout.desc.dimension == larp_formats::texture::Dimension::Tex3d;
    let len = bytes.len() as u64;
    let end = offset + len;
    let whole = offset == 0 && len >= layout.size;
    if !whole && (layout.thick || three_d || layout.desc.samples != 1) {
        d.misplaced = true;
        return d;
    }
    let slices = if three_d { 1 } else { layout.slices };
    let mut pieces = Vec::new();
    for level in new.0.max(shift)..new.1.min(layout.desc.mips + shift) {
        for slice in 0..slices {
            if whole {
                pieces.push((level, slice));
                continue;
            }
            let (a, b) = place(layout, level - shift, slice);
            if a >= offset && b <= end {
                pieces.push((level, slice));
            } else if a < end && b > offset {
                d.misplaced = true;
            }
        }
    }
    if pieces.is_empty() {
        d.misplaced = true;
        return d;
    }
    // Each piece's footprint in the upload memory, from its start.
    let mut parts = Vec::with_capacity(pieces.len());
    let mut total = 0u64;
    for &(level, slice) in &pieces {
        let Some(sub) = subresource(shape, hosted, level, slice) else {
            d.misplaced = true;
            continue;
        };
        let Some((mut f, rows, row_bytes, n)) = footprint(hosted.desc(), sub) else {
            d.misplaced = true;
            continue;
        };
        total = total.next_multiple_of(PLACEMENT);
        f.Offset = total;
        total += n;
        parts.push((level, slice, sub, f, rows, row_bytes, n));
    }
    if parts.is_empty() {
        return d;
    }
    let Some((buffer, at, data)) = crate::texevents::upload_memory(total) else {
        add(NO_UPLOAD, 1);
        return d;
    };
    let mut copies = Vec::with_capacity(parts.len());
    let slices: BTreeSet<u32> = parts.iter().map(|p| p.1).collect();
    for slice in slices {
        // (The title's slice in the layout as it is; the one slice of a
        // relocated one.)
        // Whole reads already use the full layout. Borrow it instead of
        // cloning its mip metadata once per array/cube slice.
        let relocated_layout;
        let (r, in_layout) = if whole {
            (layout, slice)
        } else {
            relocated_layout = relocated(layout, slice, offset, len, &pieces, shift);
            (&relocated_layout, 0)
        };
        let these: Vec<&(u32, u32, u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64, u64)> =
            parts.iter().filter(|p| p.1 == slice).collect();
        let mut cpu_image = None;
        let mut detile_parts = Vec::with_capacity(these.len());
        for &&(level, _, _, footprint, rows, row_bytes, n) in &these {
            let part = crate::texture::Part { mip: level - shift, slice: in_layout, footprint, rows };
            if cpu && level == 0 && shift == 0 {
                // SAFETY: `upload_memory(total)` mapped `total` writable bytes starting at `data`.
                let upload = unsafe {
                    std::slice::from_raw_parts_mut(data.add(footprint.Offset as usize).cast(), n as usize)
                };
                cpu_image = cpu_mip0(r, bytes, &part, row_bytes, upload);
                if cpu_image.is_some() {
                    continue;
                }
            }
            detile_parts.push(part);
        }
        if !detile_parts.is_empty() && !crate::texture::detile_into(r, bytes, data, &detile_parts) {
            add(NOT_DETILED, 1);
            continue;
        }
        for &&(level, slice, sub, f, rows, row_bytes, _) in &these {
            d.done.push((level, slice));
            if hashes {
                // SAFETY: the upload memory holds the footprint, written by
                // the detiling just now.
                d.hashes.push(((level, slice), unsafe { piece_hash(data, &f, rows, row_bytes) }));
            }
            add(count, u64::from(f.Footprint.RowPitch) * u64::from(rows) * u64::from(f.Footprint.Depth));
            let mut f = f;
            f.Offset += at;
            copies.push((sub, f));
        }
        // Publish only after all the other levels in this slice succeeded.
        if let Some(image) = cpu_image {
            d.cpu.push((slice, image));
        } else if cpu && these.iter().any(|p| p.0 == 0) {
            let m = &layout.mips[0];
            let row_bytes = m.width as usize * layout.desc.element_bytes as usize;
            let mut image = vec![0u8; row_bytes * m.height as usize];
            let slice_bytes = image.len();
            if r.detile(bytes, 0, in_layout, &mut image, row_bytes, slice_bytes).is_ok() {
                d.cpu.push((slice, image));
            }
        }
    }
    if !copies.is_empty() {
        d.upload = Some(Op::Upload {
            into: hosted.clone(),
            buffer,
            copies,
            early: std::sync::atomic::AtomicU64::new(0),
        });
        d.base = data.wrapping_sub(at as usize).cast_const();
    }
    d
}

/// The plain image of level 0 of `r` (of `shape`'s layout), once each of its
/// slices was detiled.
fn cpu_image_of(r: &mut Record, shape: &Shape) -> Option<CpuImage> {
    let layout = shape.layout();
    if (r.cpu_slices.len() as u32) < layout.slices {
        return None;
    }
    let m = layout.mips.first()?;
    let slices = std::mem::take(&mut r.cpu_slices);
    let bytes: Vec<u8> = slices.into_values().flatten().collect();
    Some(CpuImage {
        bytes: bytes.into(),
        width: layout.desc.width,
        height: layout.desc.height,
        depth: layout.slices,
        row_bytes: m.width * layout.desc.element_bytes,
        rows: m.height,
    })
}

/// Completes `r`'s changes that are complete, oldest first: each only once
/// the one before it is.
fn advance(
    store: &mut Store,
    handle: u64,
    r: &mut Record,
    ahead: &mut Vec<Weak<Hosted>>,
    evicted: &mut Vec<Arc<Hosted>>,
) {
    while r.changes.front().is_some_and(|c| c.issued && c.open == 0) {
        let Some(c) = r.changes.pop_front() else { break };
        complete(store, handle, r, c, ahead, evicted);
    }
}

/// The change `c` of `handle` is complete: the levels it keeps are copied on
/// the card from the texture the handle shows into its own, which the
/// handle shows from now on, and the drain makes the slots showing the
/// handle again after those copies. Its texture enters the store if it
/// holds every piece of its levels; the texture shown before is let go
/// ([`Store::release`]). A change found in the store shows its texture with
/// no copy (module comment, "Kept textures": the order).
fn complete(
    store: &mut Store,
    handle: u64,
    r: &mut Record,
    c: Change,
    ahead: &mut Vec<Weak<Hosted>>,
    evicted: &mut Vec<Arc<Hosted>>,
) {
    let (Some(shape), Some(hosted)) = (c.shape, c.hosted) else {
        if c.again {
            r.short = r.short.saturating_add(1);
        }
        return;
    };
    if c.found {
        let Some(name) = c.name else {
            if c.again {
                r.short = r.short.saturating_add(1);
            }
            evicted.push(hosted);
            return;
        };
        if is_unmade(&hosted) {
            // Late-refused store hit: balance its user count and retain any good chain.
            store.release(name, &hosted, evicted);
            evicted.push(hosted);
            if c.again {
                r.short = r.short.saturating_add(1);
            }
            return;
        }
        // The texture it shows already: the change's hold is let go.
        if r.shown.as_ref().is_some_and(|(_, _, h)| Arc::ptr_eq(h, &hosted)) {
            store.release(name, &hosted, evicted);
            r.short = 0;
            return;
        }
        exchange(handle, r, c.first, shape.clone(), hosted.clone(), Vec::new(), ahead);
        release_shown(store, r, evicted);
        r.shown = Some((c.first, shape, hosted));
        (r.shown_name, r.shown_whole, r.shown_hashes) = (Some(name), true, c.found_hashes);
        r.short = 0;
        return;
    }
    let layout = shape.layout();
    let slices = if layout.desc.dimension == larp_formats::texture::Dimension::Tex3d { 1 } else { layout.slices };
    let missing = missing_pieces(&shape, c.new, c.done.as_slice());
    if missing > 0 {
        premise(PLACE, || {
            format!(
                "handle {handle:#x}: {missing} of the (level, slice) pieces of levels {}..{} it brings were in no read \
                 whole: not uploaded",
                c.new.0, c.new.1
            )
        });
    }
    let shown_good = r.shown.as_ref().and_then(|(first, _, old)| {
        (r.shown_whole && !is_unmade(old)).then_some(*first)
    });
    // The levels it holds already, with nothing brought: no change.
    if c.new.0 == c.new.1 && r.shown.as_ref().is_some_and(|(first, ..)| *first == c.first) {
        if shown_good.is_some() {
            r.short = 0;
        }
        notify_pooled_release(&hosted);
        evicted.push(hosted);
        return;
    }
    // Whether it will hold every piece of its levels, and their hashes.
    let mut whole = missing == 0 && !c.lost && !is_unmade(&hosted);
    let mut hashes = c.hashes;
    let mut ops = Vec::new();
    let kept: Vec<u32> = (c.first..layout.desc.mips).filter(|l| !(c.new.0..c.new.1).contains(l)).collect();
    if !kept.is_empty() {
        match &r.shown {
            Some((_, old_shape, old)) => {
                whole &= r.shown_whole && !is_unmade(old);
                let mut subresources = Vec::new();
                let mut lacking = 0;
                let mut bytes = 0;
                for &level in &kept {
                    for slice in 0..slices {
                        match (subresource(old_shape, old, level, slice), subresource(&shape, &hosted, level, slice)) {
                            (Some(from), Some(to)) => {
                                subresources.push((from, to));
                                bytes += footprint(hosted.desc(), to).map_or(0, |f| f.3);
                                if let Some(&h) = r.shown_hashes.as_ref().and_then(|h| h.get(&(level, slice))) {
                                    hashes.insert((level, slice), h);
                                }
                            }
                            _ => lacking += 1,
                        }
                    }
                }
                if lacking > 0 {
                    whole = false;
                    premise(PLACE, || format!("handle {handle:#x}: {lacking} pieces of the levels it keeps are not in its texture"));
                }
                if !whole && shown_good.is_some_and(|shown_first| c.first <= shown_first || is_unmade(&hosted)) {
                    if c.again {
                        r.short = r.short.saturating_add(1);
                    }
                    notify_pooled_release(&hosted);
                    evicted.push(hosted);
                    return;
                }
                add(CARD_COPIES, subresources.len() as u64);
                add(CARD_BYTES, bytes);
                if !subresources.is_empty() {
                    ops.push(Op::Copy { from: old.clone(), into: hosted.clone(), subresources });
                }
            }
            None => {
                whole = false;
                premise(PLACE, || {
                    format!("handle {handle:#x} keeps levels {kept:?} it never held (its first change brought none): not uploaded")
                });
            }
        }
    }
    if !whole && shown_good.is_some_and(|shown_first| c.first <= shown_first || is_unmade(&hosted)) {
        if c.again {
            r.short = r.short.saturating_add(1);
        }
        notify_pooled_release(&hosted);
        evicted.push(hosted);
        return;
    }
    exchange(handle, r, c.first, shape.clone(), hosted.clone(), ops, ahead);
    let hashes = kept_check().then(|| Arc::new(hashes));
    let indexed = match c.name {
        Some(name) if whole => store.enter(name, r.key, &hosted, hashes.clone(), evicted).then_some(name),
        _ => None,
    };
    release_shown(store, r, evicted);
    r.shown = Some((c.first, shape, hosted));
    r.bump_mutation_epoch();
    (r.shown_name, r.shown_whole, r.shown_hashes) = (indexed, whole, hashes);
    if whole {
        r.short = 0;
    } else if c.again {
        r.short = r.short.saturating_add(1);
    }
}

fn release_shown(store: &mut Store, r: &Record, evicted: &mut Vec<Arc<Hosted>>) {
    if let (Some(name), Some((_, _, hosted))) = (r.shown_name, &r.shown) {
        store.release(name, hosted, evicted);
    } else {
        notify_unstored_release(r);
    }
}

/// Named textures can stay kept until the store actually discards them.
fn notify_unstored_release(r: &Record) {
    if r.shown_name.is_none()
        && let Some((_, _, hosted)) = &r.shown
    {
        notify_pooled_release(hosted);
    }
}

/// `hosted` (of `shape`, from title level `first`) is `handle`'s texture
/// from now on, after `ops`: the registry's entry and the ops under the
/// queue's lock, so a drain takes both or neither (its making of the
/// handle's slots finds the new entry). A texture no drain has sent waits
/// behind the handle's entry until the drain that takes these ops has
/// sent them (`crate::texevents::handle_shows`, `handle_sent`): that drain
/// finds it waiting, as the registry has it before the ops are queued.
fn exchange(
    handle: u64,
    r: &Record,
    first: u32,
    shape: Arc<Shape>,
    hosted: Arc<Hosted>,
    mut ops: Vec<Op>,
    ahead: &mut Vec<Weak<Hosted>>,
) {
    ops.push(Op::Shows { handle, hosted: hosted.clone() });
    collect_ahead_targets(&ops, ahead);
    add(EXCHANGED, 1);
    let mut queued = OPS.lock().unwrap_or_else(|e| e.into_inner());
    crate::texevents::handle_shows(handle, r.key, first, shape, hosted);
    queued.extend(ops);
}

/// A plain image of a texture's level ([`cpu_image`]: level 0;
/// [`level_image`]: the level asked for): tight rows (of blocks for a
/// block-compressed format), slices in order.
#[derive(Clone, Debug)]
pub struct CpuImage {
    pub bytes: std::sync::Arc<[u8]>,
    /// The level's width and height in texels, and its depth (a volume's)
    /// or slices.
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// The bytes of one row (of blocks) in `bytes`, and the rows of a slice.
    pub row_bytes: u32,
    pub rows: u32,
}

/// The plain image of level 0 kept for a handle handed out with
/// [`Range::cpu_read`]; none while level 0 has not been detiled for it.
pub fn cpu_image(handle: u64) -> Option<CpuImage> {
    with_mips(|m| match mip_record(m, handle) {
        Ok(r) => r.cpu_image.clone(),
        Err(kind) => {
            premise(kind, || format!("cpu_image({handle:#x})"));
            None
        }
    })
}

// ---------------------------------------------------------------------------
// Kept textures (module comment).

/// Frames after a drop when its bytes are taken to be free space of the
/// heaps by the allocator's own count: the slots that showed the texture keep it for up to
/// `crate::texevents`' two frames of linger, and its memory goes when the
/// submissions running at the drop have finished (`crate::host::retire`).
const GOING_FRAMES: u64 = 3;

/// A texture of the store.
struct Stored {
    hosted: Arc<Hosted>,
    /// The description it is of: a name found with another is not taken.
    key: [u32; 14],
    /// The handles that show it and the open changes that took it; none:
    /// kept, at `since` in [`Store::kept`], of `bytes`.
    users: u32,
    since: u64,
    bytes: u64,
    /// With [`kept_check`]: its pieces' hashes.
    hashes: Option<Arc<Hashes>>,
}

/// Every complete mip texture on the card by its name (module comment,
/// "Kept textures"). Under the handles' lock.
#[derive(Default)]
struct Store {
    by_name: HashMap<Name, Stored>,
    /// The kept side, least recently kept first: by when, the name.
    kept: BTreeMap<u64, Name>,
    tick: u64,
    kept_bytes: u64,
    /// Dropped textures whose GPU fences have not all retired yet, or that
    /// retired within the last [`GOING_FRAMES`] frames. Unretired entries
    /// NEVER contribute eviction credit (handling cross-queue lag).
    going: VecDeque<TrackedEviction>,
    /// The frame of the last look at the card's memory ([`Store::trim`]).
    looked: Option<u64>,
    /// The base kept-side ceiling before commit pressure (zero without a budget).
    ceiling: u64,
    /// The active kept-side ceiling at that look after commit pressure.
    limit: u64,
    /// Tapered kept-side floor from the last look at the card's memory
    /// ([`kept_floor`]); `None` when no budget was reported.
    floor: Option<u64>,
}

impl Store {
    /// The texture of `name` for a change of a handle of description `key`
    /// (texinfo `texinfo`, for the premise), now one of its users, with its
    /// hashes; none: not on the card (counted).
    fn find(&mut self, name: Name, key: &[u32; 14], texinfo: usize) -> Option<(Arc<Hosted>, Option<Arc<Hashes>>)> {
        let Some(s) = self.by_name.get_mut(&name) else {
            add(NOT_FOUND, 1);
            return None;
        };
        if s.key != *key {
            let other = s.key;
            premise(KEPT_OTHER_DESC, || {
                format!("{name:?} (texinfo {texinfo:#x}) asked for with description {key:x?}; the store's is of {other:x?}")
            });
            add(NOT_FOUND, 1);
            return None;
        }
        if is_unmade(&s.hosted) {
            add(NOT_FOUND, 1);
            return None;
        }
        if s.users == 0 {
            self.kept.remove(&s.since);
            self.kept_bytes = self.kept_bytes.saturating_sub(s.bytes);
            add(FROM_KEPT, 1);
        } else {
            add(FROM_SHOWN, 1);
        }
        s.users += 1;
        Some((s.hosted.clone(), s.hashes.clone()))
    }

    /// `hosted`, a complete texture of `name` that a handle shows from now
    /// on, made by a change that was not found: the store's, with that
    /// handle its user, unless a texture of the name has users already (it
    /// was read again while another was on its way: shown, not indexed). A
    /// kept one of the name is dropped for it.
    fn enter(
        &mut self,
        name: Name,
        key: [u32; 14],
        hosted: &Arc<Hosted>,
        hashes: Option<Arc<Hashes>>,
        evicted: &mut Vec<Arc<Hosted>>,
    ) -> bool {
        if let Some(s) = self.by_name.get(&name) {
            if s.users > 0 {
                add(NOT_INDEXED, 1);
                return false;
            }
            self.kept.remove(&s.since);
            self.kept_bytes = self.kept_bytes.saturating_sub(s.bytes);
            notify_pooled_release(&s.hosted);
            add(SUPERSEDED, 1);
        }
        if let Some(old) =
            self.by_name.insert(name, Stored { hosted: hosted.clone(), key, users: 1, since: 0, bytes: 0, hashes })
        {
            evicted.push(old.hosted);
        }
        true
    }

    /// One user of `name`'s texture `hosted` lets it go (a handle released,
    /// another texture shown in its place, a found change discarded). With
    /// none left it is kept, if the host made it; else it leaves the store.
    /// Any evicted `Arc<Hosted>` handles are appended to `evicted` so the
    /// caller drops them AFTER releasing `MIPS`.
    fn release(&mut self, name: Name, hosted: &Arc<Hosted>, evicted: &mut Vec<Arc<Hosted>>) {
        let Some(s) = self.by_name.get_mut(&name).filter(|s| Arc::ptr_eq(&s.hosted, hosted)) else { return };
        s.users = s.users.saturating_sub(1);
        if s.users > 0 {
            return;
        }
        let Some(bytes) = s.hosted.bytes() else {
            if let Some(old) = self.by_name.remove(&name) {
                evicted.push(old.hosted);
            }
            return;
        };
        self.tick += 1;
        (s.since, s.bytes) = (self.tick, bytes);
        self.kept.insert(self.tick, name);
        self.kept_bytes += bytes;
        add(KEPT_ENTERED, 1);
        self.trim(None, evicted);
    }

    /// Drops kept textures, least recently kept first, until the host
    /// textures' heaps have the free space the card's budget asks for
    /// (module comment, "The limit"; the bytes dropped whose textures may
    /// not have gone yet count as free). With no budget reported, nothing
    /// is kept. The card is queried once a frame. The ceiling is enforced
    /// at every keep because a frame can release tens of textures.
    /// Evicted `Arc<Hosted>` handles are collected in `evicted` so the caller
    /// drops them AFTER releasing `MIPS`.
    fn trim(&mut self, fences: Option<crate::host::QueueFences>, evicted: &mut Vec<Arc<Hosted>>) {
        if self.kept.is_empty() {
            return;
        }
        let _zone = larp_tracy::zone!("mips: trim kept store");
        let frame = crate::frame::current();
        let pressure = crate::commit_pressure::current();
        if self.looked == Some(frame) {
            self.limit = self.limit.min(kept_limit_under(self.ceiling, pressure));
            self.floor = self.floor.map(|f| f.min(self.limit));
            self.trim_to_limit(frame, fences, evicted);
            return;
        }
        self.looked = Some(frame);
        self.retire_going(crate::host::completed_fences(), frame);
        let Some(f) = crate::cardmem::figures() else {
            premise(KEPT_NO_BUDGET, || {
                "the system reports no budget for the card's memory: nothing is kept, or up to LARP_KEPT_MIPS_MB if set"
                    .into()
            });
            self.ceiling = kept_limit(None, kept_cap());
            self.limit = kept_limit_under(self.ceiling, pressure);
            self.floor = None;
            self.trim_to_limit(frame, fences, evicted);
            return;
        };
        let target = f.target();
        let asked = f.used.saturating_add(f.reserve()).saturating_sub(target);
        self.ceiling = kept_limit(Some(target), kept_cap());
        self.limit = kept_limit_under(self.ceiling, pressure);
        let floor = kept_floor(self.limit, f.used, target, f.budget);
        self.floor = Some(floor);
        self.trim_to_limit(frame, fences, evicted);
        let going = self.going_bytes();
        if asked == 0 {
            return;
        }
        let dedicated = crate::host::host().map_or(0, |h| h.adapter_memory());
        let Some(holes) = free_block_bytes(credits_holes(dedicated), crate::texheap::bytes) else {
            return;
        };
        let mut short = kept_deficit(asked, going, holes);
        while short > 0 && self.kept_bytes > floor {
            let Some(bytes) = self.drop_oldest(frame, fences, evicted) else { break };
            short = short.saturating_sub(bytes);
        }
    }

    /// Active kept-side cap after applying both commit pressure (`self.limit`)
    /// and the VRAM taper (`self.floor`), so a stale `floor` can never override
    /// a tighter commit-pressure ceiling.
    fn effective_cap(&self) -> u64 {
        self.floor.map_or(self.limit, |f| f.min(self.limit))
    }

    fn trim_to_limit(
        &mut self,
        frame: u64,
        fences: Option<crate::host::QueueFences>,
        evicted: &mut Vec<Arc<Hosted>>,
    ) {
        let cap = self.effective_cap();
        while cap == 0 || self.kept_bytes > cap {
            if self.drop_oldest(frame, fences, evicted).is_none() {
                break;
            }
        }
    }

    /// The kept textures `which` picks leave the store (counted, as
    /// [`Store::drop_oldest`]'s): how many. Evicted `Arc<Hosted>` handles are
    /// collected in `evicted` for deferred drop outside `MIPS`.
    /// (LarpCity PR #5691: heap compaction.)
    fn drop_where(&mut self, frame: u64, which: impl Fn(&Stored) -> bool, evicted: &mut Vec<Arc<Hosted>>) -> u64 {
        let picked: Vec<u64> = self
            .kept
            .iter()
            .filter(|(_, name)| self.by_name.get(name).is_some_and(&which))
            .map(|(&since, _)| since)
            .collect();
        let mut dropped = 0;
        for since in picked {
            if let Some(name) = self.kept.remove(&since) {
                if let Some((hosted, _)) = self.drop_named_deferred(frame, name, None) {
                    evicted.push(hosted);
                }
                dropped += 1;
            }
        }
        dropped
    }

    /// The least recently kept texture leaves the store (counted): its
    /// bytes, none with nothing kept. Its `Arc<Hosted>` is pushed to `evicted`
    /// so the caller drops it AFTER releasing `MIPS`.
    fn drop_oldest(
        &mut self,
        frame: u64,
        fences: Option<crate::host::QueueFences>,
        evicted: &mut Vec<Arc<Hosted>>,
    ) -> Option<u64> {
        let (_, name) = self.kept.pop_first()?;
        let (hosted, bytes) = self.drop_named_deferred(frame, name, fences)?;
        evicted.push(hosted);
        Some(bytes)
    }

    /// Immediately enforces commit pressure `pressure` on the kept store without
    /// querying DXGI, collecting evicted `Hosted` handles in `evicted` so the
    /// caller drops them AFTER releasing `MIPS`.
    fn trim_for_commit_pressure(
        &mut self,
        pressure: crate::commit_pressure::CommitPressure,
        frame: u64,
        evicted: &mut Vec<Arc<Hosted>>,
    ) {
        self.limit = self.limit.min(kept_limit_under(self.ceiling, pressure));
        self.floor = self.floor.map(|f| f.min(self.limit));
        let cap = self.effective_cap();
        while cap == 0 || self.kept_bytes > cap {
            let Some((_, name)) = self.kept.pop_first() else {
                break;
            };
            if let Some((hosted, _)) = self.drop_named_deferred(frame, name, None) {
                evicted.push(hosted);
            }
        }
    }

    /// Kept texture `name`, out of [`Store::kept`] already, leaves the store
    /// (counted) and returns `(Arc<Hosted>, bytes)` for deferred drop outside `MIPS`.
    fn drop_named_deferred(
        &mut self,
        frame: u64,
        name: Name,
        fences: Option<crate::host::QueueFences>,
    ) -> Option<(Arc<Hosted>, u64)> {
        let _ = frame;
        let s = self.by_name.remove(&name)?;
        notify_pooled_release(&s.hosted);
        self.kept_bytes = self.kept_bytes.saturating_sub(s.bytes);
        self.going.push_back(TrackedEviction {
            bytes: s.bytes,
            fences: fences.unwrap_or_else(crate::host::started_fences),
            retired_frame: None,
        });
        add(DROPPED, 1);
        add(DROPPED_BYTES, s.bytes);
        crate::cardmem::add(crate::cardmem::KEPT_DROPPED, 1);
        crate::cardmem::add(crate::cardmem::KEPT_DROPPED_BYTES, s.bytes);
        Some((s.hosted, s.bytes))
    }

    /// Marks evictions as retired ONLY once every queue in `fences` has retired
    /// (no premature credit under cross-queue lag) and prunes entries older
    /// than [`GOING_FRAMES`] post-retirement.
    fn retire_going(&mut self, completed: crate::host::QueueFences, frame: u64) {
        for entry in &mut self.going {
            if entry.retired_frame.is_none() && completed.retired(entry.fences) {
                entry.retired_frame = Some(frame);
            }
        }
        self.going.retain(|entry| match entry.retired_frame {
            None => true,
            Some(at) => frame < at.saturating_add(GOING_FRAMES),
        });
    }

    /// Total evicted bytes still tracked in `self.going` (both in-flight before
    /// GPU fence retirement and within `GOING_FRAMES` post-retirement), used to
    /// damp repeat frame-over-frame trims in `Store::trim`.
    fn going_bytes(&self) -> u64 {
        self.going
            .iter()
            .fold(0u64, |acc, entry| acc.saturating_add(entry.bytes))
    }

    /// Evicted bytes whose last GPU fence across ALL queues has already retired.
    #[cfg(test)]
    fn retired_going_bytes(&self) -> u64 {
        self.going
            .iter()
            .filter(|entry| entry.retired_frame.is_some())
            .fold(0u64, |acc, entry| acc.saturating_add(entry.bytes))
    }
}

/// Small LRU shock absorber kept while VRAM is between the taper end and the
/// hard DXGI budget so panning/mip cycling does not destroy and re-upload textures every frame.
const KEPT_SOFT_FLOOR: u64 = 24 << 20;

/// Smooth kept-mip floor between the soft VRAM target and the hard DXGI budget:
/// - `budget == 0 || used > budget`: `0` (hard drop past DXGI budget for OOM safety)
/// - `used <= target`: `limit` (keep full active ceiling while below soft target)
/// - `target < used < end` (`end = budget - budget / 32`): linear taper to `least`
/// - `end <= used <= budget`: `least = limit.min(KEPT_SOFT_FLOOR)`
fn kept_floor(limit: u64, used: u64, target: u64, budget: u64) -> u64 {
    if budget == 0 || used > budget {
        return 0;
    }
    if used <= target {
        return limit;
    }
    let least = limit.min(KEPT_SOFT_FLOOR);
    let end = budget - budget / 32;
    if used >= end || end <= target {
        return least;
    }
    let span = end - target;
    let remaining = end - used;
    least + ((limit - least) as u128 * remaining as u128 / span as u128) as u64
}

/// Pacing and anti-ping-pong planner for aside/back texture migration.
const PLACES_EVERY: u64 = 8;
const PLACES_EVERY_SMALL_ASIDE: u64 = 12;
const PLACES_EVERY_SMALL_BACK: u64 = 16;
const PLACES_MOST_BYTES: u64 = 64 << 20;
const PLACES_MOST_BYTES_SMALL: u64 = 16 << 20;
const PLACES_MOST_TEXTURES: usize = 32;
const PLACES_MOST_TEXTURES_SMALL: usize = 12;
const BACK_MOST_TEXTURES: usize = 128;
const BACK_MOST_TEXTURES_SMALL: usize = 24;
const BACK_MOST_REFUSED: u32 = 64;
/// Cooldown after moving textures aside before moving any back, preventing
/// 8-frame PCIe ping-pong while VRAM hovers near the hard budget ceiling.
const ASIDE_TO_BACK_COOLDOWN: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaceMove {
    Aside(u64),
    Back(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlacesPlan {
    aside: bool,
    wanted: u64,
    most_bytes: u64,
    most_textures: usize,
    most_refused: u32,
    next_every: u64,
}

fn places_plan(
    change: PlaceMove,
    small_card: bool,
    over_target: bool,
    frame: u64,
    last_aside_frame: u64,
) -> Option<PlacesPlan> {
    match change {
        PlaceMove::Aside(wanted) => Some(PlacesPlan {
            aside: true,
            wanted,
            most_bytes: wanted.min(if small_card { PLACES_MOST_BYTES_SMALL } else { PLACES_MOST_BYTES }),
            most_textures: if small_card { PLACES_MOST_TEXTURES_SMALL } else { PLACES_MOST_TEXTURES },
            most_refused: COMPACT_MOST_REFUSED,
            next_every: if small_card { PLACES_EVERY_SMALL_ASIDE } else { PLACES_EVERY },
        }),
        PlaceMove::Back(wanted) => {
            if last_aside_frame != 0 && frame.saturating_sub(last_aside_frame) < ASIDE_TO_BACK_COOLDOWN {
                return None;
            }
            if small_card && wanted == 0 && over_target {
                return None;
            }
            Some(PlacesPlan {
                aside: false,
                wanted,
                most_bytes: if small_card { PLACES_MOST_BYTES_SMALL } else { PLACES_MOST_BYTES },
                most_textures: if small_card { BACK_MOST_TEXTURES_SMALL } else { BACK_MOST_TEXTURES },
                most_refused: BACK_MOST_REFUSED,
                next_every: if small_card { PLACES_EVERY_SMALL_BACK } else { PLACES_EVERY },
            })
        }
    }
}

/// Effective kept-mip ceiling under commit `pressure`:
/// - `Normal`: unchanged
/// - `Tight`: halved (`limit / 2`)
/// - `Critical`: `0` (no mips kept)
pub(crate) fn kept_limit_under(limit: u64, pressure: crate::commit_pressure::CommitPressure) -> u64 {
    use crate::commit_pressure::CommitPressure;
    match pressure {
        CommitPressure::Normal => limit,
        CommitPressure::Tight => limit / 2,
        CommitPressure::Critical => 0,
    }
}

/// Whether speculative mip-ahead dispatch is allowed at commit `pressure`.
pub(crate) fn ahead_allowed_under(pressure: crate::commit_pressure::CommitPressure) -> bool {
    pressure != crate::commit_pressure::CommitPressure::Critical
}

/// Immediately trims kept mip textures to the new commit-pressure ceiling,
/// dropping evicted `Arc<Hosted>` handles AFTER releasing `MIPS`.
pub(crate) fn trim_kept(pressure: crate::commit_pressure::CommitPressure) {
    let frame = crate::frame::current();
    let evicted = {
        let mut g = MIPS.lock().unwrap_or_else(|e| e.into_inner());
        let mut evicted = Vec::new();
        if let Some(m) = g.as_mut() {
            m.store.trim_for_commit_pressure(pressure, frame, &mut evicted);
        }
        evicted
    };
    drop(evicted);
}

/// Non-blocking variant of [`trim_kept`] for emergency OOM reclaim paths so
/// allocation callers can never deadlock if `MIPS` is already held.
pub(crate) fn trim_kept_nonblocking(pressure: crate::commit_pressure::CommitPressure) {
    let frame = crate::frame::current();
    let evicted = {
        let Ok(mut g) = MIPS.try_lock() else {
            return;
        };
        let mut evicted = Vec::new();
        if let Some(m) = g.as_mut() {
            m.store.trim_for_commit_pressure(pressure, frame, &mut evicted);
        }
        evicted
    };
    drop(evicted);
}

/// An explicit launch limit takes precedence over the target-based ceiling,
/// with a budget for the card's memory (`target`) or without one (then
/// nothing is kept unless the limit asks for it).
fn kept_limit(target: Option<u64>, cap: Option<u64>) -> u64 {
    match (cap, target) {
        (Some(cap), _) => cap,
        (None, Some(target)) => (target / 24).clamp(128 << 20, 512 << 20),
        (None, None) => 0,
    }
}

/// `LARP_KEPT_MIPS_MB=<n>`: an optional override of [`kept_limit`], in MiB.
fn kept_cap() -> Option<u64> {
    static CAP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        let cap = parse_kept_cap(std::env::var("LARP_KEPT_MIPS_MB").ok().as_deref());
        if let Some(bytes) = cap {
            tracing::info!(mb = bytes >> 20, "kept mip levels: no more than this kept (LARP_KEPT_MIPS_MB)");
        }
        cap
    })
}

fn parse_kept_cap(value: Option<&str>) -> Option<u64> {
    let mb: u64 = value?.trim().parse().ok()?;
    Some(mb.min(1 << 20) << 20)
}

#[cfg(test)]
mod kept_cap_tests {
    use super::{
        KEPT_SOFT_FLOOR, PlaceMove, Store, ahead_allowed_under, kept_floor, kept_limit,
        kept_limit_under, parse_kept_cap, places_plan,
    };
    use crate::commit_pressure::CommitPressure::{Critical, Normal, Tight};

    #[test]
    fn commit_pressure_halves_then_empties_kept_ceiling_and_pauses_ahead() {
        let base = 512 << 20;
        assert_eq!(kept_limit_under(base, Normal), base);
        assert_eq!(kept_limit_under(base, Tight), base / 2);
        assert_eq!(kept_limit_under(base, Critical), 0);
        assert!(ahead_allowed_under(Normal));
        assert!(ahead_allowed_under(Tight));
        assert!(!ahead_allowed_under(Critical));
    }

    #[test]
    fn kept_floor_tapers_linearly_on_b570_and_handles_edge_cases() {
        let mib = 1u64 << 20;
        let budget = 9216 * mib;
        let target = 8640 * mib;
        let limit = 360 * mib;

        // Full active ceiling below or at soft target (even when used + reserve > target).
        assert_eq!(kept_floor(limit, 8100 * mib, target, budget), limit);
        assert_eq!(kept_floor(limit, 8400 * mib, target, budget), limit);
        assert_eq!(kept_floor(limit, 8640 * mib, target, budget), limit);

        // Exact midpoint between target (8640) and end (9216 - 288 = 8928) is 8784.
        assert_eq!(kept_floor(limit, 8784 * mib, target, budget), 192 * mib);

        // Soft floor from end (8928) through hard budget (9216), then hard drop to 0 past budget.
        assert_eq!(kept_floor(limit, 8928 * mib, target, budget), KEPT_SOFT_FLOOR);
        assert_eq!(kept_floor(limit, 9100 * mib, target, budget), KEPT_SOFT_FLOOR);
        assert_eq!(kept_floor(limit, 9216 * mib, target, budget), KEPT_SOFT_FLOOR);
        assert_eq!(kept_floor(limit, 9217 * mib, target, budget), 0);

        // Monotonic non-increasing across 8000..=9300 MiB and never exceeds limit.
        let mut prev = kept_floor(limit, 8000 * mib, target, budget);
        assert_eq!(prev, limit);
        for mb in 8001..=9300 {
            let cur = kept_floor(limit, mb * mib, target, budget);
            assert!(cur <= prev, "non-monotonic at {mb} MiB: {cur} > {prev}");
            assert!(cur <= limit);
            prev = cur;
        }
        assert_eq!(prev, 0);

        // Edge case: limit < KEPT_SOFT_FLOOR (no underflow, constant until hard budget).
        let small = 8 * mib;
        assert_eq!(kept_floor(small, 8100 * mib, target, budget), small);
        assert_eq!(kept_floor(small, 8784 * mib, target, budget), small);
        assert_eq!(kept_floor(small, 9216 * mib, target, budget), small);
        assert_eq!(kept_floor(small, 9217 * mib, target, budget), 0);

        // Edge case: limit == 0 always yields 0.
        assert_eq!(kept_floor(0, 8100 * mib, target, budget), 0);
        assert_eq!(kept_floor(0, 8784 * mib, target, budget), 0);
        assert_eq!(kept_floor(0, 9216 * mib, target, budget), 0);
        assert_eq!(kept_floor(0, 9217 * mib, target, budget), 0);

        // Edge case: budget == 0 yields 0 without divide-by-zero.
        assert_eq!(kept_floor(limit, 0, 0, 0), 0);
        assert_eq!(kept_floor(limit, 1, 0, 0), 0);

        // Edge case: target == 0 (e.g. 256 MiB budget -> end = 248 MiB) still tapers cleanly.
        assert_eq!(kept_floor(limit, 0, 0, 256 * mib), limit);
        assert_eq!(kept_floor(limit, 124 * mib, 0, 256 * mib), 192 * mib);
        assert_eq!(kept_floor(limit, 248 * mib, 0, 256 * mib), KEPT_SOFT_FLOOR);
        assert_eq!(kept_floor(limit, 256 * mib, 0, 256 * mib), KEPT_SOFT_FLOOR);
        assert_eq!(kept_floor(limit, 257 * mib, 0, 256 * mib), 0);

        // Edge case: degenerate target >= end falls back cleanly to least without divide-by-zero.
        assert_eq!(kept_floor(limit, 9000 * mib, 9000 * mib, budget), limit);
        assert_eq!(kept_floor(limit, 9100 * mib, 9000 * mib, budget), KEPT_SOFT_FLOOR);
        assert_eq!(kept_floor(limit, 9217 * mib, 9000 * mib, budget), 0);
    }

    #[test]
    fn commit_pressure_clamps_kept_floor_on_tight_and_critical() {
        let mib = 1u64 << 20;
        let budget = 9216 * mib;
        let target = 8640 * mib;
        let ceiling = 360 * mib;

        // Under Normal with used <= target, floor is Some(ceiling).
        let mut store = Store {
            ceiling,
            limit: ceiling,
            floor: Some(kept_floor(ceiling, 8100 * mib, target, budget)),
            ..Store::default()
        };
        assert_eq!(store.floor, Some(ceiling));
        assert_eq!(store.effective_cap(), ceiling);

        // Tight halves cap even when floor was Some(ceiling).
        let mut evicted = Vec::new();
        store.trim_for_commit_pressure(Tight, 1, &mut evicted);
        assert_eq!(store.limit, ceiling / 2);
        assert_eq!(store.effective_cap(), ceiling / 2);

        // Critical drops cap to 0 even when used <= target.
        store.trim_for_commit_pressure(Critical, 1, &mut evicted);
        assert_eq!(store.limit, 0);
        assert_eq!(store.effective_cap(), 0);

        // When VRAM already tapered below Tight's halved ceiling, Tight keeps the stricter floor
        // and Critical still drops to 0.
        let mut tapered = Store {
            ceiling,
            limit: ceiling,
            floor: Some(kept_floor(ceiling, 9000 * mib, target, budget)),
            ..Store::default()
        };
        assert_eq!(tapered.effective_cap(), KEPT_SOFT_FLOOR);
        tapered.trim_for_commit_pressure(Tight, 1, &mut evicted);
        assert_eq!(tapered.limit, ceiling / 2);
        assert_eq!(tapered.effective_cap(), KEPT_SOFT_FLOOR);
        tapered.trim_for_commit_pressure(Critical, 1, &mut evicted);
        assert_eq!(tapered.limit, 0);
        assert_eq!(tapered.effective_cap(), 0);

        // Fresh-frame taper after commit-pressure reduction scales from the reduced limit.
        let tight_limit = kept_limit_under(ceiling, Tight);
        assert_eq!(kept_floor(tight_limit, 8784 * mib, target, budget), 102 * mib);
        let critical_limit = kept_limit_under(ceiling, Critical);
        assert_eq!(kept_floor(critical_limit, 8100 * mib, target, budget), 0);

        // Defensive clamp in effective_cap(): stale higher floor can never override a lower limit.
        let stale_tight = Store { ceiling, limit: ceiling / 2, floor: Some(ceiling), ..Store::default() };
        assert_eq!(stale_tight.effective_cap(), ceiling / 2);
        let stale_critical = Store { ceiling, limit: 0, floor: Some(ceiling), ..Store::default() };
        assert_eq!(stale_critical.effective_cap(), 0);
    }

    #[test]
    fn places_plan_prevents_aside_back_ping_pong_and_paces_small_cards() {
        let small_aside = places_plan(PlaceMove::Aside(128 << 20), true, true, 100, 0).unwrap();
        assert_eq!(
            (small_aside.most_bytes, small_aside.most_textures, small_aside.next_every),
            (16 << 20, 12, 12)
        );
        // Cooldown blocks immediate Back after an Aside move on all cards.
        assert_eq!(places_plan(PlaceMove::Back(128 << 20), true, false, 150, 100), None);
        assert_eq!(places_plan(PlaceMove::Back(128 << 20), false, false, 219, 100), None);
        // After cooldown: small card skips Back(0) while over target.
        assert_eq!(places_plan(PlaceMove::Back(0), true, true, 220, 100), None);
        let small_back = places_plan(PlaceMove::Back(64 << 20), true, true, 220, 100).unwrap();
        assert_eq!(
            (small_back.most_bytes, small_back.most_textures, small_back.next_every),
            (16 << 20, 24, 16)
        );
        let large_back = places_plan(PlaceMove::Back(0), false, true, 220, 100).unwrap();
        assert_eq!(
            (large_back.most_bytes, large_back.most_textures, large_back.next_every),
            (64 << 20, 128, 8)
        );
    }

    #[test]
    fn the_mip_ceiling_scales_with_the_target_and_honours_explicit_limits() {
        assert_eq!(kept_limit(Some(0), None), 128 << 20);
        assert_eq!(kept_limit(Some(7680 << 20), None), 320 << 20);
        assert_eq!(kept_limit(Some(u64::MAX), None), 512 << 20);
        assert_eq!(kept_limit(Some(7680 << 20), Some(0)), 0);
        assert_eq!(kept_limit(Some(7680 << 20), Some(1024 << 20)), 1024 << 20);
    }

    #[test]
    fn with_no_card_budget_only_an_explicit_limit_keeps_anything() {
        assert_eq!(kept_limit(None, None), 0);
        // LARP_KEPT_MIPS_MB still takes precedence (#2470 item 7).
        assert_eq!(kept_limit(None, Some(256 << 20)), 256 << 20);
        assert_eq!(kept_limit(None, Some(0)), 0);
    }

    #[test]
    fn the_cap_is_megabytes_and_unset_or_unreadable_is_no_cap() {
        assert_eq!(parse_kept_cap(None), None);
        assert_eq!(parse_kept_cap(Some("")), None);
        assert_eq!(parse_kept_cap(Some("lots")), None);
        assert_eq!(parse_kept_cap(Some("-1")), None);
        assert_eq!(parse_kept_cap(Some(" 512 ")), Some(512 << 20));
        assert_eq!(parse_kept_cap(Some("0")), Some(0));
        // Never overflows.
        assert_eq!(parse_kept_cap(Some("18446744073709551615")), Some(1 << 40));
    }
}
/// The bytes of the kept textures (`crate::hostmem`'s line), under the
/// handles' lock.
pub(crate) fn kept_bytes() -> u64 {
    with_mips(|m| m.store.kept_bytes)
}

/// Trim victims and stale compaction placements returned from [`submission`] so
/// the caller drops them strictly AFTER releasing the submission mutex (A3).
#[derive(Default)]
pub(crate) struct SubmissionDrops {
    evicted: Vec<Arc<Hosted>>,
    stale: Vec<maintenance::Placement>,
}

impl SubmissionDrops {
    pub(crate) fn extend(&mut self, mut other: Self) {
        self.evicted.append(&mut other.evicted);
        self.stale.append(&mut other.stale);
    }
}

/// The store's look at the card's memory once per frame (`Host::mips_send`):
/// avoids acquiring the global `MIPS` mutex on every split submission within
/// the same frame. Trimming continues even while compaction waits for copies.
/// Returns trim victims and stale compaction placements to be dropped AFTER the
/// submission mutex is released.
pub(crate) fn submission(submission_fences: crate::host::QueueFences) -> SubmissionDrops {
    static LAST_TRIM_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    let frame = crate::frame::current();
    if LAST_TRIM_FRAME.load(Relaxed) == frame || LAST_TRIM_FRAME.swap(frame, Relaxed) == frame {
        return SubmissionDrops::default();
    }
    let mut evicted = Vec::new();
    {
        let _zone = larp_tracy::zone!("mips: trim before copies");
        with_mips(|m| m.store.trim(Some(submission_fences), &mut evicted));
    }
    let stale = maintenance::submit(frame);
    check_places(frame);
    SubmissionDrops { evicted, stale }
}

/// Lock-free one-way admission seal for fatal run-ending paths (`ending::raise`).
pub(crate) fn seal_compaction_worker() {
    maintenance::seal();
}

/// Stops and joins the background compaction worker cleanly before device or
/// allocator teardown (`Host::drop` / tests).
pub(crate) fn stop_compaction_worker() {
    maintenance::stop();
}

/// Stops and joins the background compaction worker cleanly within `timeout`,
/// detaching the handle if it does not exit in time (`larp_gpu::shutdown`).
/// Returns `true` when the worker exited (or was not running), `false` on timeout.
pub(crate) fn stop_compaction_worker_bounded(timeout: std::time::Duration) -> bool {
    maintenance::stop_bounded(Some(timeout))
}

/// Checks whether sampled-only textures should migrate between Card and L0 `ASIDE`,
/// gated strictly on `texheap::has_aside()` and paced by [`places_plan`].
/// Computes return headroom strictly AFTER subtracting pending promotions and
/// in-flight drains, crediting ONLY fence-retired evictions across all queues.
fn check_places(frame: u64) {
    if !crate::texheap::has_aside() {
        return;
    }
    static NEXT_FRAME: AtomicU64 = AtomicU64::new(0);
    static LAST_ASIDE_FRAME: AtomicU64 = AtomicU64::new(0);
    if frame < NEXT_FRAME.load(Relaxed) {
        return;
    }
    let Some(f) = crate::cardmem::figures() else { return };
    let target = f.target();
    let over_target = f.used > target;
    let aside_taken = crate::texheap::aside_bytes().map_or(0, |[_, taken]| taken);
    let small_card = crate::cardmem::small_card();
    let last_aside = LAST_ASIDE_FRAME.load(Relaxed);
    let mut ahead = Vec::new();
    {
        let Ok(mut guard) = MIPS.try_lock() else { return };
        let Some(m) = guard.as_mut() else { return };
        m.retire_reclaim(crate::host::completed_fences(), frame);
        let headroom = crate::texheap::effective_headroom(
            target,
            f.used,
            m.reclaim.pending_promotion_bytes(),
            m.reclaim.in_flight_drain_bytes(),
        );
        let change = if over_target {
            PlaceMove::Aside(f.used.saturating_sub(target))
        } else if aside_taken > 0 && headroom > (64 << 20) {
            PlaceMove::Back(headroom.saturating_sub(64 << 20))
        } else {
            return;
        };
        let Some(plan) = places_plan(change, small_card, over_target, frame, last_aside) else {
            return;
        };
        let _zone = larp_tracy::zone!("mips: change places card/aside");
        let moved = change_places(m, plan, frame, &mut ahead);
        NEXT_FRAME.store(frame.saturating_add(plan.next_every), Relaxed);
        if plan.aside && moved > 0 {
            LAST_ASIDE_FRAME.store(frame, Relaxed);
        }
    }
    push_ahead(ahead);
}

/// Whether a record is eligible for synchronous Card/ASIDE relocation (`change_places`).
fn change_places_movable(r: &Record, hosted: &Arc<Hosted>) -> bool {
    r.changes.is_empty() && hosted.settled() && r.loaded.is_none() && !r.range.cpu_read
}

/// Collects and orders eligible candidates for `change_places`, filtering
/// `on_aside` placement BEFORE stamping `return_eligible_seq` and excluding
/// draining, blocked, pinned, and alias-shared textures (without excluding
/// unrelated co-resident textures on the same heap).
fn collect_place_candidates(
    m: &mut Mips,
    plan: PlacesPlan,
    frame: u64,
) -> Vec<(Arc<Hosted>, Option<Name>, Vec<u64>)> {
    struct Group {
        hosted: Arc<Hosted>,
        name: Option<Name>,
        handles: Vec<u64>,
        last_demand: u64,
        eligible_seq: u64,
    }
    let mut groups: HashMap<*const Hosted, Group> = HashMap::new();
    let mut blocked: HashSet<*const Hosted> = HashSet::new();
    for (index, slot) in m.slots.iter_mut().enumerate() {
        let Some(r) = slot.record.as_mut() else { continue };
        // Any open change referencing a hosted texture pins that texture.
        for c in &r.changes {
            if let Some(h) = c.hosted.as_ref() {
                blocked.insert(Arc::as_ptr(h));
            }
        }
        let Some((_, _, hosted)) = r.shown.as_ref() else { continue };
        // Filter placement BEFORE stamping `return_eligible_seq` or pushing candidates.
        if plan.aside && hosted.on_aside() {
            continue;
        }
        if !plan.aside && !hosted.on_aside() {
            r.return_eligible_seq = 0;
            continue;
        }
        let desc = hosted.desc();
        let key = Arc::as_ptr(hosted);
        // Exclude draining, RT/DS/UAV/MSAA, pinned (`loaded`/`cpu_read`), or unsettled textures.
        if (desc.Flags.0 & (0x1 | 0x2 | 0x4)) != 0
            || desc.SampleDesc.Count != 1
            || !change_places_movable(r, hosted)
            || m.reclaim.is_texture_draining(key as usize)
        {
            blocked.insert(key);
            continue;
        }
        if !plan.aside && r.return_eligible_seq == 0 {
            r.return_eligible_seq = m.reclaim.alloc_return_seq();
        }
        let handle = handle_of(index as u32, slot.generation);
        let entry = groups.entry(key).or_insert_with(|| Group {
            hosted: hosted.clone(),
            name: r.shown_name,
            handles: Vec::new(),
            last_demand: r.demand_frame,
            eligible_seq: r.return_eligible_seq,
        });
        if entry.name != r.shown_name {
            blocked.insert(key);
        }
        entry.last_demand = entry.last_demand.max(r.demand_frame);
        if r.return_eligible_seq != 0 {
            entry.eligible_seq = if entry.eligible_seq == 0 {
                r.return_eligible_seq
            } else {
                entry.eligible_seq.min(r.return_eligible_seq)
            };
        }
        entry.handles.push(handle);
    }
    let mut eligible: Vec<(ReturnPriority, (Arc<Hosted>, Option<Name>, Vec<u64>))> = Vec::new();
    for (key, g) in groups {
        let alias_shared = g.handles.len() > 1
            || g.name
                .and_then(|name| m.store.by_name.get(&name))
                .is_some_and(|s| s.users > 1);
        let users_ok = match g.name {
            Some(name) => m
                .store
                .by_name
                .get(&name)
                .is_some_and(|s| Arc::ptr_eq(&s.hosted, &g.hosted) && s.users as usize == g.handles.len()),
            None => g.handles.len() == 1,
        };
        if blocked.contains(&key)
            || alias_shared
            || !users_ok
            || m.reclaim.is_texture_draining(key as usize)
        {
            continue;
        }
        let active_demand = g.last_demand.saturating_add(ACTIVE_DEMAND_WINDOW) >= frame;
        let tie_key = g.handles.iter().copied().min().unwrap_or(0);
        let prio = ReturnPriority {
            active_demand,
            eligible_seq: g.eligible_seq,
            last_demand: g.last_demand,
            tie_key,
        };
        eligible.push((prio, (g.hosted, g.name, g.handles)));
    }
    if plan.aside {
        // When draining Card -> ASIDE, evict inactive / coldest textures first.
        eligible.sort_unstable_by_key(|(p, _)| (p.active_demand, p.last_demand, p.tie_key));
        eligible.into_iter().map(|(_, item)| item).collect()
    } else {
        // When promoting/returning ASIDE -> Card, serve active demand first and
        // reserve guaranteed oldest-eligible slots before recency sorting ties.
        order_return_candidates(eligible, plan.most_textures)
    }
}

/// Moves settled sampled-only textures between Card and L0 `ASIDE` via `texheap::move_to`,
/// sharing `compact()`'s exact GPU copy + barrier + descriptor-rebind + fenced release path.
fn change_places(m: &mut Mips, plan: PlacesPlan, frame: u64, ahead: &mut Vec<Weak<Hosted>>) -> usize {
    let Some(host) = crate::host::host() else { return 0 };
    let order = collect_place_candidates(m, plan, frame);
    let target = if plan.aside {
        crate::texheap::MoveTo::Aside
    } else if plan.wanted == 0 {
        crate::texheap::MoveTo::CardFree
    } else {
        crate::texheap::MoveTo::Card
    };
    let (mut moved, mut bytes, mut refused) = (0usize, 0u64, 0u32);
    for (old_hosted, name, handles) in order {
        if moved >= plan.most_textures || bytes >= plan.most_bytes || refused >= plan.most_refused {
            break;
        }
        let Some(old) = old_hosted.made() else { continue };
        let Some(count) = single_plane_subresources(old_hosted.desc()) else { continue };
        let (texture, size) = match crate::texheap::move_to(host, old, target) {
            crate::texheap::MoveResult::Moved(texture, size) => (texture, size),
            crate::texheap::MoveResult::AlreadyThere => continue,
            crate::texheap::MoveResult::Refused => {
                refused += 1;
                continue;
            }
        };
        let new = old_hosted.moved(texture, size, target == crate::texheap::MoveTo::Aside);
        let mut ops = vec![Op::Copy {
            from: old_hosted.clone(),
            into: new.clone(),
            subresources: (0..count).map(|i| (i, i)).collect(),
        }];
        let return_seq = if plan.aside { m.reclaim.alloc_return_seq() } else { 0 };
        for &handle in &handles {
            let Ok(r) = record_in(&mut m.slots, handle) else { continue };
            let Some((first, shape, _)) = r.shown.clone() else { continue };
            exchange(handle, r, first, shape.clone(), new.clone(), std::mem::take(&mut ops), ahead);
            r.shown = Some((first, shape, new.clone()));
            r.return_eligible_seq = return_seq;
            r.bump_mutation_epoch();
        }
        if let Some(s) = name.and_then(|name| m.store.by_name.get_mut(&name))
            && Arc::ptr_eq(&s.hosted, &old_hosted)
        {
            s.hosted = new.clone();
        }
        let batch_id = if plan.aside {
            m.reclaim.note_drain(
                Arc::as_ptr(&old_hosted) as usize,
                Arc::as_ptr(&new) as usize,
                old_hosted.heap(),
                size,
            )
        } else {
            m.reclaim.note_promotion(Arc::as_ptr(&new) as usize, size)
        };
        publish_pending_fence_watermark(batch_id);
        moved += 1;
        bytes += size;
    }
    moved
}

// ---------------------------------------------------------------------------
// Compaction. (LarpCity PR #5691.)
//
// A heap of the host textures' pools goes back to the system only when it is
// empty (`crate::texheap`), and the title's streamed textures come and go a
// few megabytes at a time: after a while of streaming most heaps hold a few
// textures each, and the free space between them is the card's memory held
// for nothing. So while the pools' free space is past their slack
// (`crate::texheap::compaction_wanted`), the textures of the heaps that hold
// least (at most half their size, `crate::texheap::sparse`) are moved into
// the free space of fuller heaps of the same pool, a few each frame: kept ones
// (`Store::kept`) are dropped, shown ones copied on the card into a texture
// placed there (`crate::texheap::relocate`, never a new heap) which the
// handles showing them show from then on, as a change's texture is (the
// copy and the exchange are one with a change's: [`exchange`],
// `Host::mips_send`). The texture left is retired as any texture a handle
// stops showing: the slots showing it keep it until their lists have
// finished. A heap whose textures are all gone is the allocator's to give
// back.
//
// What is moved: a handle's shown texture once its first drain's copy is
// behind every list (`Hosted::settled`), with no change of the handle open (a
// change copies from the texture shown at its completion), and every user of
// it a handle that shows it (the store's count): an open change of another
// handle that took it from the store would show it later. A loaded handle's
// texture is moved only while no resource object of the layer's holds it
// (`object_asked`: the object has the texture itself) and its upload has
// gone. Textures of several planes or MSAA are left where they are.

/// Normal limits per look, quadrupled only past the card's target.
const COMPACT_MOST_BYTES: u64 = 32 << 20;
const COMPACT_MOST_TEXTURES: usize = 48;
/// The most sparse heaps looked at, and what a heap holds at most to be one
/// (thousandths of its size).
const COMPACT_HEAPS: usize = 64;
const SPARSE_MILLI: u64 = 500;
/// Relocations refused in a look before it ends (no room in fuller heaps).
const COMPACT_MOST_REFUSED: u32 = 4;

fn compact_limits(card_over: bool) -> (u64, usize, u32) {
    if card_over {
        (128 << 20, 192, 16)
    } else {
        (COMPACT_MOST_BYTES, COMPACT_MOST_TEXTURES, COMPACT_MOST_REFUSED)
    }
}

// Workers already hold MIPS. Coalesce their notifications without taking
// the gate lock, including drops made by the scan itself.
static POOLED_FREED: AtomicBool = AtomicBool::new(false);

fn notify_pooled_release(hosted: &Hosted) {
    if hosted.heap() != 0 {
        POOLED_FREED.store(true, Relaxed);
    }
}

#[derive(Default)]
struct CompactionGate {
    last_compact_flight: u64,
    was_over: bool,
    skip_frames: u64,
    retry_at: u64,
}

impl CompactionGate {
    fn notify_freed(&mut self) {
        self.skip_frames = 0;
        self.retry_at = 0;
    }

    fn ready(&mut self, frame: u64, finished: u64, card_over: bool) -> bool {
        if card_over && !self.was_over {
            self.notify_freed();
        }
        self.was_over = card_over;
        finished >= self.last_compact_flight && frame >= self.retry_at
    }

    fn scanned(&mut self, frame: u64, flight: u64, moved: usize) {
        if moved > 0 {
            self.last_compact_flight = flight;
            self.notify_freed();
        } else {
            self.skip_frames = (self.skip_frames * 2).clamp(1, 64);
            self.retry_at = frame.saturating_add(1 + self.skip_frames);
        }
    }
}

/// Since the start: textures moved and their bytes, kept ones dropped from
/// sparse heaps, moves refused.
static COMPACTED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The subresources of a texture of `desc` with one plane; none for a format
/// of several planes (depth with stencil, video), MSAA, non-texture, or zero
/// subresources.
fn single_plane_subresources(desc: &D3D12_RESOURCE_DESC) -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::Common::*;
    const PLANES: [DXGI_FORMAT; 13] = [
        DXGI_FORMAT_R32G8X24_TYPELESS,
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
        DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_X32_TYPELESS_G8X24_UINT,
        DXGI_FORMAT_R24G8_TYPELESS,
        DXGI_FORMAT_D24_UNORM_S8_UINT,
        DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_X24_TYPELESS_G8_UINT,
        DXGI_FORMAT_NV12,
        DXGI_FORMAT_P010,
        DXGI_FORMAT_P016,
        DXGI_FORMAT_420_OPAQUE,
        DXGI_FORMAT_NV11,
    ];
    if !matches!(
        desc.Dimension,
        D3D12_RESOURCE_DIMENSION_TEXTURE1D | D3D12_RESOURCE_DIMENSION_TEXTURE2D | D3D12_RESOURCE_DIMENSION_TEXTURE3D
    ) || PLANES.contains(&desc.Format)
        || desc.SampleDesc.Count != 1
    {
        return None;
    }
    let slices = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize) };
    let count = u32::from(desc.MipLevels).checked_mul(slices)?;
    (count > 0).then_some(count)
}

/// Fragmentation alone can warrant a look whenever figures are available.
fn compaction_pressure(figures: Option<(u64, u64)>) -> Option<bool> {
    let (used, target) = figures?;
    Some(used > target)
}

/// The compaction since the start (the budget's line, `crate::cardmem`):
/// textures moved, their bytes, kept textures dropped from sparse heaps,
/// moves refused for room.
pub(crate) fn compacted() -> [u64; 4] {
    std::array::from_fn(|i| COMPACTED[i].load(Relaxed))
}

/// Diagnostics builds with `LARP_KEPT_CHECK=1` (read once): a change
/// answered from the store is still read and detiled as before, and the
/// hash of each piece it detiles is compared with the hash of what filled
/// the found texture there ([`Stored::hashes`], made at its fill and
/// carried through the card copies of the levels a change keeps). The
/// found texture is the one shown all the same.
fn kept_check() -> bool {
    #[cfg(feature = "diagnostics")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("LARP_KEPT_CHECK").is_some_and(|v| v == "1"))
    }
    #[cfg(not(feature = "diagnostics"))]
    false
}

/// How many differences [`compare`] says, each with its piece.
const DIFFERENCES_SAID: u64 = 8;
static DIFFERENCES: AtomicU64 = AtomicU64::new(0);

/// The pieces a read for the check detiled (`hashes`) against what filled
/// the found texture: counted compared and different, the first few said.
fn compare(check: &Check, handle: u64, hashes: &[((u32, u32), u64)]) {
    for &((level, slice), hash) in hashes {
        let Some(&(expected, kind, shifted)) = check.expected.as_ref().and_then(|e| e.get(&(level, slice))) else {
            add(CHECK_UNCOMPARED, 1);
            continue;
        };
        add(CHECK_COMPARED, 1);
        if expected == hash {
            continue;
        }
        add(CHECK_DIFFERENT, 1);
        let what = || {
            format!(
                "{:?}: level {level} slice {slice} read by handle {handle:#x} ({:?}, shifted {}) differs from what filled \
                 the found texture there (read by a handle {kind:?}, shifted {shifted})",
                check.name, check.kind, check.shifted
            )
        };
        if DIFFERENCES.fetch_add(1, Relaxed) < DIFFERENCES_SAID {
            tracing::debug!("kept mip textures: the check: {}", what());
        }
        premise(KEPT_DIFFERENT, what);
    }
}

// ---------------------------------------------------------------------------
// Loaded handles.

/// A loaded texture at its place (`tex_init_loaded_q`, replaced whole in
/// the front end): what [`hand_out_loaded`] takes.
#[derive(Clone, Copy, Debug)]
pub struct Loaded {
    /// The title's texture object (its address: a name for the
    /// diagnostics).
    pub texture: usize,
    /// The console description as it stands when the title creates the
    /// texture's resource (the level count cut to what its bytes hold).
    pub desc: [u32; 14],
    /// The texture's bytes in title memory, whole there (a resource's
    /// chunks are read before its place), and their size.
    pub memory: usize,
    pub size: u64,
    /// Maximum prefix the title's CPU row reader can address for this width.
    pub row_prefix_len: usize,
}

/// A loaded handle's own part of its record.
struct Loading {
    /// The texture's memory field names the handle ([`field_names`]), and
    /// whether the front end has said so once (before that the handle lives
    /// whatever names it: the title is creating its resource).
    field: bool,
    told: bool,
    /// The layer's resource objects at the handle that live
    /// (`crate::resource` `at_handle`).
    objects: u32,
    /// Original bytes, including tile padding that no GPU readback can supply.
    /// Discarded when a resource object can start changing the texture.
    row_prefix: Option<Arc<[u8]>>,
    /// Its upload while the drain has not sent it ([`sent`]): where
    /// [`level_image`] reads its levels; and whether the drain has sent its
    /// upload and exchange (its texture is in its resting state from then).
    unsent: Option<Unsent>,
    sent: bool,
}

/// Live loaded handles whose upload has not yet been sent (`Loading::unsent.is_some()`).
/// Lets [`sent`] return without locking `MIPS` when no loaded upload is pending.
static LOADED_UNSENT: AtomicUsize = AtomicUsize::new(0);

/// A loaded handle's upload memory, kept until its upload is on the queue.
struct Unsent {
    /// Keeps the memory mapped (`None` only in unit tests without a D3D12 device).
    buffer: Option<ID3D12Resource>,
    /// The mapping's start: the footprints' offsets are from there.
    base: *const u8,
    copies: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
}
// SAFETY: detiling finishes before publication. The upload allocation is
// dedicated or cut from an append-only arena, and the card only reads it.
unsafe impl Send for Unsent {}

thread_local! {
    /// The loaded textures handed out on this thread since its last place
    /// ended ([`placed_pages`]): handle, memory, bytes.
    static NOTES: std::cell::RefCell<Vec<(u64, usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A handle for loaded texture `l`, its texture complete at once: the bytes
/// at `l.memory` are detiled here, on the calling thread, into upload
/// memory by the full layout of `l.desc` (the levels and places the texture
/// events take for the description, `crate::texevents::handle_shape`), and
/// their upload is queued for the next submission's drain; the handle shows
/// that texture from now on, and its level set never changes. The texture
/// rests in the shader-read and copy-source states
/// (`crate::texevents::Hosted::for_loaded`). Its range is noted for this
/// thread's place ([`placed_pages`]). Never 0.
pub fn hand_out_loaded(l: &Loaded) -> u64 {
    let _zone = larp_tracy::zone!("mips: a loaded texture handed out");
    add(LOADED_HANDED, 1);
    let key = crate::resource::placed_desc_key(&l.desc);
    let shape = crate::texevents::handle_shape(&key, 0);
    let hosted = shape.as_deref().and_then(Hosted::for_loaded);
    let texture = l.texture;
    let bytes: &[u8] = if l.memory == 0 || l.size == 0 {
        &[]
    } else {
        // SAFETY: the title's storage read filled this range before placement.
        unsafe { std::slice::from_raw_parts(l.memory as *const u8, l.size as usize) }
    };
    let prefix_len = l.row_prefix_len.min(bytes.len());
    let row_prefix = (prefix_len != 0).then(|| Arc::from(&bytes[..prefix_len]));
    let range = Range {
        kind: Kind::Whole,
        texinfo: l.texture,
        class: 0,
        desc: l.desc,
        first: 0,
        size: l.size,
        cpu_read: false,
        shifted: false,
        content: None,
    };
    let mut record = Record {
        range,
        key,
        shown: None,
        shown_name: None,
        shown_whole: false,
        shown_hashes: None,
        target: 0,
        changes: VecDeque::new(),
        next_change: 0,
        mutation_epoch: next_mutation_epoch(),
        short: 0,
        cpu_slices: BTreeMap::new(),
        cpu_image: None,
        loaded: Some(Box::new(Loading { field: false, told: false, objects: 0, row_prefix, unsent: None, sent: false })),
        demand_frame: crate::frame::current(),
        return_eligible_seq: 0,
    };
    let mut ops = Vec::new();
    match (&shape, &hosted) {
        (Some(shape), Some(hosted)) if !bytes.is_empty() => {
            let mips = shape.layout().desc.mips;
            let d = detile(shape, hosted, (0, mips), 0, bytes, false, None, LOADED_BYTES, false);
            let layout = shape.layout();
            let slices = if layout.desc.dimension == larp_formats::texture::Dimension::Tex3d { 1 } else { layout.slices };
            let missing = (mips * slices) as usize - d.done.len().min((mips * slices) as usize);
            if d.misplaced || missing > 0 {
                premise(PLACE, || {
                    format!(
                        "loaded texture {texture:#x}: {missing} of its (level, slice) pieces are not in its {:#x} bytes \
                         where the layout puts them (size {:#x}): not uploaded",
                        l.size, layout.size
                    )
                });
            }
            if let Some(Op::Upload { buffer, copies, .. }) = &d.upload
                && let Some(loading) = record.loaded.as_mut()
            {
                loading.unsent =
                    Some(Unsent { buffer: Some(buffer.clone()), base: d.base, copies: copies.clone() });
            }
            ops.extend(d.upload);
            ops.push(Op::Shows { handle: 0, hosted: hosted.clone() });
            record.shown = Some((0, shape.clone(), hosted.clone()));
        }
        _ => premise(PLACE, || {
            format!(
                "the layout library knows no console layout of loaded texture {texture:#x}'s description, or it has \
                 no bytes: it is not uploaded"
            )
        }),
    }
    let mut ahead = Vec::new();
    let mut evicted = Vec::new();
    let handle = with_mips(|m| {
        let handle = insert(m, record, &mut evicted);
        if handle == HANDLE {
            return handle;
        }
        // The entry and the ops under the queue's lock, as at a change's
        // completion: a drain takes both or neither.
        if let (Some(shape), Some(hosted)) = (&shape, &hosted)
            && let Some(Op::Shows { handle: h, .. }) = ops.last_mut()
        {
            *h = handle;
            collect_ahead_targets(&ops, &mut ahead);
            let mut queued = OPS.lock().unwrap_or_else(|e| e.into_inner());
            crate::texevents::handle_shows(handle, key, 0, shape.clone(), hosted.clone());
            queued.extend(ops);
        }
        handle
    });
    drop(evicted);
    push_ahead(ahead);
    if handle != HANDLE {
        NOTES.with(|n| n.borrow_mut().push((handle, l.memory, l.size as usize)));
    }
    handle
}

/// Whether `handle` is a loaded handle that lives.
pub fn is_loaded(handle: u64) -> bool {
    with_mips(|m| record(m, handle).is_ok_and(|r| r.loaded.is_some()))
}

/// Whether the texture's memory field names loaded handle `handle`: true
/// when `tex_create_d3d_resource` has returned and kept it there, false
/// when it has not (it kept 0, or took a committed way) and from the
/// replaced `tex_release`. The handle is released when neither the field
/// nor an object of the layer's names it any more; one that nothing names
/// when the front end first says is counted. Idempotent; a handle of the
/// other kind, or one not known, is left alone.
pub fn field_names(handle: u64, names: bool) {
    with_mips(|m| {
        let Ok(r) = record(m, handle) else { return };
        let (first, still_named) = {
            let Some(l) = r.loaded.as_mut() else { return };
            let first = !l.told;
            l.told = true;
            l.field = names;
            (first, l.field || l.objects > 0)
        };
        r.bump_mutation_epoch();
        if still_named {
            return;
        }
        if first {
            add(UNNAMED, 1);
        }
        add(LOADED_RELEASED, 1);
        free(m, handle);
    });
}

/// The answer to an object asked for at a handle (`crate::resource`
/// `create_at_address`, device method 0x428).
pub(crate) enum AtHandle {
    /// A mip handle, or one not known: success with no object, as before.
    Mip,
    /// A loaded handle: an object whose texture is this one, in this
    /// resting state (a host resource state).
    Loaded(ID3D12Resource, u32),
    /// A loaded handle whose texture the layer cannot show (said): an object
    /// with no host copy. A failure stops the title at a breakpoint (0x14193E00F).
    Bare,
}

/// An object of description `words` in initial layout `layout` (the title's
/// barrier layout) asked for at `handle`. At a loaded handle the object
/// names the handle from here until [`object_gone`], with a texture or
/// without ([`AtHandle::Bare`]).
pub(crate) fn object_asked(handle: u64, words: &[u32; 14], layout: u32) -> AtHandle {
    let hosted = with_mips(|m| {
        let r = match record(m, handle) {
            Ok(r) => r,
            Err(kind) => {
                add(OBJECTS_ASKED, 1);
                premise(kind, || format!("a resource object asked for at {handle:#x}"));
                return Err(AtHandle::Mip);
            }
        };
        if r.loaded.is_none() {
            add(OBJECTS_ASKED, 1);
            return Err(AtHandle::Mip);
        }
        let texinfo = r.range.texinfo;
        // The description's layout word (11) names how the memory at the
        // address is tiled. The title leaves it 0 where the place named
        // one, in the place's own tracked path (`tex_create_d3d_resource`,
        // its description made with no swizzle allowed, 0x14193E066) and in
        // the promotion of a placed texture
        // (`tex_ensure_d3d_resource_at_address` 0x1456F7FC0): the object is
        // of the same texels, which the handle's texture holds detiled, so
        // a 0 there is the handle's own.
        let mut asked = crate::resource::placed_desc_key(words);
        if asked[11] == 0 {
            asked[11] = r.key[11];
        }
        if asked != r.key {
            premise(OTHER_DESC, || {
                format!(
                    "a resource object asked for at loaded handle {handle:#x} (texture {texinfo:#x}) with description \
                     {words:x?}, not the handle's {:x?}: given one with no host copy",
                    r.key
                )
            });
            if let Some(l) = r.loaded.as_mut() {
                l.objects += 1;
                r.bump_mutation_epoch();
            }
            return Err(AtHandle::Bare);
        }
        // The layouts that write: render target, unordered access, depth
        // write, copy and resolve destination, and the queue-specific
        // unordered access and copy destination ones.
        const WRITES: [u32; 9] = [2, 3, 4, 8, 10, 20, 23, 26, 29];
        if WRITES.contains(&layout) {
            premise(LAYOUT, || {
                format!(
                    "a resource object asked for at loaded handle {handle:#x} (texture {texinfo:#x}) in layout {layout}, \
                     which writes"
                )
            });
        }
        if let Some(l) = r.loaded.as_mut() {
            l.objects += 1;
            r.bump_mutation_epoch();
        }
        let Some((_, _, hosted)) = r.shown.clone() else {
            premise(PLACE, || {
                format!(
                    "a resource object asked for at loaded handle {handle:#x}, which has no texture: given one with no host copy"
                )
            });
            return Err(AtHandle::Bare);
        };
        Ok(hosted)
    });
    let hosted = match hosted {
        Ok(hosted) => hosted,
        Err(answer) => return answer,
    };
    // Made outside the handles' lock (the object names the handle already,
    // so it lives meanwhile).
    match hosted.texture(crate::texevents::Maker::Slot) {
        Some(texture) => {
            // The reference acquired above pins the record. Invalidate before
            // publishing the object, even if it starts in a read-only layout.
            with_mips(|m| {
                if let Ok(r) = record(m, handle)
                    && let Some(l) = r.loaded.as_mut()
                {
                    l.row_prefix = None;
                    r.bump_mutation_epoch();
                }
            });
            add(OBJECTS_MADE, 1);
            AtHandle::Loaded(texture.clone(), hosted.rest().0 as u32)
        }
        None => {
            premise(PLACE, || {
                format!(
                    "a resource object asked for at loaded handle {handle:#x}, whose texture the host did not make: given one \
                     with no host copy"
                )
            });
            AtHandle::Bare
        }
    }
}

/// The layer's object at loaded handle `handle` is gone (the title's last
/// Release landed, or the object was refused): it names the handle no
/// more.
pub(crate) fn object_gone(handle: u64) {
    with_mips(|m| {
        let Ok(r) = record(m, handle) else { return };
        let keep = {
            let Some(l) = r.loaded.as_mut() else { return };
            l.objects = l.objects.saturating_sub(1);
            !l.told || l.field || l.objects > 0
        };
        r.bump_mutation_epoch();
        if keep {
            return;
        }
        add(LOADED_RELEASED, 1);
        free(m, handle);
    });
}

/// The title mapped the layer's object at loaded handle `handle`: it is
/// given the handle, which faults where it is used as an address.
pub(crate) fn object_mapped(handle: u64) {
    premise(MAPPED, || format!("the resource object at loaded handle {handle:#x} was mapped: given the handle"));
}

/// A texture view (`view`) or object of the title's, of description `desc`,
/// at `address` in the streaming arena. A resource's texture there is a
/// loaded texture, at its handle; the title's kind-3 external allocations
/// are in the arena too and hold textures of their own at their address
/// (the video planes, the composed sets, the render targets made in them),
/// which no place
/// covers. So the premise is broken by a texture in a resource's physical
/// chunk: one already placed (a streamed final range,
/// `crate::streamed::placed`), or one this thread's place is making, which
/// is known only at its end ([`placed_arena_textures`]): the texture is
/// noted for this thread until then.
pub(crate) fn arena_texture(address: u64, view: bool, desc: &[u32; 14]) {
    if crate::finals::in_class(crate::finals::Class::Streamed, address as usize) {
        in_chunk(address, view, desc);
        return;
    }
    ARENA_NOTES.with(|n| {
        let mut n = n.borrow_mut();
        if n.len() == ARENA_NOTED {
            n.pop_front();
        }
        n.push_back((address, view, *desc));
    });
}

/// At the end of a place on this thread (`crate::streamed::placed`, with
/// the place's physical chunks): the arena textures noted on this thread
/// since its last place that lie in one of them break the premise; the
/// notes go, whatever they were.
pub(crate) fn placed_arena_textures(chunks: &[(usize, usize)]) {
    let notes = ARENA_NOTES.with(|n| std::mem::take(&mut *n.borrow_mut()));
    for (address, view, desc) in notes {
        let at = address as usize;
        if chunks.iter().any(|&(c, n)| at >= c && at - c < n) {
            in_chunk(address, view, &desc);
        }
    }
}

/// A texture of the title's in a resource's chunk ([`arena_texture`]).
/// Beside the premise's count, each kind and description is said the first
/// time it is seen, so a run names what the title makes there (the first
/// [`ARENA_SAID`] of them).
fn in_chunk(address: u64, view: bool, desc: &[u32; 14]) {
    let kind = if view { "view" } else { "object" };
    premise(ARENA, || format!("a texture {kind} at {address:#x}, in a resource's chunk, of description {desc:x?}"));
    let mut seen = ARENA_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < ARENA_SAID && seen.insert((view, *desc)) {
        tracing::debug!(
            "mip handles: a texture {kind} in a resource's chunk of a description not seen there before \
             (number {} of at most {ARENA_SAID} said): at {address:#x}, description {desc:x?}",
            seen.len()
        );
    }
}

/// How many distinct textures in a resource's chunk [`in_chunk`] says.
const ARENA_SAID: usize = 64;
static ARENA_SEEN: Mutex<BTreeSet<(bool, [u32; 14])>> = Mutex::new(BTreeSet::new());

/// The arena textures a thread notes at most until its next place ends:
/// the oldest go first (a thread that never places, a view writer, holds
/// no more).
const ARENA_NOTED: usize = 256;

thread_local! {
    /// The arena textures not in a placed chunk made on this thread since
    /// its last place ended ([`arena_texture`]): address, view, description.
    static ARENA_NOTES: std::cell::RefCell<VecDeque<(u64, bool, [u32; 14])>> =
        const { std::cell::RefCell::new(VecDeque::new()) };
}

/// The drain sent the uploads queued ahead of `handle`'s exchange
/// (`Host::mips_send`, after its list is on the graphics queue): a loaded
/// handle's levels are read on the card from here on ([`level_image`]),
/// and its upload memory goes.
pub(crate) fn sent(handle: u64) {
    if LOADED_UNSENT.load(Ordering::Acquire) == 0 {
        return;
    }
    with_mips(|m| {
        if let Ok(r) = record(m, handle)
            && let Some(l) = r.loaded.as_mut()
        {
            if l.unsent.take().is_some() {
                LOADED_UNSENT.fetch_sub(1, Ordering::AcqRel);
            }
            l.sent = true;
            r.bump_mutation_epoch();
        }
    });
}

/// A reader's plain image of title level `level` of loaded handle
/// `handle`'s texture: tight rows (of blocks), slices in order. From its
/// upload memory while the drain has not sent its upload; else copied on
/// the card into a read-back buffer by a list of the layer's own on the
/// graphics queue, behind the upload, with a fence of its own, which this
/// thread waits for (`Host::read_now`). The texture is in its resting
/// state, which a copy reads, as no list moves a texture with no object.
/// None, with the premise said: not a live loaded handle, a texture with a
/// resource object (its state is the title's lists'), a level not held.
pub fn level_image(handle: u64, level: u32) -> Option<CpuImage> {
    let _zone = larp_tracy::zone!("mips: a loaded level's image");
    enum Got {
        Upload(ID3D12Resource, *const u8, Plan),
        Card(Arc<Hosted>, Plan),
    }
    let got = with_mips(|m| {
        let r = match record(m, handle) {
            Ok(r) => r,
            Err(kind) => {
                premise(kind, || format!("level_image({handle:#x}, {level})"));
                return None;
            }
        };
        let texinfo = r.range.texinfo;
        let Some(l) = r.loaded.as_ref() else {
            premise(OTHER_KIND, || format!("level_image({handle:#x}, {level}) of a mip handle"));
            return None;
        };
        if l.objects > 0 {
            premise(READ_OBJECT, || {
                format!("level {level} of loaded texture {texinfo:#x} (handle {handle:#x}) asked for: it has a resource object")
            });
            return None;
        }
        let Some((_, shape, hosted)) = r.shown.clone() else {
            premise(NOT_READ, || format!("level {level} of loaded handle {handle:#x} asked for: it has no texture"));
            return None;
        };
        let Some(mut plan) = plan(&shape, &hosted, level) else {
            premise(NOT_READ, || format!("level {level} of loaded handle {handle:#x} asked for: it does not hold it"));
            return None;
        };
        match &l.unsent {
            Some(u) => {
                if let Err(sub) = upload_footprints(&mut plan.parts, &u.copies) {
                    premise(NOT_READ, || {
                        format!("level {level} of loaded handle {handle:#x} asked for: subresource {sub} was not detiled")
                    });
                    return None;
                }
                Some(Got::Upload(u.buffer.clone()?, u.base, plan))
            }
            None if l.sent => Some(Got::Card(hosted, plan)),
            None => {
                premise(NOT_READ, || format!("level {level} of loaded handle {handle:#x} asked for: it had no upload memory"));
                None
            }
        }
    })?;
    let (hosted, plan) = match got {
        Got::Upload(buffer, base, plan) => {
            // SAFETY: the cloned resource keeps the mapping alive even if
            // the handle is sent or released. The footprints name an
            // immutable upload cut; the drain can read it concurrently.
            let bytes = unsafe { tight(base, &plan.parts, plan.rows, plan.row_bytes) };
            drop(buffer);
            add(IMAGES_UPLOAD, 1);
            return Some(plan.image(bytes));
        }
        Got::Card(hosted, plan) => (hosted, plan),
    };
    let began = std::time::Instant::now();
    let read = crate::host::host()
        .zip(hosted.made())
        .and_then(|(host, texture)| host.read_now(texture, &plan.parts, plan.total));
    add(WAIT_US, began.elapsed().as_micros() as u64);
    let Some(bytes) = read else {
        premise(NOT_READ, || format!("level {level} of loaded handle {handle:#x} could not be read back from the card"));
        return None;
    };
    add(IMAGES_CARD, 1);
    // SAFETY: the read-back buffer's bytes hold each footprint.
    let bytes = unsafe { tight(bytes.as_ptr(), &plan.parts, plan.rows, plan.row_bytes) };
    Some(plan.image(bytes))
}

/// Share the original row prefix if it covers the request (or the entire
/// placement, for a short texture). A resource object permanently invalidates
/// this snapshot even after its last Release. Readers keep their own reference.
pub fn placed_row_prefix(handle: u64, len: usize) -> Option<Arc<[u8]>> {
    with_mips(|m| {
        let r = record(m, handle).ok()?;
        let bytes = r.loaded.as_ref()?.row_prefix.as_ref()?;
        (bytes.len() >= len.min(r.range.size as usize)).then(|| bytes.clone())
    })
}

/// The first `len` bytes of loaded handle `handle`'s memory as the title
/// placed them (fewer where the texture is smaller), for title code that
/// reads a texture's memory itself, with no layout object (`apps/larp`
/// `mips.rs` `rows_from_memory`): the plain images ([`level_image`]) of the
/// levels that begin there, each put back by the layout the bytes came in
/// (`larp_formats::texture::Layout::tile`). What the layout leaves
/// between levels is zero. None, with the premise said: not a live loaded
/// handle, a level's image not to be had, a layout with no address for an
/// element.
pub fn memory_start(handle: u64, len: usize) -> Option<Vec<u8>> {
    let _zone = larp_tracy::zone!("mips: a loaded texture's memory rebuilt");
    let layout = with_mips(|m| match record(m, handle) {
        Ok(r) if r.loaded.is_some() => r.shown.as_ref().map(|(_, shape, _)| shape.layout().clone()),
        _ => None,
    });
    let Some(layout) = layout else {
        premise(NOT_READ, || format!("the memory of loaded handle {handle:#x} asked for: it has no texture"));
        return None;
    };
    let len = len.min(layout.size as usize);
    let three_d = layout.desc.dimension == larp_formats::texture::Dimension::Tex3d;
    let slices = if three_d { 1 } else { layout.slices };
    let mut tiled = vec![0u8; layout.size as usize];
    for level in 0..layout.desc.mips.min(layout.mips.len() as u32) {
        let mut image = None;
        for slice in 0..slices {
            if place(&layout, level, slice).0 >= len as u64 {
                continue;
            }
            if image.is_none() {
                image = Some(level_image(handle, level)?);
            }
            let i = image.as_ref()?;
            let slice_bytes = i.row_bytes as usize * i.rows as usize;
            let rows = if three_d { i.bytes.get(..) } else { i.bytes.get(slice as usize * slice_bytes..) };
            let put = rows.map(|rows| layout.tile(&mut tiled, level, slice, rows, i.row_bytes as usize, slice_bytes));
            if !matches!(put, Some(Ok(()))) {
                premise(NOT_READ, || {
                    format!("the memory of loaded handle {handle:#x} asked for: level {level} of slice {slice} is not put back by its layout ({put:?})")
                });
                return None;
            }
        }
    }
    tiled.truncate(len);
    Some(tiled)
}

/// A level's subresources, one per slice, and their footprints packed in a
/// read-back buffer of `total` bytes; the rows of each depth slice of a
/// subresource and the bytes of a row with no padding; the level's size.
struct Plan {
    parts: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
    total: u64,
    rows: u32,
    row_bytes: u32,
    width: u32,
    height: u32,
    depth: u32,
}

impl Plan {
    fn image(&self, bytes: Vec<u8>) -> CpuImage {
        CpuImage {
            bytes: bytes.into(),
            width: self.width,
            height: self.height,
            depth: self.depth,
            row_bytes: self.row_bytes,
            rows: self.rows,
        }
    }
}

/// The [`Plan`] of title level `level` of `hosted` (of `shape`).
fn plan(shape: &Shape, hosted: &Hosted, level: u32) -> Option<Plan> {
    let host = crate::host::host()?;
    let d = hosted.desc();
    let three_d = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let slices = if three_d { 1 } else { u32::from(d.DepthOrArraySize).max(1) };
    let (base, _) = shape.levels();
    let mut parts = Vec::with_capacity(slices as usize);
    let (mut total, mut rows, mut row_bytes) = (0u64, 0u32, 0u64);
    for slice in 0..slices {
        let sub = subresource(shape, hosted, level, slice)?;
        let mut f = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut bytes = 0u64;
        total = total.next_multiple_of(PLACEMENT);
        // SAFETY: outputs for one subresource.
        unsafe {
            host.device.GetCopyableFootprints(d, sub, 1, total, Some(&mut f), Some(&mut rows), Some(&mut row_bytes), Some(&mut bytes));
        }
        if bytes == u64::MAX || bytes == 0 {
            return None;
        }
        total += bytes;
        parts.push((sub, f));
    }
    let host_level = level.checked_sub(base)?;
    let depth = if three_d { (u32::from(d.DepthOrArraySize) >> host_level).max(1) } else { slices };
    Some(Plan {
        parts,
        total,
        rows,
        row_bytes: u32::try_from(row_bytes).ok()?,
        width: u32::try_from((d.Width >> host_level).max(1)).ok()?,
        height: (d.Height >> host_level).max(1),
        depth,
    })
}

/// Substitute the detiler's offsets and pitches without changing slice order.
fn upload_footprints(
    parts: &mut [(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)],
    copies: &[(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)],
) -> Result<(), u32> {
    for (sub, footprint) in parts {
        *footprint = copies.iter().find(|c| c.0 == *sub).ok_or(*sub)?.1;
    }
    Ok(())
}

/// The pieces `parts` (footprints from `base`) as one plain image: per
/// piece, per depth slice, `rows` rows of `row_bytes`.
///
/// # Safety
/// `base` holds every footprint.
unsafe fn tight(base: *const u8, parts: &[(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)], rows: u32, row_bytes: u32) -> Vec<u8> {
    let (rows, row_bytes) = (rows as usize, row_bytes as usize);
    let mut out = Vec::with_capacity(parts.iter().map(|(_, f)| f.Footprint.Depth as usize * rows * row_bytes).sum());
    for (_, f) in parts {
        let pitch = f.Footprint.RowPitch as usize;
        for row in 0..f.Footprint.Depth as usize * rows {
            // SAFETY: the caller's.
            let from = unsafe { std::slice::from_raw_parts(base.add(f.Offset as usize + row * pitch), row_bytes) };
            out.extend_from_slice(from);
        }
    }
    out
}

#[cfg(test)]
mod upload_image_tests {
    use super::*;

    #[test]
    fn unsent_image_uses_upload_footprints_in_level_order() {
        let footprint = |offset, pitch| D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: offset,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { RowPitch: pitch, Depth: 1, ..Default::default() },
        };
        let mut level = [(2, footprint(0, 2)), (6, footprint(4, 2))];
        let copies = [(6, footprint(0, 3)), (2, footprint(8, 4))];
        upload_footprints(&mut level, &copies).unwrap();

        let mapped = [21, 22, 0, 23, 24, 0, 0, 0, 11, 12, 0, 0, 13, 14];
        // SAFETY: both remapped footprints are within `mapped`.
        let image = unsafe { tight(mapped.as_ptr(), &level, 2, 2) };
        assert_eq!(image, [11, 12, 13, 14, 21, 22, 23, 24]);
        assert_eq!(upload_footprints(&mut level, &copies[..1]), Err(2));
    }
}

/// At the end of a place on this thread (`crate::streamed::placed`, with
/// the place's chunks, title addresses and bytes): the 4 KiB pages of the
/// streaming arena that lie wholly inside the ranges of the loaded
/// textures handed out on this thread since its last place, ranges that
/// touch taken as one, sorted and apart. A range is taken only while its
/// handle lives and when it lies inside one of the chunks and the arena;
/// the thread's notes go here whatever they were.
pub(crate) fn placed_pages(chunks: &[(usize, usize)]) -> Vec<(usize, usize)> {
    const SMALL: usize = 4096;
    let notes = NOTES.with(|n| std::mem::take(&mut *n.borrow_mut()));
    if notes.is_empty() {
        return Vec::new();
    }
    let live: Vec<bool> = with_mips(|m| notes.iter().map(|&(h, ..)| record(m, h).is_ok_and(|r| r.loaded.is_some())).collect());
    let mut ranges = Vec::with_capacity(notes.len());
    for (&(_, at, len), live) in notes.iter().zip(live) {
        if !crate::pager::in_arena(at, len.max(1)) {
            add(OUTSIDE_ARENA, 1);
            add(OUTSIDE_BYTES, len as u64);
            continue;
        }
        if !live || !chunks.iter().any(|&(c, n)| at >= c && at + len <= c + n) {
            add(NOTES_UNUSED, 1);
            continue;
        }
        ranges.push((at, at + len));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    let noted: usize = merged.iter().map(|&(a, b)| b - a).sum();
    let pages: Vec<(usize, usize)> = merged
        .into_iter()
        .filter_map(|(a, b)| {
            let (a, b) = (a.next_multiple_of(SMALL), b / SMALL * SMALL);
            (a < b).then_some((a, b))
        })
        .collect();
    let given: usize = pages.iter().map(|&(a, b)| b - a).sum();
    add(SHARED_BYTES, (noted - given) as u64);
    pages
}

/// Bytes of loaded textures' pages given up since the start ([`given_up`]),
/// in every build.
static GIVEN_UP: AtomicU64 = AtomicU64::new(0);

/// The pages [`placed_pages`] gave were given up to the system: `discarded`
/// bytes by `DiscardVirtualMemory`, `reset` by `MEM_RESET`, `refused` by
/// neither (said once).
pub(crate) fn given_up(discarded: u64, reset: u64, refused: u64) {
    GIVEN_UP.fetch_add(discarded + reset, Relaxed);
    add(DISCARDED_BYTES, discarded);
    add(RESET_BYTES, reset);
    if refused > 0 {
        premise(NOT_GIVEN, || format!("{refused:#x} bytes of loaded textures' pages the system would not take back"));
    }
}

/// [`GIVEN_UP`].
pub(crate) fn given_up_bytes() -> u64 {
    GIVEN_UP.load(Relaxed)
}

/// The premises ([`premise`]): a handle not known (not of a handle's
/// shape, or never handed out); used after its release; a view or object
/// of another description than the handle's; bytes landing past a
/// buffer, at a handle, or twice in a buffer (requests that overlap); a
/// buffer never completed; a level's place in the layout disagreeing with a read
/// or a loaded texture's bytes; a read or issue with no change open; a
/// handle of one kind used as the other; an object at a loaded handle in a
/// layout that writes; a loaded handle's object mapped; a texture view or
/// object in the streaming arena; a CPU reader's texture with an object; a
/// level not read back; pages the system would not take back; of the kept
/// textures (module comment): a mip texture with no name; a name found
/// with another description; a read of a change answered from the store; a
/// piece detiled again that differs from what filled the found texture; no
/// budget reported for the card.
const UNKNOWN: usize = 0;
const STALE: usize = 1;
const OTHER_DESC: usize = 2;
const OUTSIDE: usize = 3;
const UNLANDED: usize = 4;
const PLACE: usize = 5;
const NO_CHANGE: usize = 6;
const OTHER_KIND: usize = 7;
const LAYOUT: usize = 8;
const MAPPED: usize = 9;
const ARENA: usize = 10;
const READ_OBJECT: usize = 11;
const NOT_READ: usize = 12;
const NOT_GIVEN: usize = 13;
const KEPT_UNNAMED: usize = 14;
const KEPT_OTHER_DESC: usize = 15;
const KEPT_READ: usize = 16;
const KEPT_DIFFERENT: usize = 17;
const KEPT_NO_BUDGET: usize = 18;
const PREMISES: usize = 19;
const PREMISE_NAMES: [&str; PREMISES] = [
    "a handle not known",
    "a handle used after its release",
    "a view or an object of another description than the handle's",
    "bytes landing past a transient buffer, at a handle, or twice in a buffer",
    "a buffer never completed (a view of levels whose reads have not landed, a release with reads to land, a failed read)",
    "a level's place in the layout disagreeing with a read's or a loaded texture's bytes or size",
    "a read or an issue with no change open",
    "a handle of one kind used as the other (a mip handle's call with a loaded handle, or the reverse)",
    "a resource object at a loaded handle asked for in a layout that writes",
    "a loaded handle's resource object mapped",
    "a texture view or object in a resource's chunk of the streaming arena (must be none: loaded textures are at their handles)",
    "a CPU reader's loaded texture with a resource object (its state is the title's lists')",
    "a loaded texture's level not read back",
    "loaded textures' pages the system would not take back",
    "a mip texture with no name (no file record for its texinfo, or the texinfo before its file's table): never kept",
    "a name found in the store with another description than the change's (the name does not name one texture)",
    "a read made for a change answered from the store",
    "a piece of a found texture detiled again differs from what filled it (LARP_KEPT_CHECK; expected 0)",
    "no budget reported for the card's memory (nothing is kept)",
];
/// Since the start, in every build.
static WRONG: [AtomicU64; PREMISES] = [const { AtomicU64::new(0) }; PREMISES];

/// A premise of the design found wrong: counted, said once per kind (with
/// `what`), in every build.
fn premise(kind: usize, what: impl FnOnce() -> String) {
    if WRONG[kind].fetch_add(1, Relaxed) == 0 {
        tracing::warn!(
            "mip handles: a premise is wrong: {}: {} (said once; counted in the line \"mip handles: premises\")",
            PREMISE_NAMES[kind],
            what()
        );
    }
}

// Per-frame counts (diagnostics builds).
const HANDED_WHOLE: usize = 0;
const HANDED_IN_PLACE: usize = 1;
const GROWN: usize = 2;
const SHRUNK: usize = 3;
const RELEASED: usize = 4;
const READS: usize = 5;
const READ_BYTES: usize = 6;
const DETILED_BYTES: usize = 7;
const CARD_COPIES: usize = 8;
const CARD_BYTES: usize = 9;
const VIEWS: usize = 10;
const VIEWS_DEVICE: usize = 11;
const EXCHANGED: usize = 12;
const SLOTS_REMADE: usize = 13;
const OBJECTS_ASKED: usize = 14;
const NO_UPLOAD: usize = 15;
const NOT_DETILED: usize = 16;
const LOADED_HANDED: usize = 17;
const LOADED_RELEASED: usize = 18;
const LOADED_BYTES: usize = 19;
const UNNAMED: usize = 20;
const OBJECTS_MADE: usize = 21;
const IMAGES_UPLOAD: usize = 22;
const IMAGES_CARD: usize = 23;
const WAIT_US: usize = 24;
const DISCARDED_BYTES: usize = 25;
const RESET_BYTES: usize = 26;
const SHARED_BYTES: usize = 27;
const OUTSIDE_ARENA: usize = 28;
const OUTSIDE_BYTES: usize = 29;
const NOTES_UNUSED: usize = 30;
const FROM_SHOWN: usize = 31;
const FROM_KEPT: usize = 32;
const NOT_FOUND: usize = 33;
const READS_SAVED: usize = 34;
const READ_BYTES_SAVED: usize = 35;
const KEPT_ENTERED: usize = 36;
const DROPPED: usize = 37;
const DROPPED_BYTES: usize = 38;
const SUPERSEDED: usize = 39;
const NOT_INDEXED: usize = 40;
const CHECK_COMPARED: usize = 41;
const CHECK_DIFFERENT: usize = 42;
const CHECK_UNCOMPARED: usize = 43;
const COUNTS: usize = 44;

static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

#[inline]
fn add(i: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    FRAME[i].fetch_add(n, Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (i, n, &FRAME);
}

/// The drain made `n` slots showing a handle again (`Host::texture_send`).
pub(crate) fn remade(n: u64) {
    add(SLOTS_REMADE, n);
}

/// The periodic line, beside the allocator's (`crate::host`): in a
/// diagnostics build the handles' counts per frame; in every build the
/// premises found wrong since the start, when one of the counts moved since
/// the line last said them.
pub(crate) fn line(frames: f64) {
    #[cfg(feature = "diagnostics")]
    {
        let c: [f64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed) as f64 / frames);
        let mb = |i: usize| c[i] / 1e6;
        if c.iter().any(|&n| n > 0.0) {
            let (live, buffers) = with_mips(|m| (m.slots.iter().filter(|s| s.record.is_some()).count(), m.buffers.len()));
            tracing::debug!(
                "mip handles per frame: handed out {:.2} whole, {:.2} in place; level sets grown {:.2}, shrunk {:.2}; \
                 released {:.2}; reads into transient buffers {:.2}, {:.2} MB; detiled {:.2} MB (reads with no upload \
                 memory {:.2}, slices not detiled {:.2}); card copies {:.1} subresources, {:.2} MB; views of handles \
                 {:.1}, through device 0x230 {:.2}; textures exchanged {:.2}, slots made again {:.1}; resource \
                 objects asked for at a handle {:.2}; now {live} handles, {buffers} buffers waiting for bytes",
                c[HANDED_WHOLE],
                c[HANDED_IN_PLACE],
                c[GROWN],
                c[SHRUNK],
                c[RELEASED],
                c[READS],
                mb(READ_BYTES),
                mb(DETILED_BYTES),
                c[NO_UPLOAD],
                c[NOT_DETILED],
                c[CARD_COPIES],
                mb(CARD_BYTES),
                c[VIEWS],
                c[VIEWS_DEVICE],
                c[EXCHANGED],
                c[SLOTS_REMADE],
                c[OBJECTS_ASKED],
            );
            let images = c[IMAGES_CARD].max(f64::MIN_POSITIVE);
            tracing::debug!(
                "loaded handles per frame: handed out {:.2}, released {:.2} ({:.2} named by nothing when made); detiled at the place {:.2} MB; resource objects made at a handle {:.2}; level images from upload memory {:.2}, read back from the card {:.2} (waited {:.3} ms each); pages given up {:.3} MB (discarded {:.3}, reset {:.3}); texture bytes on shared pages {:.3} MB; textures outside the arena {:.2} ({:.3} MB); noted textures not taken (released, or outside the place's chunks) {:.2}",
                c[LOADED_HANDED],
                c[LOADED_RELEASED],
                c[UNNAMED],
                mb(LOADED_BYTES),
                c[OBJECTS_MADE],
                c[IMAGES_UPLOAD],
                c[IMAGES_CARD],
                c[WAIT_US] / 1e3 / images,
                mb(DISCARDED_BYTES) + mb(RESET_BYTES),
                mb(DISCARDED_BYTES),
                mb(RESET_BYTES),
                mb(SHARED_BYTES),
                c[OUTSIDE_ARENA],
                mb(OUTSIDE_BYTES),
                c[NOTES_UNUSED],
            );
        }
        let (kept, kept_bytes, stored) = with_mips(|m| (m.store.kept.len(), m.store.kept_bytes, m.store.by_name.len()));
        let found = [FROM_SHOWN, FROM_KEPT, NOT_FOUND, KEPT_ENTERED, DROPPED, CHECK_COMPARED, CHECK_UNCOMPARED];
        if kept > 0 || found.iter().any(|&i| c[i] > 0.0) {
            let card = crate::cardmem::figures().map_or("not reported".to_owned(), |f| {
                let heaps = crate::texheap::bytes().map_or(String::new(), |[heaps, taken]| {
                    format!(
                        "; the host textures' heaps: {} MB, {} MB of them free ({} MB asked free by the budget now)",
                        heaps >> 20,
                        heaps.saturating_sub(taken) >> 20,
                        (f.used + f.reserve()).saturating_sub(f.target()) >> 20
                    )
                });
                format!(
                    "{} MB in use against a target of {} MB (a budget of {} MB, the reserve {} MB){heaps}",
                    f.used >> 20,
                    f.target() >> 20,
                    f.budget >> 20,
                    f.reserve() >> 20
                )
            });
            tracing::debug!(
                "kept mip textures per frame: changes answered from a shown texture {:.2}, from a kept one {:.2}, not \
                 found {:.2}; reads not made {:.2}, {:.2} MB; textures kept {:.2}, dropped for the limit {:.2} ({:.2} \
                 MB), kept ones replaced by a new texture of their name {:.2}, new textures of a name shown elsewhere \
                 (not indexed) {:.2}; the check: pieces compared {:.1}, different {:.2} (expected 0), with nothing to \
                 compare {:.1}; now {kept} kept textures, {:.1} MB, {} shown; the card: {card}",
                c[FROM_SHOWN],
                c[FROM_KEPT],
                c[NOT_FOUND],
                c[READS_SAVED],
                mb(READ_BYTES_SAVED),
                c[KEPT_ENTERED],
                c[DROPPED],
                mb(DROPPED_BYTES),
                c[SUPERSEDED],
                c[NOT_INDEXED],
                c[CHECK_COMPARED],
                c[CHECK_DIFFERENT],
                c[CHECK_UNCOMPARED],
                kept_bytes as f64 / 1e6,
                stored - kept,
            );
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = frames;
    // Said when a count moved since the line last said them: the counts
    // only rise, so their sum tells.
    static SAID: AtomicU64 = AtomicU64::new(0);
    let wrong: [u64; PREMISES] = std::array::from_fn(|i| WRONG[i].load(Relaxed));
    let sum: u64 = wrong.iter().sum();
    if sum != SAID.swap(sum, Relaxed) {
        let all: Vec<String> =
            wrong.iter().zip(PREMISE_NAMES).filter(|(n, _)| **n > 0).map(|(n, name)| format!("{name} {n}")).collect();
        tracing::warn!("mip handles: premises found wrong since the start (each said once): {}", all.join("; "));
    }
}

#[cfg(test)]
mod compaction_tests {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE1D,
        D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_DIMENSION_TEXTURE3D, D3D12_RESOURCE_FLAG_NONE,
        D3D12_TEXTURE_LAYOUT_UNKNOWN,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_420_OPAQUE, DXGI_FORMAT_BC7_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
        DXGI_FORMAT_NV11, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_P016, DXGI_FORMAT_R24G8_TYPELESS,
        DXGI_FORMAT_R32G8X24_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
    };

    use super::{CompactionGate, compact_limits, compaction_pressure, single_plane_subresources};

    fn desc_2d(format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT, mips: u16, array: u16, samples: u32) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 512,
            Height: 512,
            DepthOrArraySize: array,
            MipLevels: mips,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: samples, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        }
    }

    #[test]
    fn single_plane_subresources_accepts_2d_3d_array_bc_and_rgba() {
        assert_eq!(single_plane_subresources(&desc_2d(DXGI_FORMAT_BC7_UNORM, 10, 1, 1)), Some(10));
        assert_eq!(single_plane_subresources(&desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 6, 6, 1)), Some(36));

        let tex1d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE1D,
            Height: 1,
            DepthOrArraySize: 4,
            MipLevels: 5,
            ..desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 5, 4, 1)
        };
        assert_eq!(single_plane_subresources(&tex1d), Some(20));

        // 3D textures have 1 slice regardless of DepthOrArraySize (which is depth).
        let tex3d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            DepthOrArraySize: 64,
            MipLevels: 7,
            ..desc_2d(DXGI_FORMAT_BC7_UNORM, 7, 64, 1)
        };
        assert_eq!(single_plane_subresources(&tex3d), Some(7));
    }

    #[test]
    fn single_plane_subresources_rejects_depth_stencil_video_msaa_and_non_textures() {
        for fmt in [
            DXGI_FORMAT_D24_UNORM_S8_UINT,
            DXGI_FORMAT_R24G8_TYPELESS,
            DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
            DXGI_FORMAT_R32G8X24_TYPELESS,
            DXGI_FORMAT_NV12,
            DXGI_FORMAT_P010,
            DXGI_FORMAT_P016,
            DXGI_FORMAT_420_OPAQUE,
            DXGI_FORMAT_NV11,
        ] {
            assert_eq!(single_plane_subresources(&desc_2d(fmt, 1, 1, 1)), None, "expected {fmt:?} rejected");
        }
        // MSAA rejected.
        assert_eq!(single_plane_subresources(&desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1, 4)), None);
        assert_eq!(single_plane_subresources(&desc_2d(DXGI_FORMAT_BC7_UNORM, 1, 1, 2)), None);
        // Zero mips / zero array / buffer rejected.
        assert_eq!(single_plane_subresources(&desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 0, 1, 1)), None);
        assert_eq!(single_plane_subresources(&desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 1, 0, 1)), None);
        let buf = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, ..desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1, 1) };
        assert_eq!(single_plane_subresources(&buf), None);
    }

    #[test]
    fn compaction_pressure_reports_over_target_whenever_figures_exist() {
        let target = 7000 << 20;
        assert_eq!(compaction_pressure(None), None);
        assert_eq!(compaction_pressure(Some((0, target))), Some(false));
        assert_eq!(compaction_pressure(Some((target - (256 << 20), target))), Some(false));
        assert_eq!(compaction_pressure(Some((target - (256 << 20) + 1, target))), Some(false));
        assert_eq!(compaction_pressure(Some((target, target))), Some(false));
        assert_eq!(compaction_pressure(Some((target + 1, target))), Some(true));
        assert_eq!(compaction_pressure(Some((0, 0))), Some(false));
        assert_eq!(compaction_pressure(Some((1, 0))), Some(true));
    }

    #[test]
    fn proactive_compaction_engages_on_sparse_fragmentation_and_scales_budget_only_when_over_target() {
        use crate::texheap::{BLOCK_LARGE as B, compaction_wanted};
        let target = 7000 << 20;
        let budget = |used, heaps: u64, taken: u64| {
            let over = compaction_pressure(Some((used, target)))?;
            compaction_wanted(heaps * B, taken * B, B, over).then(|| compact_limits(over))
        };
        assert_eq!(budget(target - (512 << 20), 37, 16), Some((32 << 20, 48, 4)));
        assert_eq!(budget(target, 12, 9), Some((32 << 20, 48, 4)));
        assert_eq!(budget(target, 40, 37), None);
        assert_eq!(budget(target + 1, 40, 37), Some((128 << 20, 192, 16)));
        assert_eq!(budget(target + 1, 40, 38), None);
    }

    #[test]
    fn compaction_waits_for_copy_flight_even_after_free_and_pressure_change() {
        let mut gate = CompactionGate::default();
        assert!(gate.ready(10, 40, false));
        gate.scanned(10, 44, 1);
        gate.notify_freed();
        assert!(!gate.ready(11, 43, true));
        assert!(!gate.ready(100, 43, true));
        assert!(gate.ready(101, 44, true));
    }

    #[test]
    fn compaction_skips_whole_frames_after_empty_scans_and_wakes_on_free_or_rising_pressure() {
        let mut gate = CompactionGate::default();
        let mut frame = 1;
        for skip in [1, 2, 4, 8, 16, 32, 64, 64] {
            assert!(gate.ready(frame, 0, false));
            gate.scanned(frame, 7, 0);
            for offset in 1..=skip {
                assert!(!gate.ready(frame + offset, 0, false));
            }
            frame += skip + 1;
        }
        assert!(gate.ready(frame, 0, false));
        gate.scanned(frame, 8, 0);
        gate.notify_freed();
        frame += 1;
        assert!(gate.ready(frame, 0, false));
        gate.scanned(frame, 8, 0);
        assert!(!gate.ready(frame + 1, 0, false));
        assert!(gate.ready(frame + 2, 0, false));
        gate.scanned(frame + 2, 9, 0);
        assert!(gate.ready(frame + 3, 0, true));
        gate.scanned(frame + 3, 10, 0);
        assert!(!gate.ready(frame + 4, 0, true));
        assert!(gate.ready(frame + 5, 0, true));
    }
}

/// Cards with at least this much dedicated memory (16 GB parts, which report
/// slightly under 16 GiB) credit internal texheap holes as free when over
/// budget; smaller cards (8-12 GiB) do not so eviction keeps up with budget.
const HOLES_CREDIT_VRAM: u64 = 15 << 30;

/// Whether internal texheap holes count as free space when over budget.
/// Adapted from `recompdev/tequila` `f4227ff1` (from `larp-more-better` v0.7.0).
fn credits_holes(dedicated: u64) -> bool {
    dedicated == 0 || dedicated >= HOLES_CREDIT_VRAM
}

fn free_block_bytes(holes: bool, bytes: impl FnOnce() -> Option<[u64; 2]>) -> Option<u64> {
    if holes { bytes().map(|[heaps, taken]| heaps.saturating_sub(taken)) } else { Some(0) }
}

fn kept_deficit(asked: u64, going: u64, free: u64) -> u64 {
    asked.saturating_sub(going.saturating_add(free))
}

#[cfg(test)]
mod kept_deficit_tests {
    use super::*;

    #[test]
    fn mips_kept_deficit_saturates() {
        let asked = 64 << 20;
        assert_eq!(kept_deficit(asked, 0, 0), asked);
        assert_eq!(kept_deficit(asked, 16 << 20, 0), 48 << 20);
        assert_eq!(kept_deficit(asked, 16 << 20, 48 << 20), 0);
        assert_eq!(kept_deficit(asked, u64::MAX, 1), 0);
    }

    #[test]
    fn mips_holes_credited_only_on_large_or_unknown_cards() {
        let gib = 1u64 << 30;
        assert!(credits_holes(0));
        assert!(credits_holes(16 * gib - (8 << 20)));
        assert!(!credits_holes(12 * gib - (8 << 20)));
        assert!(!credits_holes(8 * gib));
        let heaps = || Some([512 << 20, 448 << 20]);
        assert_eq!(free_block_bytes(true, heaps), Some(64 << 20));
        assert_eq!(free_block_bytes(false, heaps), Some(0));
        assert_eq!(free_block_bytes(true, || None), None);
    }
}

#[cfg(test)]
mod piece_mask_tests {
    use super::*;

    #[test]
    fn completion_masks_count_each_requested_piece_once() {
        let mut done = PieceMasks::new();
        let mut reference = BTreeSet::new();
        // Cross the inline-4 limit with a gap, then fill holes out of order.
        for batch in [
            &[(15, 3), (15, 3), (0, 0), (1, 2)][..],
            &[(15, 4), (16, 0), (0, 2047), (15, 2047)],
            &[(1, 0), (1, 1), (1, 3)],
        ] {
            mark_pieces(&mut done, batch.iter().copied());
            for &(level, slice) in batch {
                if level < 16 {
                    reference.insert((level, slice));
                }
            }
            for levels in [(0, 1), (0, 2), (1, 2), (15, 16), (0, 16), (2, 16), (5, 5)] {
                let slices = 2048;
                let expected = (levels.0..levels.1)
                    .flat_map(|level| (0..slices).map(move |slice| (level, slice)))
                    .filter(|p| !reference.contains(p))
                    .count();
                assert_eq!(missing_in_range(done.as_slice(), levels, slices), expected);
            }
        }
        assert_eq!(level_mask((15, 16)), 1u16 << 15);
        assert_eq!(level_mask((0, 16)), u16::MAX);
        assert_eq!(level_mask((16, 20)), 0);
        assert_eq!(missing_in_range(done.as_slice(), (0, 16), 2048), 2048 * 16 - 9);
    }
}

#[cfg(test)]
mod cpu_mip_tests {
    use super::*;
    use larp_formats::texture::{Desc, Dimension, Layout, Swizzle};
    use std::mem::MaybeUninit;

    fn layout(block: u32, element_bytes: u32, dimension: Dimension) -> Layout {
        Layout::new(&Desc {
            dimension,
            width: 67,
            height: 19,
            depth: 3,
            mips: 2,
            element_bytes,
            block,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S,
        })
        .unwrap()
    }

    fn part(slice: u32, rows: u32, pitch: u32) -> crate::texture::Part {
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        footprint.Footprint.RowPitch = pitch;
        footprint.Footprint.Depth = 1;
        crate::texture::Part { mip: 0, slice, footprint, rows }
    }

    #[test]
    fn tight_and_padded_uploads_match_array_and_relocated_block_rows() {
        for (block, element_bytes) in [(1, 4), (4, 8), (4, 16)] {
            let layout = layout(block, element_bytes, Dimension::Tex2d);
            let m = layout.mips[0];
            let row = (m.width * element_bytes) as usize;
            let len = row * m.height as usize;
            let image: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut tiled = vec![0; layout.size as usize];
            layout.tile(&mut tiled, 0, 2, &image, row, len).unwrap();
            let (start, end) = place(&layout, 0, 2);
            let moved = relocated(&layout, 2, start, end - start, &[(0, 2)], 0);
            let bytes = &tiled[start as usize..end as usize];
            for (r, src, slice) in [(&layout, tiled.as_slice(), 2), (&moved, bytes, 0)] {
                for pitch in [row, row.next_multiple_of(256)] {
                    let span = pitch * (m.height as usize - 1) + row;
                    let mut upload = vec![MaybeUninit::new(0xcd); span + 1];
                    let p = part(slice, m.height, pitch as u32);
                    let cpu = cpu_mip0(r, src, &p, row as u64, &mut upload[..span]).unwrap();
                    assert_eq!(cpu, image);
                    for (i, byte) in upload.into_iter().enumerate() {
                        let expected = if i < span && i % pitch < row {
                            image[i / pitch * row + i % pitch]
                        } else {
                            0xcd
                        };
                        // SAFETY: every byte started initialized, including padding.
                        assert_eq!(unsafe { byte.assume_init() }, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn incompatible_or_incomplete_mip_zero_leaves_upload_for_fallback() {
        let r = layout(1, 4, Dimension::Tex2d);
        let volume = layout(1, 4, Dimension::Tex3d);
        let tiled = vec![0; r.size.max(volume.size) as usize];
        let mut upload = vec![MaybeUninit::new(0xcd); 512 * 19];
        let mut p = part(0, 19, 512);
        assert!(cpu_mip0(&r, &[], &p, 268, &mut upload).is_none());
        assert!(cpu_mip0(&r, &tiled, &p, 267, &mut upload).is_none());
        assert!(cpu_mip0(&r, &tiled, &p, 268, &mut upload[..512 * 18 + 267]).is_none());
        assert!(cpu_mip0(&volume, &tiled, &p, 268, &mut upload).is_none());
        assert!(cpu_mip0(&r, &tiled, &part(0, 19, 267), 268, &mut upload).is_none());
        assert!(cpu_mip0(&r, &tiled, &part(0, 18, 512), 268, &mut upload).is_none());
        p.footprint.Footprint.Depth = 2;
        assert!(cpu_mip0(&r, &tiled, &p, 268, &mut upload).is_none());
        // SAFETY: the entire upload was initialized above.
        assert!(upload.iter().all(|b| unsafe { b.assume_init() } == 0xcd));
    }
}

#[cfg(test)]
mod bare_object_tests {
    use super::*;

    /// A loaded handle with no texture (its description has no console
    /// layout here, so nothing is uploaded, as when the host makes none).
    fn textureless_handle() -> u64 {
        let handle = hand_out_loaded(&Loaded {
            texture: 0,
            desc: [0; 14],
            memory: 0,
            size: 0,
            row_prefix_len: 0,
        });
        assert_ne!(handle, HANDLE);
        field_names(handle, true);
        handle
    }

    #[test]
    fn an_object_at_a_loaded_handle_with_no_texture_is_bare_and_names_the_handle_until_it_goes() {
        let handle = textureless_handle();
        assert!(matches!(object_asked(handle, &[0; 14], 0), AtHandle::Bare));
        field_names(handle, false);
        assert!(is_loaded(handle), "the bare object still names the handle");
        object_gone(handle);
        assert!(!is_loaded(handle), "released with its last object");
    }

    #[test]
    fn an_object_of_another_description_is_bare_and_counted() {
        let handle = textureless_handle();
        let mut other = [0u32; 14];
        other[4] = 64;
        assert!(matches!(object_asked(handle, &other, 0), AtHandle::Bare));
        assert!(matches!(object_asked(handle, &[0; 14], 0), AtHandle::Bare));
        field_names(handle, false);
        object_gone(handle);
        assert!(is_loaded(handle), "one of the two objects still names it");
        object_gone(handle);
        assert!(!is_loaded(handle));
    }

    #[test]
    fn a_mip_handle_still_has_no_object() {
        assert!(matches!(object_asked(HANDLE, &[0; 14], 0), AtHandle::Mip));
    }

    #[test]
    fn collect_ahead_targets_deduplicates_across_ops_and_respects_critical_pressure_gate() {
        use crate::commit_pressure::CommitPressure::{Critical, Normal, Tight};

        let a = Arc::new(Hosted::described(Default::default(), [0; 14], 0));
        let b = Arc::new(Hosted::described(Default::default(), [0; 14], 0));
        let ops = vec![
            Op::Copy { from: a.clone(), into: b.clone(), subresources: vec![(0, 0)] },
            Op::Shows { handle: HANDLE, hosted: b.clone() },
            Op::Shows { handle: HANDLE + 1, hosted: a.clone() },
            Op::Shows { handle: HANDLE + 2, hosted: b.clone() },
        ];
        let mut ahead = Vec::new();
        collect_ahead_targets(&ops, &mut ahead);
        assert_eq!(ahead.len(), 2, "duplicate targets across Copy/Shows ops must deduplicate");
        assert!(Arc::ptr_eq(&ahead[0].upgrade().unwrap(), &b));
        assert!(Arc::ptr_eq(&ahead[1].upgrade().unwrap(), &a));

        // Critical commit pressure pauses speculative mip pre-creation.
        assert!(ahead_allowed_under(Normal));
        assert!(ahead_allowed_under(Tight));
        assert!(!ahead_allowed_under(Critical));
    }

    #[test]
    fn store_trim_to_limit_and_drop_oldest_defer_hosted_drops() {
        let mut store = Store { ceiling: 100, limit: 100, floor: Some(100), ..Store::default() };
        let h1 = Arc::new(Hosted::described(Default::default(), [0; 14], 0));
        let h2 = Arc::new(Hosted::described(Default::default(), [0; 14], 0));
        let h3 = Arc::new(Hosted::described(Default::default(), [0; 14], 0));
        let n1 = Name { path: 1, index: 1, first: 0 };
        let n2 = Name { path: 1, index: 2, first: 0 };
        let n3 = Name { path: 1, index: 3, first: 0 };

        for (tick, (name, hosted, bytes)) in
            [(1, (n1, h1.clone(), 40)), (2, (n2, h2.clone(), 40)), (3, (n3, h3.clone(), 40))]
        {
            store.by_name.insert(
                name,
                Stored { hosted, key: [0; 14], users: 0, since: tick, bytes, hashes: None },
            );
            store.kept.insert(tick, name);
            store.kept_bytes += bytes;
        }
        let w1 = Arc::downgrade(&h1);
        let w2 = Arc::downgrade(&h2);
        let w3 = Arc::downgrade(&h3);
        drop(h1);
        drop(h2);
        drop(h3);

        // Trim 120 -> <= 80: oldest (n1) evicted into `evicted`, still alive until caller drops it.
        store.limit = 80;
        store.floor = Some(80);
        let mut evicted = Vec::new();
        store.trim_to_limit(10, None, &mut evicted);
        assert_eq!(store.kept_bytes, 80);
        assert_eq!(store.kept.len(), 2);
        assert_eq!(evicted.len(), 1);
        assert!(w1.upgrade().is_some(), "evicted Hosted must stay alive until dropped outside MIPS");
        assert!(w2.upgrade().is_some());
        assert!(w3.upgrade().is_some());

        // Dropping `evicted` releases the last Arc reference off-lock.
        evicted.clear();
        assert!(w1.upgrade().is_none());

        // Direct drop_oldest evicts n2 next (LRU order) and defers its drop.
        assert_eq!(store.drop_oldest(11, None, &mut evicted), Some(40));
        assert_eq!(store.kept_bytes, 40);
        assert_eq!(evicted.len(), 1);
        assert!(w2.upgrade().is_some());
        evicted.clear();
        assert!(w2.upgrade().is_none());
        assert!(w3.upgrade().is_some());
    }

    #[test]
    fn loaded_unsent_counter_tracks_insert_sent_free_and_repeat_sent() {
        let make_loaded = |has_unsent: bool| Record {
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
            shown: None,
            shown_name: None,
            shown_whole: false,
            shown_hashes: None,
            target: 0,
            changes: VecDeque::new(),
            next_change: 0,
            mutation_epoch: next_mutation_epoch(),
            short: 0,
            cpu_slices: BTreeMap::new(),
            cpu_image: None,
            loaded: Some(Box::new(Loading {
                field: false,
                told: false,
                objects: 0,
                row_prefix: None,
                unsent: has_unsent.then(|| Unsent {
                    buffer: None,
                    base: std::ptr::null(),
                    copies: Vec::new(),
                }),
                sent: false,
            })),
            demand_frame: 0,
            return_eligible_seq: 0,
        };

        let base = LOADED_UNSENT.load(Ordering::Acquire);
        let mut evicted = Vec::new();

        // insert -> sent -> repeated sent no-op -> free
        let h1 = with_mips(|m| insert(m, make_loaded(true), &mut evicted));
        assert_ne!(h1, HANDLE);
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base + 1);
        sent(h1);
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base);
        with_mips(|m| {
            let l = record(m, h1).unwrap().loaded.as_ref().unwrap();
            assert!(l.unsent.is_none());
            assert!(l.sent);
        });
        sent(h1);
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base);
        with_mips(|m| free(m, h1));
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base);

        // insert -> free before sent
        let h2 = with_mips(|m| insert(m, make_loaded(true), &mut evicted));
        assert_ne!(h2, HANDLE);
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base + 1);
        with_mips(|m| free(m, h2));
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base);

        // Loaded handle without unsent upload leaves counter unchanged.
        let h3 = with_mips(|m| insert(m, make_loaded(false), &mut evicted));
        assert_ne!(h3, HANDLE);
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base);
        sent(h3);
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base);
        with_mips(|m| free(m, h3));
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), base);
        assert_eq!(LOADED_UNSENT.load(Ordering::Acquire), 0);
    }

    #[test]
    fn change_places_movable_rejects_loaded_records_even_when_sent_and_idle() {
        let hosted = Hosted::for_compaction_test(10);
        let mut rec = Record {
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
            shown: None,
            shown_name: None,
            shown_whole: true,
            shown_hashes: None,
            target: 0,
            changes: VecDeque::new(),
            next_change: 0,
            mutation_epoch: next_mutation_epoch(),
            short: 0,
            cpu_slices: BTreeMap::new(),
            cpu_image: None,
            loaded: None,
            demand_frame: 0,
            return_eligible_seq: 0,
        };
        assert!(change_places_movable(&rec, &hosted));
        rec.loaded = Some(Box::new(Loading {
            field: true,
            told: true,
            objects: 0,
            row_prefix: None,
            unsent: None,
            sent: true,
        }));
        assert!(
            !change_places_movable(&rec, &hosted),
            "loaded record must be excluded from synchronous change_places relocation (A1)"
        );
    }

    #[test]
    fn cross_queue_fence_lag_prevents_premature_eviction_credit() {
        use crate::host::QueueFences;
        const MIB: u64 = 1 << 20;

        let mut store = Store::default();
        let target_fences = QueueFences { submission: 10, copy: 5, early: 3, back: 2 };
        store.going.push_back(TrackedEviction {
            bytes: 128 * MIB,
            fences: target_fences,
            retired_frame: None,
        });

        // Graphics submission retired (10 -> 12), but copy/early/back queues lag behind:
        // ZERO eviction credit is allowed until EVERY queue fence retires.
        store.retire_going(QueueFences { submission: 12, copy: 4, early: 3, back: 2 }, 100);
        assert_eq!(store.retired_going_bytes(), 0);
        store.retire_going(QueueFences { submission: 12, copy: 5, early: 2, back: 2 }, 101);
        assert_eq!(store.retired_going_bytes(), 0);
        store.retire_going(QueueFences { submission: 12, copy: 5, early: 3, back: 1 }, 102);
        assert_eq!(store.retired_going_bytes(), 0);

        // Once the last lagging queue retires, retired_going_bytes becomes available
        // for GOING_FRAMES, while effective_headroom never double-counts going bytes.
        store.retire_going(QueueFences { submission: 12, copy: 5, early: 3, back: 2 }, 103);
        assert_eq!(store.retired_going_bytes(), 128 * MIB);
        assert_eq!(
            crate::texheap::effective_headroom(7000 * MIB, 6900 * MIB, 40 * MIB, 20 * MIB),
            40 * MIB
        );

        // Going entry stays for GOING_FRAMES after retirement, then expires.
        store.retire_going(QueueFences { submission: 15, copy: 8, early: 6, back: 5 }, 103 + GOING_FRAMES);
        assert_eq!(store.retired_going_bytes(), 0);
        assert_eq!(store.going_bytes(), 0);
    }

    #[test]
    fn anti_starvation_return_order_bounds_old_mip_latency_under_steady_new_arrivals() {
        // 8 older active mips (seq 1..=8), plus our continuously requested old mip at seq 9.
        // Every tick, 6 brand-new actively demanded mips arrive and batch budget is 4.
        // Pure newest-first would starve seq 9 forever; anti-starvation guarantees service
        // within <= 9 ticks (reserve = max(1, 4 / 4) = 1 oldest-eligible slot per tick).
        let mut waiting: Vec<(ReturnPriority, u64)> = (1..=9u64)
            .map(|seq| {
                (
                    ReturnPriority {
                        active_demand: true,
                        eligible_seq: seq,
                        last_demand: 1,
                        tie_key: seq,
                    },
                    seq,
                )
            })
            .collect();
        // Also add an older INACTIVE mip that must NOT jump ahead of active demand.
        waiting.push((
            ReturnPriority {
                active_demand: false,
                eligible_seq: 0,
                last_demand: 0,
                tie_key: 9999,
            },
            9999,
        ));

        let max_batch = 4usize;
        let mut next_seq = 10u64;
        let mut old_served_tick = None;
        let mut inactive_served_before_old = false;
        let mut newest_also_served = false;

        for tick in 2..=20u64 {
            // Continuously request our old mip (seq 9) every tick without resetting eligible_seq.
            for (p, id) in &mut waiting {
                if *id == 9 {
                    p.last_demand = tick;
                }
            }
            // Inject 6 brand-new actively demanded arrivals every tick.
            let newest_this_tick = next_seq + 5;
            for _ in 0..6 {
                let seq = next_seq;
                next_seq += 1;
                waiting.push((
                    ReturnPriority {
                        active_demand: true,
                        eligible_seq: seq,
                        last_demand: tick,
                        tie_key: seq,
                    },
                    seq,
                ));
            }
            let ordered = order_return_candidates(waiting.clone(), max_batch);
            let served: HashSet<u64> = ordered.into_iter().take(max_batch).collect();
            if served.contains(&newest_this_tick) {
                newest_also_served = true;
            }
            if served.contains(&9999) && old_served_tick.is_none() {
                inactive_served_before_old = true;
            }
            if served.contains(&9) {
                old_served_tick = Some(tick);
                break;
            }
            waiting.retain(|(_, id)| !served.contains(id));
        }

        assert!(!inactive_served_before_old, "active demand must always beat inactive work");
        assert!(newest_also_served, "non-reserved batch slots must still serve newest arrivals");
        let served_at = old_served_tick.expect("continuously requested old mip must not starve");
        assert!(
            served_at <= 10,
            "old mip (seq 9 behind 8 older items with reserve=1/tick) must be served by tick 10, got {served_at}"
        );
    }

    #[test]
    fn re_promotion_blocked_while_texture_or_heap_is_draining_until_all_fences_retire() {
        use crate::host::QueueFences;
        const MIB: u64 = 1 << 20;

        let desc = [3, 0, 0, 0, 64, 0, 64, (1 << 16) | 1, 28, 1, 0, 1, 0, 0];
        let key = crate::resource::placed_desc_key(&desc);
        let shape = crate::texevents::handle_shape(&key, 0).expect("valid shape");

        let src = Hosted::for_compaction_test(10);
        let dst_aside = Hosted::for_compaction_test(20);
        dst_aside.set_aside(true);
        let other_on_draining_heap = Hosted::for_compaction_test(10);
        other_on_draining_heap.set_aside(true);
        let clean_aside = Hosted::for_compaction_test(30);
        clean_aside.set_aside(true);

        let make_rec = |hosted: Arc<Hosted>| Record {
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
            shown: Some((0, shape.clone(), hosted)),
            shown_name: None,
            shown_whole: true,
            shown_hashes: None,
            target: 0,
            changes: VecDeque::new(),
            next_change: 0,
            mutation_epoch: next_mutation_epoch(),
            short: 0,
            cpu_slices: BTreeMap::new(),
            cpu_image: None,
            loaded: None,
            demand_frame: 100,
            return_eligible_seq: 1,
        };

        let mut m = Mips::default();
        let mut evicted = Vec::new();
        let h_dst = insert(&mut m, make_rec(dst_aside.clone()), &mut evicted);
        let h_same_heap = insert(&mut m, make_rec(other_on_draining_heap.clone()), &mut evicted);
        let h_clean = insert(&mut m, make_rec(clean_aside.clone()), &mut evicted);

        let drain_fences = QueueFences { submission: 20, copy: 7, early: 0, back: 3 };
        let batch_id = m.reclaim.note_drain(
            Arc::as_ptr(&src) as usize,
            Arc::as_ptr(&dst_aside) as usize,
            src.heap(),
            64 * MIB,
        );
        m.reclaim.stamp_submitted_fences(batch_id, drain_fences);
        assert_eq!(m.reclaim.in_flight_drain_bytes(), 64 * MIB);
        assert!(m.reclaim.is_heap_draining(10));

        let back_plan = places_plan(PlaceMove::Back(128 * MIB), false, false, 100, 0).unwrap();
        // While back queue lags (back=2 < 3), drain stays active: dst_aside is blocked for
        // change_places, heap 10 stays draining for compaction, while clean textures remain eligible.
        m.retire_reclaim(QueueFences { submission: 25, copy: 9, early: 1, back: 2 }, 100);
        let candidates = collect_place_candidates(&mut m, back_plan, 100);
        let picked_handles: Vec<u64> = candidates.iter().flat_map(|(_, _, hs)| hs.iter().copied()).collect();
        assert!(!picked_handles.contains(&h_dst), "draining destination texture must not be re-promoted");
        assert!(picked_handles.contains(&h_same_heap), "change_places must not exclude unrelated co-resident textures");
        assert!(picked_handles.contains(&h_clean), "unrelated clean texture remains eligible");
        assert!(m.reclaim.is_heap_draining(10));

        // Once all queue fences retire, drain finishes and re-promotion unblocks.
        m.retire_reclaim(QueueFences { submission: 25, copy: 9, early: 1, back: 3 }, 101);
        assert_eq!(m.reclaim.in_flight_drain_bytes(), 0);
        assert!(!m.reclaim.is_heap_draining(10));
        let candidates_after = collect_place_candidates(&mut m, back_plan, 101);
        let picked_after: Vec<u64> = candidates_after.iter().flat_map(|(_, _, hs)| hs.iter().copied()).collect();
        assert!(picked_after.contains(&h_dst));
        assert!(picked_after.contains(&h_same_heap));
        assert!(picked_after.contains(&h_clean));
    }

    #[test]
    fn unstamped_drain_and_promotion_never_retire_until_stamped_with_real_submission_fences() {
        use crate::host::QueueFences;
        const MIB: u64 = 1 << 20;

        let mut reclaim = ReclaimState::default();
        let b_drain = reclaim.note_drain(0x100, 0x200, 10, 32 * MIB);
        let b_promo = reclaim.note_promotion(0x300, 16 * MIB);

        // Even if every GPU queue reports u64::MAX completed, unstamped (`None`)
        // entries MUST remain in-flight, counted, and blocking re-promotion.
        let max_done = QueueFences { submission: u64::MAX, copy: u64::MAX, early: u64::MAX, back: u64::MAX };
        reclaim.retire(max_done);
        assert_eq!(reclaim.in_flight_drain_bytes(), 32 * MIB);
        assert_eq!(reclaim.pending_promotion_bytes(), 16 * MIB);
        assert!(reclaim.is_texture_draining(0x100));
        assert!(reclaim.is_texture_draining(0x200));
        assert!(reclaim.is_heap_draining(10));
        assert!(reclaim.has_unstamped());

        // Stamp only up to b_drain first: b_promo must stay unstamped.
        let real_fences = QueueFences { submission: 50, copy: 12, early: 7, back: 4 };
        reclaim.stamp_submitted_fences(b_drain, real_fences);
        assert!(reclaim.has_unstamped());
        reclaim.stamp_submitted_fences(b_promo, real_fences);
        assert!(!reclaim.has_unstamped());

        // Lagging any single one of the 4 queues keeps both entries active.
        reclaim.retire(QueueFences { submission: 49, copy: 12, early: 7, back: 4 });
        assert_eq!(reclaim.in_flight_drain_bytes(), 32 * MIB);
        assert_eq!(reclaim.pending_promotion_bytes(), 16 * MIB);
        reclaim.retire(QueueFences { submission: 50, copy: 11, early: 7, back: 4 });
        assert_eq!(reclaim.in_flight_drain_bytes(), 32 * MIB);
        assert_eq!(reclaim.pending_promotion_bytes(), 16 * MIB);
        reclaim.retire(QueueFences { submission: 50, copy: 12, early: 6, back: 4 });
        assert_eq!(reclaim.in_flight_drain_bytes(), 32 * MIB);
        assert_eq!(reclaim.pending_promotion_bytes(), 16 * MIB);
        reclaim.retire(QueueFences { submission: 50, copy: 12, early: 7, back: 3 });
        assert_eq!(reclaim.in_flight_drain_bytes(), 32 * MIB);
        assert_eq!(reclaim.pending_promotion_bytes(), 16 * MIB);

        // Once all 4 queues catch up, both retire cleanly.
        reclaim.retire(real_fences);
        assert_eq!(reclaim.in_flight_drain_bytes(), 0);
        assert_eq!(reclaim.pending_promotion_bytes(), 0);
        assert!(!reclaim.is_texture_draining(0x100));
        assert!(!reclaim.is_texture_draining(0x200));
        assert!(!reclaim.is_heap_draining(10));
    }

    #[test]
    fn collect_place_candidates_filters_placement_before_return_seq_and_ordering() {
        const MIB: u64 = 1 << 20;
        let desc = [3, 0, 0, 0, 64, 0, 64, (1 << 16) | 1, 28, 1, 0, 1, 0, 0];
        let key = crate::resource::placed_desc_key(&desc);
        let shape = crate::texevents::handle_shape(&key, 0).expect("valid shape");

        let make_rec = |hosted: Arc<Hosted>, return_eligible_seq: u64| Record {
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
            shown: Some((0, shape.clone(), hosted)),
            shown_name: None,
            shown_whole: true,
            shown_hashes: None,
            target: 0,
            changes: VecDeque::new(),
            next_change: 0,
            mutation_epoch: next_mutation_epoch(),
            short: 0,
            cpu_slices: BTreeMap::new(),
            cpu_image: None,
            loaded: None,
            demand_frame: 100,
            return_eligible_seq,
        };

        let on_card = Hosted::for_compaction_test(10);
        let on_aside = Hosted::for_compaction_test(0);
        on_aside.set_aside(true);

        let mut m = Mips::default();
        let mut evicted = Vec::new();
        // Give the on-Card texture a stale return_eligible_seq to verify it gets cleared.
        let h_card = insert(&mut m, make_rec(on_card.clone(), 42), &mut evicted);
        let h_aside = insert(&mut m, make_rec(on_aside.clone(), 0), &mut evicted);

        // Return (`!plan.aside`): stamps return_eligible_seq and selects ONLY `on_aside` textures,
        // and clears stale `return_eligible_seq` on on-Card textures.
        let back_plan = places_plan(PlaceMove::Back(128 * MIB), false, false, 100, 0).unwrap();
        let back_candidates = collect_place_candidates(&mut m, back_plan, 100);
        let back_handles: Vec<u64> = back_candidates.iter().flat_map(|(_, _, hs)| hs.iter().copied()).collect();
        assert_eq!(back_handles, vec![h_aside]);
        assert_eq!(record(&mut m, h_card).unwrap().return_eligible_seq, 0);
        assert!(record(&mut m, h_aside).unwrap().return_eligible_seq > 0);

        // Drain (`plan.aside`): selects ONLY on-Card textures.
        let aside_plan = places_plan(PlaceMove::Aside(128 * MIB), false, true, 100, 0).unwrap();
        let aside_candidates = collect_place_candidates(&mut m, aside_plan, 100);
        let aside_handles: Vec<u64> = aside_candidates.iter().flat_map(|(_, _, hs)| hs.iter().copied()).collect();
        assert_eq!(aside_handles, vec![h_card]);
    }

    #[test]
    fn change_places_does_not_exclude_co_resident_textures_on_same_heap() {
        const MIB: u64 = 1 << 20;
        let desc = [3, 0, 0, 0, 64, 0, 64, (1 << 16) | 1, 28, 1, 0, 1, 0, 0];
        let key = crate::resource::placed_desc_key(&desc);
        let shape = crate::texevents::handle_shape(&key, 0).expect("valid shape");

        let make_rec = |hosted: Arc<Hosted>, cpu_read: bool| Record {
            range: Range {
                kind: Kind::Whole,
                texinfo: 0,
                class: 0,
                desc: [0; 14],
                first: 0,
                size: 0,
                cpu_read,
                shifted: false,
                content: None,
            },
            key: [0; 14],
            shown: Some((0, shape.clone(), hosted)),
            shown_name: None,
            shown_whole: true,
            shown_hashes: None,
            target: 0,
            changes: VecDeque::new(),
            next_change: 0,
            mutation_epoch: next_mutation_epoch(),
            short: 0,
            cpu_slices: BTreeMap::new(),
            cpu_image: None,
            loaded: None,
            demand_frame: 100,
            return_eligible_seq: 0,
        };

        let shared_heap = 77u64;
        let pinned_sibling = Hosted::for_compaction_test(shared_heap);
        let draining_sibling = Hosted::for_compaction_test(shared_heap);
        let clean_movable = Hosted::for_compaction_test(shared_heap);

        let mut m = Mips::default();
        let mut evicted = Vec::new();
        let h_pinned = insert(&mut m, make_rec(pinned_sibling.clone(), true), &mut evicted);
        let h_draining = insert(&mut m, make_rec(draining_sibling.clone(), false), &mut evicted);
        let h_clean = insert(&mut m, make_rec(clean_movable.clone(), false), &mut evicted);

        m.reclaim.note_drain(Arc::as_ptr(&draining_sibling) as usize, 0x9999, shared_heap, 16 * MIB);
        assert!(m.reclaim.is_heap_draining(shared_heap));

        let aside_plan = places_plan(PlaceMove::Aside(128 * MIB), false, true, 100, 0).unwrap();
        let candidates = collect_place_candidates(&mut m, aside_plan, 100);
        let handles: Vec<u64> = candidates.iter().flat_map(|(_, _, hs)| hs.iter().copied()).collect();
        assert!(!handles.contains(&h_pinned), "pinned sibling stays excluded");
        assert!(!handles.contains(&h_draining), "draining sibling stays excluded");
        assert!(
            handles.contains(&h_clean),
            "clean movable texture on same heap must NOT be blocked by pinned/draining siblings"
        );
        assert!(m.reclaim.is_heap_draining(shared_heap), "compaction still sees heap as draining");
    }

    #[test]
    fn compaction_drain_never_credits_card_headroom_and_effective_headroom_never_double_counts() {
        use crate::host::QueueFences;
        const MIB: u64 = 1 << 20;

        let target = 7000 * MIB;
        let used = 6800 * MIB;
        let mut reclaim = ReclaimState::default();

        // Card->Card compaction registers an in-flight drain (reserving its bytes and blocking re-promotion).
        let batch_id = reclaim.note_drain(0x111, 0x222, 42, 64 * MIB);
        assert_eq!(reclaim.in_flight_drain_bytes(), 64 * MIB);
        assert_eq!(
            crate::texheap::effective_headroom(
                target,
                used,
                reclaim.pending_promotion_bytes(),
                reclaim.in_flight_drain_bytes(),
            ),
            136 * MIB
        );

        // Stamp and retire the compaction drain: headroom returns ONLY to `target - used` (200 MiB),
        // with ZERO phantom credit above `target - used`.
        let done = QueueFences { submission: 10, copy: 2, early: 1, back: 1 };
        reclaim.stamp_submitted_fences(batch_id, done);
        reclaim.retire(done);
        assert_eq!(reclaim.in_flight_drain_bytes(), 0);
        assert_eq!(
            crate::texheap::effective_headroom(
                target,
                used,
                reclaim.pending_promotion_bytes(),
                reclaim.in_flight_drain_bytes(),
            ),
            200 * MIB
        );
    }

    #[test]
    fn store_trim_damps_repeat_eviction_while_going_fences_are_in_flight() {
        use crate::host::QueueFences;
        const MIB: u64 = 1 << 20;

        let mut store = Store::default();
        let target_fences = QueueFences { submission: 20, copy: 5, early: 2, back: 1 };
        store.going.push_back(TrackedEviction {
            bytes: 128 * MIB,
            fences: target_fences,
            retired_frame: None,
        });

        // While GPU fences are still in-flight, `going_bytes()` includes the entry to damp
        // repeat `Store::trim` deficits, whereas `retired_going_bytes()` is 0 and
        // `effective_headroom` gets 0 credit from `going`.
        store.retire_going(QueueFences { submission: 19, copy: 5, early: 2, back: 1 }, 50);
        assert_eq!(store.going_bytes(), 128 * MIB);
        assert_eq!(store.retired_going_bytes(), 0);
        assert_eq!(kept_deficit(160 * MIB, store.going_bytes(), 0), 32 * MIB);
        assert_eq!(crate::texheap::effective_headroom(7000 * MIB, 6900 * MIB, 40 * MIB, 20 * MIB), 40 * MIB);

        // After fences retire, `going_bytes()` continues damping for `GOING_FRAMES`, then drops to 0.
        store.retire_going(target_fences, 51);
        assert_eq!(store.going_bytes(), 128 * MIB);
        assert_eq!(store.retired_going_bytes(), 128 * MIB);
        store.retire_going(target_fences, 51 + GOING_FRAMES);
        assert_eq!(store.going_bytes(), 0);
        assert_eq!(store.retired_going_bytes(), 0);
    }
}

#[cfg(test)]
mod gap_tests;
