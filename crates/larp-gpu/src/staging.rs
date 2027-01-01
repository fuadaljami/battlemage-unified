//! Upload memory for bytes the CPU sends to buffers in the card's memory.
//! A user cuts a piece of `n` bytes, writes the bytes into it, and queues a
//! copy out of it; the submission that takes the copy marks the piece taken
//! by its number. Pieces are cut from arenas of [`ARENA`] bytes, and an arena
//! is cut from again once nothing waits in it and the highest submission
//! that took a piece of it has finished. A piece of more than
//! [`ARENA_PIECE_MOST`] bytes is an upload buffer of its own, which the
//! caller retires once its copy is on a queue.
//!
//! Each user keeps its own [`Staging`] behind its own lock (the buffer
//! objects' uploads, `crate::shadow`; the fed heap, `crate::heapfeed`): the
//! arenas are written only under it.
//!
//! The lock protects the arenas; the host's call that makes upload memory is
//! made with no lock held, since the submitting thread waits for the users'
//! locks. So [`Staging::cut`] never makes memory: where no arena has room
//! and none is free, or the piece is a buffer of its own, it says what is
//! wanted ([`Want`]). The user lets its lock go, has it made
//! ([`Want::make`]), takes the lock again and cuts the piece from what was
//! made ([`Staging::cut_with`]). An arena made by a thread that another
//! thread's arena overtook meanwhile is a spare. Idle spares go back
//! after the load ([`Staging::trim`]).
//!
//! What the users keep for it: a piece's bytes are read and its copy queued
//! in one section of the user's lock, the cut included, so that a later
//! copy holds later bytes whichever threads make them.

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::host;

/// Bytes of an upload arena.
const ARENA: u64 = 16 << 20;
const ARENA_SMALL_CARD: u64 = 8 << 20;
/// An upload of more than this gets a buffer of its own.
const ARENA_PIECE_MOST: u64 = 4 << 20;
const ARENA_PIECE_MOST_SMALL_CARD: u64 = 2 << 20;
/// Idle retention window for spare upload arenas (60 s default; 2 s on small card over target).
const IDLE_MS: u64 = 60_000;
const IDLE_MS_SMALL_OVER: u64 = 2_000;
/// Maximum idle spare arenas retained (excluding the `current` arena).
const MAX_IDLE_ARENAS: usize = 4;
const MAX_IDLE_ARENAS_SMALL_OVER: usize = 2;
/// Maximum eligible free upload-staging spares retained under `Tight` commit/RAM
/// pressure (`3C-07`: 32 MiB cap, never altering B580's 64 MiB texheap blocks).
pub(crate) const PRESSURE_SPARE_CAP_BYTES: u64 = 32 << 20;

fn arena_sizes(small_card: bool) -> (u64, u64) {
    if small_card {
        (ARENA_SMALL_CARD, ARENA_PIECE_MOST_SMALL_CARD)
    } else {
        (ARENA, ARENA_PIECE_MOST)
    }
}

fn idle_ms(small_card: bool, over_target: bool) -> u64 {
    if small_card && over_target { IDLE_MS_SMALL_OVER } else { IDLE_MS }
}

fn max_idle_arenas(small_card: bool, over_target: bool) -> usize {
    if small_card && over_target { MAX_IDLE_ARENAS_SMALL_OVER } else { MAX_IDLE_ARENAS }
}

/// Effective idle upload-staging spare count under commit/RAM `pressure`:
/// - `Normal`: unchanged (`max_idle_arenas`)
/// - `Tight`: capped so retained eligible free spares stay within `tight_cap_bytes`
/// - `Critical`: `0` (all eligible free spares released)
fn max_idle_arenas_under(
    small_card: bool,
    over_target: bool,
    arena_bytes: u64,
    pressure: crate::commit_pressure::CommitPressure,
    tight_cap_bytes: u64,
) -> usize {
    use crate::commit_pressure::CommitPressure;
    let base = max_idle_arenas(small_card, over_target);
    match pressure {
        CommitPressure::Normal => base,
        CommitPressure::Tight => base.min((tight_cap_bytes / arena_bytes.max(1)) as usize),
        CommitPressure::Critical => 0,
    }
}

fn trim_slots<T>(
    slots: &mut Vec<Option<T>>,
    current: Option<usize>,
    finished: u64,
    now: u64,
    limit_ms: u64,
    max_idle: usize,
    mut usage_mut: impl FnMut(&mut T) -> &mut Usage,
) -> (Vec<T>, usize) {
    let mut released = Vec::new();
    let mut reusable_spares: Vec<(u64, usize)> = Vec::new();
    for (i, slot) in slots.iter_mut().enumerate() {
        if Some(i) == current {
            continue;
        }
        let Some(item) = slot.as_mut() else {
            continue;
        };
        let usage = usage_mut(item);
        if usage.expired_after(finished, now, limit_ms) {
            released.push(slot.take().unwrap());
        } else if usage.reusable(finished) {
            let since = *usage.idle_since.get_or_insert(now);
            reusable_spares.push((since, i));
        }
    }
    let mut kept = reusable_spares.len();
    if reusable_spares.len() > max_idle {
        // Drop oldest-idle spares first; break ties by highest index so trailing `None`s pop.
        reusable_spares.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        let excess = reusable_spares.len() - max_idle;
        for &(_, i) in &reusable_spares[..excess] {
            if let Some(item) = slots[i].take() {
                released.push(item);
                kept -= 1;
            }
        }
    }
    while slots.last().is_some_and(Option::is_none) {
        slots.pop();
    }
    if slots.is_empty() {
        slots.shrink_to_fit();
    }
    (released, kept)
}

/// Upload memory cut for one upload: the CPU writes the piece, and the
/// copy of the submission that takes it reads it.
pub(crate) struct Piece {
    pub(crate) buffer: ID3D12Resource,
    /// Where the piece begins in `buffer`.
    pub(crate) offset: u64,
    /// Where the CPU writes it (`buffer`'s mapping at `offset`).
    pub(crate) data: *mut u8,
    /// The arena it was cut from; none for a buffer of its own.
    pub(crate) arena: Option<usize>,
}

/// Backing buffer of a [`RawPiece`] cut from [`Staging`]: either a stable
/// arena index (zero COM clone on cut; snapshotted once per submission under
/// the caller's lock via [`Staging::snapshot_arenas`]) or a standalone upload
/// buffer owned directly by the piece.
pub(crate) enum PieceBuf {
    Arena(usize),
    Own(ID3D12Resource),
}

#[inline]
pub(crate) fn same_buf_source(
    a_arena: Option<usize>,
    b_arena: Option<usize>,
    same_own: impl FnOnce() -> bool,
) -> bool {
    match (a_arena, b_arena) {
        (Some(a), Some(b)) => a == b,
        (None, None) => same_own(),
        _ => false,
    }
}

impl PieceBuf {
    #[inline]
    pub(crate) fn arena_index(&self) -> Option<usize> {
        match self {
            PieceBuf::Arena(i) => Some(*i),
            PieceBuf::Own(_) => None,
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn is_own(&self) -> bool {
        matches!(self, PieceBuf::Own(_))
    }

    #[inline]
    pub(crate) fn same_source(&self, other: &Self) -> bool {
        same_buf_source(self.arena_index(), other.arena_index(), || match (self, other) {
            (PieceBuf::Own(a), PieceBuf::Own(b)) => a == b,
            _ => false,
        })
    }
}

/// Upload memory cut for one upload without cloning the arena's COM resource.
/// Arena cuts carry [`PieceBuf::Arena`] and rely on [`Staging::snapshot_arenas`]
/// under the caller's lock before draining.
pub(crate) struct RawPiece {
    pub(crate) buf: PieceBuf,
    /// Where the piece begins in its upload buffer.
    pub(crate) offset: u64,
    /// Where the CPU writes it (the buffer's mapping at `offset`).
    pub(crate) data: *mut u8,
}

fn snapshot_slots<T, R>(
    slots: &[Option<T>],
    indices: impl IntoIterator<Item = usize>,
    mut clone_item: impl FnMut(&T) -> R,
) -> Vec<Option<R>> {
    let mut out: Vec<Option<R>> = Vec::new();
    for i in indices {
        if i >= out.len() {
            out.resize_with(i + 1, || None);
        }
        if out[i].is_none() {
            let item = slots[i].as_ref().expect("queued arena index must be live");
            out[i] = Some(clone_item(item));
        }
    }
    out
}

/// One arena of upload memory.
struct Arena {
    buffer: ID3D12Resource,
    data: *mut u8,
    /// Bytes cut since it was last (re)started.
    used: u64,
    /// Total capacity of `buffer` in bytes.
    len: u64,
    usage: Usage,
}

#[derive(Default)]
struct Usage {
    /// Pieces cut and not yet taken by a submission.
    waiting: u32,
    /// The highest submission that took a piece of it: it is used again
    /// once that one has finished and nothing waits in it.
    sent_in: u64,
    idle_since: Option<u64>,
}

impl Usage {
    fn note_cut(&mut self) {
        self.waiting += 1;
        self.idle_since = None;
    }

    fn note_taken(&mut self, number: u64) {
        self.waiting = self.waiting.saturating_sub(1);
        self.sent_in = self.sent_in.max(number);
    }

    fn reusable(&self, finished: u64) -> bool {
        self.waiting == 0 && self.sent_in <= finished
    }

    fn expired_after(&mut self, finished: u64, now: u64, limit_ms: u64) -> bool {
        self.reusable(finished) && now.saturating_sub(*self.idle_since.get_or_insert(now)) >= limit_ms
    }

    #[cfg(test)]
    fn expired(&mut self, finished: u64, now: u64) -> bool {
        self.expired_after(finished, now, IDLE_MS)
    }
}

/// A user's arenas.
pub(crate) struct Staging {
    // Keep indices stable while queued pieces still refer to them.
    arenas: Vec<Option<Arena>>,
    /// The arena pieces are cut from now.
    current: Option<usize>,
    /// The name its arenas are given on the host.
    name: &'static str,
    /// Told of every upload buffer made: whether an arena, and its bytes.
    made: fn(bool, u64),
    /// Optional `[normal, small_card]` `(arena_len, piece_most)` override.
    sizes_override: Option<[(u64, u64); 2]>,
}

// SAFETY: the arenas' mappings are written only by the holder of the
// `Staging` (each user keeps it behind its own lock); D3D12 objects are
// free-threaded.
unsafe impl Send for Staging {}

impl Staging {
    /// No arenas yet. `name`: what its arenas are called on the host;
    /// `made`: told of each upload buffer made (whether an arena, bytes).
    pub(crate) const fn new(name: &'static str, made: fn(bool, u64)) -> Staging {
        Staging { arenas: Vec::new(), current: None, name, made, sizes_override: None }
    }

    /// No arenas yet, with custom `(arena_len, piece_most)` sizes for normal
    /// and small-card adapters.
    pub(crate) const fn new_sized(
        name: &'static str,
        made: fn(bool, u64),
        normal: (u64, u64),
        small: (u64, u64),
    ) -> Staging {
        Staging {
            arenas: Vec::new(),
            current: None,
            name,
            made,
            sizes_override: Some([normal, small]),
        }
    }

    fn sizes(&self) -> (u64, u64) {
        let small = crate::cardmem::small_card();
        self.sizes_override
            .map_or_else(|| arena_sizes(small), |s| s[usize::from(small)])
    }

    /// Upload memory for `len` bytes: from an arena, or a buffer of its own
    /// over [`ARENA_PIECE_MOST`]. Makes nothing: where that takes upload
    /// memory not yet made, what is wanted, which the caller makes with its
    /// lock let go and cuts from with [`Staging::cut_with`].
    pub(crate) fn cut(&mut self, len: u64) -> Result<Piece, Want> {
        let (arena_len, piece_most) = self.sizes();
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, arena_len, own, name, made };
        if len > piece_most {
            return Err(want(true));
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            let finished = crate::host::finished();
            let free = self
                .arenas
                .iter()
                .position(|a| a.as_ref().is_some_and(|a| a.usage.reusable(finished) && piece <= a.len));
            let Some(i) = free else {
                return Err(want(false));
            };
            self.arenas[i].as_mut().unwrap().used = 0;
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// Upload memory for `len` bytes from `made` (a [`Want`]'s, made with
    /// no lock held): a buffer of its own is the piece; an arena is added
    /// to the arenas, becomes the current one if that has no room for the
    /// piece, and the piece is cut from the current one. `Err(made)`, with
    /// nothing changed, where `made` cannot hold the piece (an arena for a
    /// piece over [`ARENA_PIECE_MOST`], a buffer of its own shorter than
    /// `len`): never for the `len` of the [`Want`] it was made for. The
    /// caller drops it with its lock let go.
    pub(crate) fn cut_with(&mut self, len: u64, made: Made) -> Result<Piece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(Piece { buffer: made.buffer, offset: 0, data: made.data, arena: None });
        }
        let (_, piece_most) = self.sizes();
        if len > piece_most {
            return Err(made);
        }
        let arena = Some(Arena { buffer: made.buffer, data: made.data, used: 0, len: made.len, usage: Usage::default() });
        let i = self.arenas.iter().position(Option::is_none).unwrap_or(self.arenas.len());
        if i == self.arenas.len() {
            self.arenas.push(arena);
        } else {
            self.arenas[i] = arena;
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// [`Staging::cut_with`] of `made` where there is some and it holds the
    /// piece, else [`Staging::cut`]. What of `made` is not used stays in it,
    /// for the caller to drop with its lock let go.
    pub(crate) fn cut_from(&mut self, len: u64, made: &mut Option<Made>) -> Result<Piece, Want> {
        match made.take().map(|m| self.cut_with(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut(len)
            }
            None => self.cut(len),
        }
    }

    fn cut_ref(&mut self, len: u64) -> Result<RawPiece, Want> {
        let (arena_len, piece_most) = self.sizes();
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, arena_len, own, name, made };
        if len > piece_most {
            return Err(want(true));
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            let finished = crate::host::finished();
            let free = self
                .arenas
                .iter()
                .position(|a| a.as_ref().is_some_and(|a| a.usage.reusable(finished) && piece <= a.len));
            let Some(i) = free else {
                return Err(want(false));
            };
            self.arenas[i].as_mut().unwrap().used = 0;
            self.current = Some(i);
        }
        Ok(self.cut_current_ref(piece))
    }

    fn cut_ref_with(&mut self, len: u64, made: Made) -> Result<RawPiece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(RawPiece { buf: PieceBuf::Own(made.buffer), offset: 0, data: made.data });
        }
        let (_, piece_most) = self.sizes();
        if len > piece_most {
            return Err(made);
        }
        let arena = Some(Arena { buffer: made.buffer, data: made.data, used: 0, len: made.len, usage: Usage::default() });
        let i = self.arenas.iter().position(Option::is_none).unwrap_or(self.arenas.len());
        if i == self.arenas.len() {
            self.arenas.push(arena);
        } else {
            self.arenas[i] = arena;
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            self.current = Some(i);
        }
        Ok(self.cut_current_ref(piece))
    }

    /// Like [`Staging::cut_from`], except arena cuts return [`PieceBuf::Arena`]
    /// with zero COM `ID3D12Resource::clone`. Standalone uploads return
    /// [`PieceBuf::Own`]. Callers must call [`Staging::snapshot_arenas`] under
    /// their staging lock before draining.
    pub(crate) fn cut_ref_from(&mut self, len: u64, made: &mut Option<Made>) -> Result<RawPiece, Want> {
        match made.take().map(|m| self.cut_ref_with(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut_ref(len)
            }
            None => self.cut_ref(len),
        }
    }

    fn has_room(&self, piece: u64) -> bool {
        self.current
            .is_some_and(|i| self.arenas[i].as_ref().is_some_and(|a| a.used + piece <= a.len))
    }

    /// A piece of `piece` bytes (on 16) from the current arena, which has
    /// room for it.
    fn cut_current(&mut self, piece: u64) -> Piece {
        let i = self.current.expect("an arena with room is current");
        let a = self.arenas[i].as_mut().unwrap();
        let at = a.used;
        a.used += piece;
        a.usage.waiting += 1;
        a.usage.idle_since = None;
        // SAFETY: inside the arena's mapping (`ARENA` bytes).
        Piece { buffer: a.buffer.clone(), offset: at, data: unsafe { a.data.add(at as usize) }, arena: Some(i) }
    }

    /// Like [`Staging::cut_current`], recording [`PieceBuf::Arena`] without
    /// cloning `a.buffer`.
    fn cut_current_ref(&mut self, piece: u64) -> RawPiece {
        let i = self.current.expect("an arena with room is current");
        let a = self.arenas[i].as_mut().unwrap();
        let at = a.used;
        a.used += piece;
        a.usage.note_cut();
        // SAFETY: inside the arena's mapping (`a.len` bytes).
        RawPiece { buf: PieceBuf::Arena(i), offset: at, data: unsafe { a.data.add(at as usize) } }
    }

    /// Snapshots at most one owning `ID3D12Resource` clone per distinct used
    /// arena index. Must be called under the caller's staging lock before
    /// releasing it so no reference into `self.arenas` escapes the lock.
    pub(crate) fn snapshot_arenas(
        &self,
        indices: impl IntoIterator<Item = usize>,
    ) -> Vec<Option<ID3D12Resource>> {
        snapshot_slots(&self.arenas, indices, |a| a.buffer.clone())
    }

    /// A piece cut from arena `arena` (a [`Piece`]'s) is taken by
    /// submission `number`: the arena is used again once that one has
    /// finished. Nothing for a buffer of its own.
    pub(crate) fn taken(&mut self, arena: Option<usize>, number: u64) {
        if let Some(i) = arena {
            self.arenas[i].as_mut().unwrap().usage.note_taken(number);
        }
    }

    /// Like [`Staging::trim`], enforcing `tight_cap_bytes` under
    /// `CommitPressure::Tight` and returning `(dropped, kept_spare_bytes)`.
    pub(crate) fn trim_with_tight_budget(
        &mut self,
        finished: u64,
        now: u64,
        tight_cap_bytes: u64,
    ) -> (Vec<ID3D12Resource>, u64) {
        let pressure = crate::commit_pressure::current();
        if pressure == crate::commit_pressure::CommitPressure::Critical {
            return (self.trim_aggressive(finished, now), 0);
        }
        let small = crate::cardmem::small_card();
        let over = small && crate::cardmem::over_target();
        let limit_ms = idle_ms(small, over);
        let (arena_bytes, _) = self.sizes();
        let max_idle = max_idle_arenas_under(small, over, arena_bytes, pressure, tight_cap_bytes);
        let (released, kept_count) =
            trim_slots(&mut self.arenas, self.current, finished, now, limit_ms, max_idle, |a| &mut a.usage);
        let kept_bytes = (kept_count as u64).saturating_mul(arena_bytes);
        (released.into_iter().map(|a| a.buffer).collect(), kept_bytes)
    }

    /// Takes spare arenas no upload has used for a while. Keep the current
    /// arena ready for the next cut. The caller drops the returned buffers
    /// outside its lock.
    #[allow(dead_code)]
    pub(crate) fn trim(&mut self, finished: u64, now: u64) -> Vec<ID3D12Resource> {
        self.trim_with_tight_budget(finished, now, PRESSURE_SPARE_CAP_BYTES).0
    }

    /// Releases every reusable non-current upload arena immediately (used on
    /// `Critical` commit pressure and emergency OOM reclaim).
    pub(crate) fn trim_aggressive(&mut self, finished: u64, now: u64) -> Vec<ID3D12Resource> {
        trim_slots(&mut self.arenas, self.current, finished, now, 0, 0, |a| &mut a.usage)
            .0
            .into_iter()
            .map(|a| a.buffer)
            .collect()
    }
}

/// Upload memory a [`Staging::cut`] wants made: an arena, or a buffer of
/// its own of `len` bytes.
pub(crate) struct Want {
    len: u64,
    arena_len: u64,
    own: bool,
    name: &'static str,
    made: fn(bool, u64),
}

/// Allocates CPU-written, GPU-read staging memory.
///
/// Under Wine/Proton (`on_wine == true`) while local card memory stays within
/// the placeable budget (`within_budget() == true`, i.e. `cardmem::may_place`,
/// `<= 80%` of the active local VRAM budget), prefers a card-mapped buffer
/// (`D3D12_HEAP_TYPE_GPU_UPLOAD` / ReBAR, matching `host::scratch_buffer` and
/// `descriptor::host`) and falls back to a standard `UPLOAD` buffer when
/// unavailable or out of VRAM. In vkd3d-proton (`libs/vkd3d/memory.c`), once
/// any buffer is allocated on `GPU_UPLOAD_HEAP`, automatic `UPLOAD -> ReBAR`
/// promotion is disabled (`has_used_gpu_upload_heap = 1`) and subsequent
/// `UPLOAD` allocations lose `VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT`; requesting
/// `card_mapped_buffer` directly keeps write-only staging arenas in ReBAR VRAM
/// instead of stranding upload reads across PCIe, while the `cardmem::may_place`
/// guard keeps VRAM-constrained (e.g. 8 GiB) adapters on host `UPLOAD` memory
/// once local usage nears budget.
///
/// On native Windows (`on_wine == false`), enables card-mapped staging only
/// when `native_card_allowed()` passes (strictly native discrete Intel Arc
/// Battlemage `8086:e20b`, known non-small card, `Normal` commit pressure, and
/// valid VRAM figures within `<= 80%` budget and `!over_target`, via
/// `cardmem::may_place_native_upload`), falling back cleanly to host `UPLOAD`.
/// All other native adapters (NVIDIA, AMD, Alchemist, Intel UMA, small cards)
/// stay on the existing `UPLOAD` path unchanged.
fn allocate_staging<T>(
    on_wine: bool,
    wine_within_budget: impl FnOnce() -> bool,
    native_card_allowed: impl FnOnce() -> bool,
    try_card: impl FnOnce() -> Option<T>,
    try_upload: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let use_card = if on_wine {
        wine_within_budget()
    } else {
        native_card_allowed()
    };
    if use_card {
        try_card().or_else(try_upload)
    } else {
        try_upload()
    }
}

impl Want {
    /// Makes it on the host, with no lock of the user's held (the host's
    /// call may wait). `None` if the host made no upload buffer.
    pub(crate) fn make(self) -> Option<Made> {
        let host = host()?;
        let bytes = if self.own { self.len } else { self.arena_len };
        let (buffer, data) = allocate_staging(
            crate::host::on_wine(),
            || crate::cardmem::may_place(bytes),
            || crate::cardmem::may_place_native_upload(host, bytes),
            || host.card_mapped_buffer(crate::hostmem::Pool::Upload, bytes),
            || host.upload_buffer(crate::hostmem::Pool::Upload, bytes),
        )?;
        if !self.own {
            let name = self.name;
            crate::host::name(&buffer, || name.into());
        }
        (self.made)(!self.own, bytes);
        Some(Made { buffer, data, own: self.own, len: bytes })
    }
}

/// Upload memory made for a [`Want`], for [`Staging::cut_with`].
pub(crate) struct Made {
    buffer: ID3D12Resource,
    data: *mut u8,
    own: bool,
    len: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spare_waits_for_every_piece_and_its_last_submission() {
        let mut usage = Usage { waiting: 1, sent_in: 12, idle_since: None };
        assert!(!usage.expired(12, 0));
        assert!(!usage.expired(12, IDLE_MS));
        usage.waiting = 0;
        usage.sent_in = 14;
        assert!(!usage.expired(13, 2 * IDLE_MS));
        let idle_since = 3 * IDLE_MS;
        assert!(!usage.expired(14, idle_since));
        assert!(!usage.expired(14, idle_since + IDLE_MS - 1));
        assert!(usage.expired(14, idle_since + IDLE_MS));
    }

    #[test]
    fn spare_arena_idle_window_is_sixty_seconds() {
        assert_eq!(IDLE_MS, 60_000);
        let mut usage = Usage { waiting: 0, sent_in: 1, idle_since: None };
        assert!(!usage.expired(1, 100));
        assert!(!usage.expired(1, 100 + 59_999));
        assert!(usage.expired(1, 100 + 60_000));
    }

    #[test]
    fn small_card_staging_scales_arenas_and_tightens_idle_when_over_target() {
        assert_eq!(arena_sizes(false), (ARENA, ARENA_PIECE_MOST));
        assert_eq!(arena_sizes(true), (ARENA_SMALL_CARD, ARENA_PIECE_MOST_SMALL_CARD));
        assert_eq!(idle_ms(false, true), IDLE_MS);
        assert_eq!(idle_ms(true, false), IDLE_MS);
        assert_eq!(idle_ms(true, true), IDLE_MS_SMALL_OVER);
        let mut usage = Usage { waiting: 0, sent_in: 1, idle_since: None };
        assert!(!usage.expired_after(1, 100, IDLE_MS_SMALL_OVER));
        assert!(!usage.expired_after(1, 100 + 1_999, IDLE_MS_SMALL_OVER));
        assert!(usage.expired_after(1, 100 + 2_000, IDLE_MS_SMALL_OVER));
    }

    #[test]
    fn trim_caps_idle_arenas_pops_trailing_nones_and_shrinks_when_empty() {
        assert_eq!(max_idle_arenas(false, false), 4);
        assert_eq!(max_idle_arenas(false, true), 4);
        assert_eq!(max_idle_arenas(true, false), 4);
        assert_eq!(max_idle_arenas(true, true), 2);
        // Existing 60 s / 2 s idle thresholds remain untouched.
        assert_eq!(IDLE_MS, 60_000);
        assert_eq!(IDLE_MS_SMALL_OVER, 2_000);

        struct Dummy {
            id: usize,
            usage: Usage,
        }
        let mk = |id, idle_since| Some(Dummy { id, usage: Usage { waiting: 0, sent_in: 1, idle_since } });

        // 1 current + 6 reusable spares on B580 (cap = 4): trims 2 highest-index spares and pops trailing Nones.
        let mut slots = vec![mk(0, None), mk(1, Some(10)), mk(2, Some(20)), mk(3, Some(20)), mk(4, Some(20)), mk(5, Some(20)), mk(6, Some(20))];
        let (released, kept) = trim_slots(&mut slots, Some(0), 1, 20, IDLE_MS, max_idle_arenas(false, false), |d| &mut d.usage);
        let released: Vec<usize> = released.into_iter().map(|d| d.id).collect();
        // Oldest idle (id 1 at t=10) + highest index tie (id 6 at t=20) released; trailing None popped.
        assert_eq!(released, vec![1, 6]);
        assert_eq!(kept, 4);
        assert_eq!(slots.len(), 6);
        assert!(slots[1].is_none(), "middle None preserves live indices");
        assert!(slots[5].is_some());

        // Small card over target (cap = 2): trims 2 more spares (ids 5 and 4) and pops trailing Nones.
        let (released, kept) = trim_slots(&mut slots, Some(0), 1, 20, IDLE_MS_SMALL_OVER, max_idle_arenas(true, true), |d| &mut d.usage);
        let released: Vec<usize> = released.into_iter().map(|d| d.id).collect();
        assert_eq!(released, vec![5, 4]);
        assert_eq!(kept, 2);
        assert_eq!(slots.len(), 4);
        assert!(slots[0].is_some() && slots[1].is_none() && slots[2].is_some() && slots[3].is_some());

        // Busy spare (waiting > 0) is never trimmed even over cap.
        let mut busy_slots = vec![
            mk(0, None),
            Some(Dummy { id: 1, usage: Usage { waiting: 1, sent_in: 1, idle_since: None } }),
            mk(2, Some(10)),
            mk(3, Some(10)),
            mk(4, Some(10)),
        ];
        let (released, kept) = trim_slots(&mut busy_slots, Some(0), 1, 10, IDLE_MS, 2, |d| &mut d.usage);
        let released: Vec<usize> = released.into_iter().map(|d| d.id).collect();
        assert_eq!(released, vec![4]);
        assert_eq!(kept, 2);
        assert!(busy_slots[1].is_some());
        assert_eq!(busy_slots.len(), 4);

        // When all slots expire (no current), trailing Nones pop and capacity shrinks to 0.
        let mut all_idle = vec![mk(0, Some(0)), mk(1, Some(0))];
        let (released, kept) = trim_slots(&mut all_idle, None, 1, IDLE_MS, IDLE_MS, 4, |d| &mut d.usage);
        assert_eq!(released.len(), 2);
        assert_eq!(kept, 0);
        assert!(all_idle.is_empty());
        assert_eq!(all_idle.capacity(), 0);
    }

    #[test]
    fn allocate_staging_gates_card_mapped_on_wine_and_native_b580_with_upload_fallback() {
        // Wine within budget: prefers card-mapped without calling native gate or upload fallback.
        let mut native_called = false;
        let mut fallback_called = false;
        let got = allocate_staging(
            true,
            || true,
            || {
                native_called = true;
                false
            },
            || Some("card_mapped"),
            || {
                fallback_called = true;
                Some("upload")
            },
        );
        assert_eq!(got, Some("card_mapped"));
        assert!(!native_called, "Wine path must not query the native B580 gate");
        assert!(!fallback_called, "fallback must not run when card-mapped allocation succeeds");

        // Wine card-mapped failure -> falls back cleanly to upload.
        let got = allocate_staging(true, || true, || false, || None, || Some("upload"));
        assert_eq!(got, Some("upload"));

        let got: Option<&str> = allocate_staging(true, || true, || false, || None, || None);
        assert_eq!(got, None);

        // Over local VRAM budget under Wine: must skip card-mapped and stay on host UPLOAD.
        let mut card_called = false;
        let got = allocate_staging(
            true,
            || false,
            || true,
            || {
                card_called = true;
                Some("card_mapped")
            },
            || Some("upload"),
        );
        assert_eq!(got, Some("upload"));
        assert!(!card_called, "over-budget Wine path must not try card-mapped allocation");

        // Native Windows B580 gate passed: skips Wine budget gate, prefers card-mapped.
        let mut wine_budget_called = false;
        let mut fallback_called = false;
        let got = allocate_staging(
            false,
            || {
                wine_budget_called = true;
                true
            },
            || true,
            || Some("card_mapped"),
            || {
                fallback_called = true;
                Some("upload")
            },
        );
        assert_eq!(got, Some("card_mapped"));
        assert!(!wine_budget_called, "native Windows path must not query the Wine budget gate");
        assert!(!fallback_called, "fallback must not run when native B580 card-mapped succeeds");

        // Native Windows B580 gate passed, card_mapped_buffer returns None -> falls back to upload.
        let mut upload_called = false;
        let got = allocate_staging(
            false,
            || panic!("native path must not call wine_within_budget"),
            || true,
            || None,
            || {
                upload_called = true;
                Some("upload")
            },
        );
        assert_eq!(got, Some("upload"));
        assert!(upload_called);

        // Native Windows non-B580 / pressure / over-budget: skips card-mapped and stays on UPLOAD.
        let mut wine_budget_called = false;
        let mut card_called = false;
        let got = allocate_staging(
            false,
            || {
                wine_budget_called = true;
                true
            },
            || false,
            || {
                card_called = true;
                Some("card_mapped")
            },
            || Some("upload"),
        );
        assert_eq!(got, Some("upload"));
        assert!(!wine_budget_called, "native Windows path must not query the Wine budget gate");
        assert!(!card_called, "gated-off native path must not try card-mapped allocation");
    }

    #[test]
    fn staging_new_sized_uses_custom_arena_and_piece_limits() {
        let normal = (2 << 20, 512 << 10);
        let small = (1 << 20, 256 << 10);
        let mut staging = Staging::new_sized("custom scatter", |_, _| {}, normal, small);
        let (expected_arena, expected_piece) = staging.sizes();
        assert!(expected_arena == normal.0 || expected_arena == small.0);
        assert!(expected_piece == normal.1 || expected_piece == small.1);

        // Within piece limit -> requests an arena of `expected_arena`.
        let want_arena = staging.cut(expected_piece).err().expect("no arena yet");
        assert!(!want_arena.own);
        assert_eq!(want_arena.arena_len, expected_arena);
        assert_eq!(want_arena.len, expected_piece);

        // Above piece limit -> requests a standalone buffer (`own == true`).
        let want_own = staging.cut(expected_piece + 16).err().expect("standalone buffer");
        assert!(want_own.own);
        assert_eq!(want_own.len, expected_piece + 16);
    }

    #[test]
    fn cut_ref_from_usage_and_snapshot_arenas_dedup() {
        // 1. `cut_ref_from` requests the exact same `Want` as `cut_from` on empty Staging.
        let mut staging_ref = Staging::new("test ref", |_, _| {});
        let mut staging_owned = Staging::new("test owned", |_, _| {});
        let (_, piece_most) = staging_ref.sizes();
        let mut made_ref = None;
        let mut made_owned = None;

        let w_ref_arena = staging_ref.cut_ref_from(256, &mut made_ref).err().expect("arena want");
        let w_own_arena = staging_owned.cut_from(256, &mut made_owned).err().expect("arena want");
        assert_eq!((w_ref_arena.own, w_ref_arena.len, w_ref_arena.arena_len), (w_own_arena.own, w_own_arena.len, w_own_arena.arena_len));
        assert!(!w_ref_arena.own);

        let w_ref_big = staging_ref.cut_ref_from(piece_most + 16, &mut made_ref).err().expect("own want");
        let w_own_big = staging_owned.cut_from(piece_most + 16, &mut made_owned).err().expect("own want");
        assert_eq!((w_ref_big.own, w_ref_big.len), (w_own_big.own, w_own_big.len));
        assert!(w_ref_big.own);

        // 2. `Usage` stays non-reusable until `note_taken` is called once per cut AND `finished >= sent_in`.
        let mut usage = Usage { waiting: 0, sent_in: 5, idle_since: Some(100) };
        usage.note_cut();
        usage.note_cut();
        assert_eq!(usage.waiting, 2);
        assert_eq!(usage.idle_since, None);
        assert!(!usage.reusable(100));

        usage.note_taken(10);
        assert_eq!(usage.waiting, 1);
        assert_eq!(usage.sent_in, 10);
        assert!(!usage.reusable(10));
        assert!(!usage.reusable(100));

        usage.note_taken(12);
        assert_eq!(usage.waiting, 0);
        assert_eq!(usage.sent_in, 12);
        assert!(!usage.reusable(11), "arena must stay non-reusable while finished < sent_in");
        assert!(usage.reusable(12), "arena becomes reusable once waiting == 0 and finished >= sent_in");

        // 3. `snapshot_slots` (backing `Staging::snapshot_arenas`) sizes to `max_idx + 1`,
        // returns empty when no arena indices are present, and clones each distinct used
        // arena index at most once.
        let slots: Vec<Option<&str>> = vec![Some("a0"), None, Some("a2"), Some("a3")];
        let mut clones = 0usize;
        let empty = snapshot_slots(&slots, std::iter::empty(), |s| {
            clones += 1;
            *s
        });
        assert!(empty.is_empty());
        assert_eq!(clones, 0);

        let snap = snapshot_slots(&slots, [2, 2, 0, 2, 0], |s| {
            clones += 1;
            *s
        });
        assert_eq!(snap.len(), 3);
        assert_eq!(snap, vec![Some("a0"), None, Some("a2")]);
        assert_eq!(clones, 2, "duplicate arena indices must be snapshotted at most once");

        // 4. `PieceBuf::Arena` accessors & same_source check.
        let a0 = PieceBuf::Arena(0);
        let a0_dup = PieceBuf::Arena(0);
        let a1 = PieceBuf::Arena(1);
        assert_eq!(a0.arena_index(), Some(0));
        assert!(!a0.is_own());
        assert!(a0.same_source(&a0_dup));
        assert!(!a0.same_source(&a1));
    }

    #[test]
    #[ignore = "requires D3D12 upload buffers"]
    fn trimming_a_spare_preserves_the_indices_of_queued_uploads() {
        let mut staging = Staging::new("test upload", |_, _| {});
        let make = || Want { len: ARENA_PIECE_MOST, arena_len: ARENA, own: false, name: "test upload", made: |_, _| {} }.make().unwrap();
        let first = staging.cut_with(ARENA_PIECE_MOST, make()).ok().unwrap();
        for _ in 1..ARENA / ARENA_PIECE_MOST {
            let piece = staging.cut(ARENA_PIECE_MOST).ok().unwrap();
            staging.taken(piece.arena, 7);
        }
        let active = staging.cut_with(ARENA_PIECE_MOST, make()).ok().unwrap();
        assert_eq!(first.arena, Some(0));
        assert_eq!(active.arena, Some(1));

        assert!(staging.trim(7, IDLE_MS).is_empty());
        staging.taken(first.arena, 8);
        assert!(staging.trim(7, IDLE_MS * 2).is_empty());
        assert!(staging.trim(8, IDLE_MS * 3).is_empty());
        let released = staging.trim(8, IDLE_MS * 4);
        assert_eq!(released.as_slice(), &[first.buffer]);
        assert!(staging.arenas[0].is_none());
        staging.taken(active.arena, 9);
        let _ = staging.cut_with(ARENA_PIECE_MOST, make()).ok().unwrap();
        assert_eq!(staging.arenas.len(), 2);
        assert_eq!(staging.arenas[1].as_ref().unwrap().usage.sent_in, 9);
    }

    #[test]
    fn commit_pressure_caps_free_upload_spares_at_32_mib_without_touching_in_flight() {
        use crate::commit_pressure::CommitPressure::{Critical, Normal, Tight};

        // 12 GB B580 (16 MiB arenas): Normal keeps 4 (64 MiB), Tight caps at 2 (32 MiB), Critical = 0.
        assert_eq!(max_idle_arenas_under(false, false, ARENA, Normal, PRESSURE_SPARE_CAP_BYTES), 4);
        assert_eq!(max_idle_arenas_under(false, false, ARENA, Tight, PRESSURE_SPARE_CAP_BYTES), 2);
        assert_eq!(
            max_idle_arenas_under(false, false, ARENA, Tight, PRESSURE_SPARE_CAP_BYTES) as u64 * ARENA,
            PRESSURE_SPARE_CAP_BYTES
        );
        assert_eq!(max_idle_arenas_under(false, false, ARENA, Critical, PRESSURE_SPARE_CAP_BYTES), 0);

        // 8 GB small card (8 MiB arenas): Tight never exceeds 32 MiB; over-target stays at 2 (16 MiB).
        assert_eq!(max_idle_arenas_under(true, false, ARENA_SMALL_CARD, Tight, PRESSURE_SPARE_CAP_BYTES), 4);
        assert_eq!(
            max_idle_arenas_under(true, false, ARENA_SMALL_CARD, Tight, PRESSURE_SPARE_CAP_BYTES) as u64 * ARENA_SMALL_CARD,
            PRESSURE_SPARE_CAP_BYTES
        );
        assert_eq!(max_idle_arenas_under(true, true, ARENA_SMALL_CARD, Tight, PRESSURE_SPARE_CAP_BYTES), 2);
        assert_eq!(max_idle_arenas_under(true, false, ARENA_SMALL_CARD, Critical, PRESSURE_SPARE_CAP_BYTES), 0);

        // Exercise `trim_slots` with 5 idle spares + 1 current + 1 in-flight under Tight (cap = 2 spares).
        struct Dummy {
            id: usize,
            usage: Usage,
        }
        let mk_idle = |id: usize, since: u64| {
            Some(Dummy {
                id,
                usage: Usage { sent_in: 1, waiting: 0, idle_since: Some(since) },
            })
        };
        let mut slots = vec![
            mk_idle(0, 100), // current
            Some(Dummy { id: 1, usage: Usage { sent_in: 5, waiting: 0, idle_since: None } }), // in-flight
            mk_idle(2, 10),
            mk_idle(3, 20),
            mk_idle(4, 30),
            mk_idle(5, 40),
        ];
        let tight_cap = max_idle_arenas_under(false, false, ARENA, Tight, PRESSURE_SPARE_CAP_BYTES);
        let (released, kept) = trim_slots(&mut slots, Some(0), 2, 100, IDLE_MS, tight_cap, |d| &mut d.usage);
        let released: Vec<usize> = released.into_iter().map(|d| d.id).collect();
        // Oldest two spares (2, 3) dropped; newest two spares (4, 5) kept = 32 MiB; current + in-flight untouched.
        assert_eq!(released, vec![2, 3]);
        assert_eq!(kept, 2);
        assert!(slots[0].is_some());
        assert!(slots[1].is_some());
        assert!(slots[4].is_some());
        assert!(slots[5].is_some());
    }

    #[test]
    fn combined_staging_pools_stay_within_32_mib_under_tight_pressure() {
        use crate::commit_pressure::CommitPressure::{Critical, Normal, Tight};

        struct Dummy {
            usage: Usage,
        }
        let mk_pool = |spares: usize| -> Vec<Option<Dummy>> {
            let mut v = vec![Some(Dummy { usage: Usage { sent_in: 1, waiting: 0, idle_since: None } })]; // current
            for i in 0..spares {
                v.push(Some(Dummy {
                    usage: Usage { sent_in: 1, waiting: 0, idle_since: Some(10 + i as u64) },
                }));
            }
            v
        };

        let run_pass = |pressure, shadow_spares, heapfeed_spares, scatter_spares| -> (u64, [usize; 3]) {
            let mut shadow = mk_pool(shadow_spares);
            let mut heapfeed = mk_pool(heapfeed_spares);
            let mut scatter = mk_pool(scatter_spares);
            let pools: [(&mut Vec<Option<Dummy>>, u64); 3] = [
                (&mut shadow, 16 << 20),
                (&mut heapfeed, 16 << 20),
                (&mut scatter, 2 << 20),
            ];
            let mut tight_budget = PRESSURE_SPARE_CAP_BYTES;
            let mut total_kept_bytes = 0u64;
            let mut kept_counts = [0usize; 3];
            for (idx, (slots, arena_bytes)) in pools.into_iter().enumerate() {
                let max_idle = max_idle_arenas_under(false, false, arena_bytes, pressure, tight_budget);
                let limit_ms = if pressure == Critical { 0 } else { IDLE_MS };
                let (_, kept) = trim_slots(slots, Some(0), 2, 100, limit_ms, max_idle, |d| &mut d.usage);
                let kept_bytes = (kept as u64).saturating_mul(arena_bytes);
                tight_budget = tight_budget.saturating_sub(kept_bytes);
                total_kept_bytes += kept_bytes;
                kept_counts[idx] = kept;
            }
            (total_kept_bytes, kept_counts)
        };

        // Under Tight: shadow (3x16 MiB) + heapfeed (3x16 MiB) + scatter (4x2 MiB) -> combined <= 32 MiB.
        let (tight_total, tight_counts) = run_pass(Tight, 3, 3, 4);
        assert!(tight_total <= PRESSURE_SPARE_CAP_BYTES, "combined Tight spares must be <= 32 MiB, got {tight_total}");
        assert_eq!(tight_total, 32 << 20);
        assert_eq!(tight_counts, [2, 0, 0]);

        // Partial usage across pools: shadow (1x16 MiB) + heapfeed (0) + scatter (4x2 MiB = 8 MiB) -> 24 MiB <= 32 MiB.
        let (mixed_total, mixed_counts) = run_pass(Tight, 1, 0, 4);
        assert!(mixed_total <= PRESSURE_SPARE_CAP_BYTES);
        assert_eq!(mixed_total, 24 << 20);
        assert_eq!(mixed_counts, [1, 0, 4]);

        // Under Critical: 0 spares retained across all 3 pools.
        let (crit_total, crit_counts) = run_pass(Critical, 3, 3, 4);
        assert_eq!(crit_total, 0);
        assert_eq!(crit_counts, [0, 0, 0]);

        // Under Normal: unchanged per-pool retention (up to 4 spares each).
        let (norm_total, norm_counts) = run_pass(Normal, 3, 3, 4);
        assert_eq!(norm_counts, [3, 3, 4]);
        assert_eq!(norm_total, (3 * 16 + 3 * 16 + 4 * 2) << 20);
    }
}
