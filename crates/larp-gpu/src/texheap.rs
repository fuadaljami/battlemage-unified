//! Host textures for the textures the title places, cut from heaps that
//! stay.
//!
//! A committed texture is an allocation of the graphics kernel's on
//! Microsoft's runtime, and the title places textures by the thousand a
//! second while it streams: a capture of a drive had 171,774 of them in
//! 150 s at 0.31 ms each on the title's render thread, 72% of the time of
//! its long frames. A texture placed in a heap that
//! is there already asks the kernel for nothing.
//!
//! The heaps and their pieces are D3D12 Memory Allocator's (`d3d12ma/`,
//! built by `build.rs`), behind the functions here: heaps of [`block_bytes`]
//! bytes in two pools of the layer's, by what they may hold
//! (`d3d12ma/shim.cpp` has why the pools are the layer's and their heaps of
//! one size), and a piece taken back when the host destroys the texture
//! placed in it (the piece is the texture's private data).
//!
//! Whether a heap may be made for a texture is the budget's word
//! (`crate::cardmem::may_grow`): while the card's use with one more heap is
//! at or under the target, it may; from there a texture takes free space of
//! the heaps there are, which `crate::mips` holds free by dropping kept
//! textures. A texture that finds no room there has a heap made all the
//! same, counted: it is one the title shows. A texture larger than a heap
//! has a heap of its own, counted.
//!
//! A texture that takes 128 KiB or less at the default 64 KiB is placed
//! on 4 KiB instead where the host allows it and it then takes less
//! (`d3d12ma/shim.cpp` `on_4k`): the title streams tens of thousands of
//! textures smaller than 64 KiB, and at the default each takes that. They
//! have heaps of their own, so that their coming and going leaves the
//! larger textures' heaps whole spaces.
//! Counted with the budget's line (`crate::cardmem`).
//!
//! The layer lets a texture go only once the submissions that name
//! it have finished, so a piece is not taken again while the card may use
//! it. A piece holds what the texture before it held: the levels a
//! placement shows are uploaded before they are read
//! (`crate::texevents`).

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DESC, D3D12_RESOURCE_STATES, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};
use windows::core::{HRESULT, Interface};

unsafe extern "C" {
    fn larp_d3d12ma_create(
        device: *mut c_void,
        adapter: *mut c_void,
        block: u64,
        flags: u32,
        heaps: *mut *mut c_void,
    ) -> HRESULT;
    fn larp_d3d12ma_texture(
        heaps: *mut c_void,
        device: *mut c_void,
        desc: *const D3D12_RESOURCE_DESC,
        state: i32,
        grow: i32,
        texture: *mut *mut c_void,
        bytes: *mut u64,
        how: *mut u32,
        saved: *mut u64,
    ) -> HRESULT;
    fn larp_d3d12ma_bytes(heaps: *mut c_void, all: *mut u64, taken: *mut u64);
    fn larp_d3d12ma_empty_bytes(heaps: *mut c_void) -> u64;
    fn larp_d3d12ma_keep_empty(heaps: *mut c_void, max_bytes: u64) -> u64;
    fn larp_d3d12ma_aside_bytes(heaps: *mut c_void, all: *mut u64, taken: *mut u64);
    fn larp_d3d12ma_has_aside(heaps: *mut c_void) -> i32;
    fn larp_d3d12ma_aside_probe(
        heaps: *mut c_void,
        size: *mut u64,
        local_delta: *mut u64,
        nonlocal_delta: *mut u64,
        cpp: *mut u32,
        on_wine: *mut i32,
    ) -> i32;
    fn larp_d3d12ma_blocks(heaps: *mut c_void, count: *mut u64, bytes: *mut u64);
    // LarpCity PR #5691: heap compaction.
    fn larp_d3d12ma_where(heaps: *mut c_void, texture: *mut c_void, heap: *mut u64, taken: *mut u64, size: *mut u64);
    fn larp_d3d12ma_sparse(heaps: *mut c_void, most: u64, sparse: *mut u64, cap: u64, count: *mut u64, free: *mut u64);
    fn larp_d3d12ma_relocate(
        heaps: *mut c_void,
        device: *mut c_void,
        old: *mut c_void,
        state: i32,
        texture: *mut *mut c_void,
        bytes: *mut u64,
    ) -> HRESULT;
    fn larp_d3d12ma_move(
        heaps: *mut c_void,
        device: *mut c_void,
        old_tex: *mut c_void,
        state: i32,
        to: i32,
        texture: *mut *mut c_void,
        bytes: *mut u64,
        how: *mut u32,
    ) -> HRESULT;
}

/// Outcome of [`move_to`], separating `S_FALSE` (already in target pool) from refusal.
pub(crate) enum MoveResult {
    Moved(ID3D12Resource, u64),
    AlreadyThere,
    Refused,
}

/// Target memory placement for [`move_to`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MoveTo {
    Card = 0,
    Aside = 1,
    CardFree = 2,
}

/// `LARP_ASIDE` override mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AsideMode {
    Off,
    Auto,
    On,
}

pub(crate) fn parse_aside_mode(env: Option<&std::ffi::OsStr>) -> AsideMode {
    match env.and_then(|v| v.to_str()).map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("0") | Some("off") | Some("false") => AsideMode::Off,
        Some("1") | Some("on") | Some("true") => AsideMode::On,
        _ => AsideMode::Auto,
    }
}

/// Whether `how` represents a direct `CreateCommittedResource` on the card
/// (`how & 3 == 2`) rather than a pooled heap or L0 `ASIDE` (`how & 8 != 0`).
#[inline]
pub(crate) fn is_card_committed(how: u32) -> bool {
    (how & 3) == 2 && (how & 8) == 0
}

/// Whether `how` represents an allocation placed or committed in L0 `ASIDE`.
#[inline]
pub(crate) fn is_aside_how(how: u32) -> bool {
    (how & 8) != 0
}

/// Default heap block size on >= 10 GiB GPUs (e.g. 12 GB Arc B580).
pub(crate) const BLOCK_LARGE: u64 = 64 << 20;
/// Default heap block size on < 10 GiB GPUs (e.g. 8 GB cards).
pub(crate) const BLOCK_SMALL_CARD: u64 = 4 << 20;
const BLOCK_MIN: u64 = 2 << 20;
const BLOCK_MAX: u64 = 256 << 20;

/// Active block size populated once `allocator(host)` initializes (0 until then).
static ACTIVE_BLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Resolves the texheap block size in bytes from `small_card` and optional `LARP_TEX_BLOCK_MB`.
pub(crate) fn resolve_block_bytes(small_card: bool, env_mb: Option<&std::ffi::OsStr>) -> u64 {
    if let Some(mb) = env_mb
        .and_then(|v| v.to_str())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&mb| mb > 0)
    {
        return (mb.saturating_mul(1 << 20)).clamp(BLOCK_MIN, BLOCK_MAX);
    }
    if small_card { BLOCK_SMALL_CARD } else { BLOCK_LARGE }
}

/// Returns the active texheap block size without latching pre-init defaults.
pub(crate) fn block_bytes() -> u64 {
    let active = ACTIVE_BLOCK.load(std::sync::atomic::Ordering::Acquire);
    if active != 0 {
        return active;
    }
    resolve_block_bytes(
        crate::cardmem::small_card(),
        std::env::var_os("LARP_TEX_BLOCK_MB").as_deref(),
    )
}

const INFO_CACHE: u32 = 1;
const NARROW_SEARCH: u32 = 2;
const ASIDE_OFF: u32 = 4;
const ASIDE_ON: u32 = 8;

fn aside_flag_for(mode: AsideMode, small: bool, uma: bool) -> u32 {
    match mode {
        AsideMode::Off => ASIDE_OFF,
        AsideMode::On => ASIDE_ON,
        AsideMode::Auto => if small && !uma { 0 } else { ASIDE_OFF },
    }
}

/// The allocator and its pools (the shim's `Heaps`), kept for the run.
struct Allocator(*mut c_void);
// SAFETY: D3D12 Memory Allocator's allocator is made for use from any
// thread (its own locks).
unsafe impl Send for Allocator {}
// SAFETY: as above.
unsafe impl Sync for Allocator {}

static ALLOCATOR: OnceLock<Option<Allocator>> = OnceLock::new();

fn allocator(host: &crate::host::Host) -> Option<&'static Allocator> {
    ALLOCATOR
        .get_or_init(|| {
            let small = crate::cardmem::small_card_for_host(host);
            let uma = crate::cardmem::is_uma_adapter(host);
            let block = resolve_block_bytes(small, std::env::var_os("LARP_TEX_BLOCK_MB").as_deref());
            // SAFETY: plain queries and object creation; the allocator
            // holds the device and the adapter it is given.
            let made = unsafe {
                (|| -> windows::core::Result<Allocator> {
                    let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?
                        .EnumAdapterByLuid(host.device.GetAdapterLuid())?;
                    let mut allocator = std::ptr::null_mut();
                    // Keep INFO_CACHE everywhere; keep NARROW_SEARCH on > 10 GiB (B580 untouched)
                    // and disable it on small_card() so tight 4 MiB packing searches exhaustively.
                    let aside_mode = parse_aside_mode(std::env::var_os("LARP_ASIDE").as_deref());
                    let aside_flag = aside_flag_for(aside_mode, small, uma);
                    let flags = (if small { INFO_CACHE } else { INFO_CACHE | NARROW_SEARCH }) | aside_flag;
                    larp_d3d12ma_create(host.device.as_raw(), adapter.as_raw(), block, flags, &mut allocator).ok()?;
                    Ok(Allocator(allocator))
                })()
            };
            match made {
                Ok(allocator) => {
                    ACTIVE_BLOCK.store(block, std::sync::atomic::Ordering::Release);
                    // SAFETY: allocator is live.
                    let aside = unsafe { larp_d3d12ma_has_aside(allocator.0) } != 0;
                    let (mut p_size, mut p_local, mut p_nonlocal, mut p_cpp, mut p_wine) =
                        (0u64, 0u64, 0u64, 0u32, 0i32);
                    // SAFETY: allocator is live; out pointers are ours.
                    let probed = unsafe {
                        larp_d3d12ma_aside_probe(
                            allocator.0,
                            &mut p_size,
                            &mut p_local,
                            &mut p_nonlocal,
                            &mut p_cpp,
                            &mut p_wine,
                        )
                    } != 0;
                    if probed {
                        tracing::info!(
                            aside,
                            probe_mb = p_size >> 20,
                            local_delta_mb = p_local >> 20,
                            nonlocal_delta_mb = p_nonlocal >> 20,
                            cpu_page_property = p_cpp,
                            on_wine = p_wine != 0,
                            "placed textures: L0 ASIDE probe result (LARP_ASIDE)"
                        );
                    }
                    tracing::info!(
                        small_card = small,
                        aside,
                        "placed textures: host textures cut from D3D12 Memory Allocator's heaps of {} MB in the \
                         layer's pools, a heap made while the card's budget allows",
                        block >> 20
                    );
                    Some(allocator)
                }
                Err(e) => {
                    tracing::error!(error = %e, "placed textures: no allocator for their host textures: none is made");
                    None
                }
            }
        })
        .as_ref()
}

/// True only when D3D12MA allocator has been initialized AND succeeded.
pub(crate) fn allocator_ready() -> bool {
    matches!(ALLOCATOR.get(), Some(Some(_)))
}

/// Initializes D3D12MA allocator on demand (safe from worker threads).
pub(crate) fn ensure_allocator(host: &crate::host::Host) -> bool {
    allocator(host).is_some()
}

/// A host texture of `desc` (the host's layout) in `state`, placed in a
/// piece of a heap of the allocator's (module comment: whether one may be
/// made for it). `None`, said once, if the allocator or the host refuses
/// it.
#[track_caller]
pub(crate) fn texture(
    host: &crate::host::Host,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<(ID3D12Resource, bool)> {
    let allocator = allocator(host)?;
    let block = block_bytes();
    let may_grow = crate::cardmem::may_grow(block);
    let grow = if may_grow {
        1
    } else if crate::cardmem::small_card_for_host(host) && has_aside() {
        2
    } else {
        0
    };
    let (texture, bytes, how, saved) = match crate::cardmem::commit::retry_hresult_oom(
        &host.device,
        "placed texture",
        block,
        || {
            let mut texture = std::ptr::null_mut();
            let (mut bytes, mut how, mut saved) = (0u64, 0u32, 0u64);
            // SAFETY: the allocator and the device are live; `desc` is a whole
            // description the caller holds; the out pointers are ours.
            let made = unsafe {
                larp_d3d12ma_texture(
                    allocator.0,
                    host.device.as_raw(),
                    desc,
                    state.0,
                    grow,
                    &mut texture,
                    &mut bytes,
                    &mut how,
                    &mut saved,
                )
            };
            if made.is_ok() && !texture.is_null() {
                Ok((texture, bytes, how, saved))
            } else {
                Err(if made.is_err() {
                    made
                } else {
                    windows::Win32::Foundation::E_FAIL
                })
            }
        },
    ) {
        Ok(placed) => placed,
        Err(made) => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::error!(
                    error = %windows::core::Error::from(made),
                    "placed textures: a host texture could not be placed in a heap: none is made (said once)"
                );
            });
            return None;
        }
    };
    if how & 8 == 0 {
        match how & 3 {
            1 => crate::cardmem::add(crate::cardmem::PAST_TARGET, 1),
            2 => crate::cardmem::add(crate::cardmem::OWN_HEAP, 1),
            _ => {}
        }
    }
    crate::cardmem::add(crate::cardmem::PLACED, 1);
    if how & 4 != 0 {
        crate::cardmem::add(crate::cardmem::PLACED_SMALL, 1);
        crate::cardmem::add(crate::cardmem::PLACED_SMALL_SAVED, saved);
    }
    // SAFETY: a reference the call gave us.
    let tex = unsafe { ID3D12Resource::from_raw(texture) };
    if is_card_committed(how) {
        crate::hostmem::committed_sized(
            crate::hostmem::Pool::Streamed,
            crate::hostmem::Place::Card,
            &tex,
            bytes,
        );
    }
    crate::made::at("texture placed in a heap", bytes);
    Some((tex, is_aside_how(how)))
}

/// The bytes of the heaps on the card and, of them, those in pieces taken
/// (the allocator's own counts); `None` before the first texture. A piece
/// given back is free space of its heap, for the next texture: the heap
/// itself goes back to the system only when it is empty, so letting
/// textures go lowers the second figure and, as a rule, not the card's
/// memory in use.
pub(crate) fn bytes() -> Option<[u64; 2]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heaps, mut taken) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { larp_d3d12ma_bytes(allocator.0, &mut heaps, &mut taken) };
    Some([heaps, taken])
}

/// The bytes of the L0 `ASIDE` overflow pools and committed textures (`[heaps, taken]`).
pub(crate) fn aside_bytes() -> Option<[u64; 2]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heaps, mut taken) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { larp_d3d12ma_aside_bytes(allocator.0, &mut heaps, &mut taken) };
    Some([heaps, taken])
}

/// Whether `MEMORY_POOL_L0` `ASIDE` overflow pools passed the live probe and are ready.
pub(crate) fn has_aside() -> bool {
    let Some(Some(allocator)) = ALLOCATOR.get() else {
        return false;
    };
    // SAFETY: the allocator is live for the run.
    unsafe { larp_d3d12ma_has_aside(allocator.0) != 0 }
}

/// Moves a sampled-only texture between Card (`DEFAULT`) and L0 `ASIDE`.
pub(crate) fn move_to(
    host: &crate::host::Host,
    old: &ID3D12Resource,
    to: MoveTo,
) -> MoveResult {
    use windows::Win32::Foundation::S_FALSE;
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATE_COPY_DEST;
    let Some(Some(allocator)) = ALLOCATOR.get() else {
        return MoveResult::Refused;
    };
    let mut texture = std::ptr::null_mut();
    let (mut bytes, mut how) = (0u64, 0u32);
    // SAFETY: the allocator, device, and `old` are live; out pointers are ours.
    let hr = unsafe {
        larp_d3d12ma_move(
            allocator.0,
            host.device.as_raw(),
            old.as_raw(),
            D3D12_RESOURCE_STATE_COPY_DEST.0,
            to as i32,
            &mut texture,
            &mut bytes,
            &mut how,
        )
    };
    if hr == S_FALSE {
        return MoveResult::AlreadyThere;
    }
    if hr != HRESULT(0) || texture.is_null() {
        return MoveResult::Refused;
    }
    // SAFETY: a reference the call gave us.
    let tex = unsafe { ID3D12Resource::from_raw(texture) };
    if is_card_committed(how) {
        crate::hostmem::committed_sized(
            crate::hostmem::Pool::Streamed,
            crate::hostmem::Place::Card,
            &tex,
            bytes,
        );
    }
    debug_assert_eq!(is_aside_how(how), to == MoveTo::Aside);
    crate::made::at("texture moved between card and aside", bytes);
    MoveResult::Moved(tex, bytes)
}

/// The heap `texture` was placed in, as a number (never 0); `None` for a
/// texture with a heap of its own, or one not placed here.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn heap_of(texture: &ID3D12Resource) -> Option<u64> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heap, mut taken, mut size) = (0u64, 0u64, 0u64);
    // SAFETY: the allocator is live for the run, the texture is the caller's
    // live reference; the out pointers are ours.
    unsafe { larp_d3d12ma_where(allocator.0, texture.as_raw(), &mut heap, &mut taken, &mut size) };
    (heap != 0).then_some(heap)
}

/// The heaps of the non-target pools that hold at most `most_milli`
/// thousandths of their size and whose own pool has denser heaps with free
/// space, those that hold least first (at most `cap`), and the sum of denser
/// free bytes across pools that have at least one eligible sparse heap.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn sparse(most_milli: u64, cap: usize) -> Option<(Vec<u64>, u64)> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let mut heaps = vec![0u64; cap];
    let (mut count, mut free) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; `heaps` has room for `cap`
    // numbers; the out pointers are ours.
    unsafe { larp_d3d12ma_sparse(allocator.0, most_milli, heaps.as_mut_ptr(), cap as u64, &mut count, &mut free) };
    heaps.truncate(count as usize);
    Some((heaps, free))
}

/// A texture like `old` (its description, in the copy-destination state),
/// placed in the free space of a heap of the same pool that holds at least as
/// much as `old`'s heap: no heap is made for it. `None` where there is no such
/// room, or `old` was not placed in a non-target pool's heap. `old` is left as
/// it is: the caller copies it into the new texture and lets it go, and its
/// heap empties with the last.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn relocate(host: &crate::host::Host, old: &ID3D12Resource) -> Option<(ID3D12Resource, u64)> {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATE_COPY_DEST;
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let mut texture = std::ptr::null_mut();
    let mut bytes = 0u64;
    // SAFETY: the allocator, the device and `old` are live; the out pointers
    // are ours.
    let made = unsafe {
        larp_d3d12ma_relocate(
            allocator.0,
            host.device.as_raw(),
            old.as_raw(),
            D3D12_RESOURCE_STATE_COPY_DEST.0,
            &mut texture,
            &mut bytes,
        )
    };
    if made.is_err() || texture.is_null() {
        return None;
    }
    crate::made::at("texture moved to a fuller heap", bytes);
    // SAFETY: a reference the call gave us.
    Some((unsafe { ID3D12Resource::from_raw(texture) }, bytes))
}

/// Whether the pools' heaps hold enough free space for their textures to be
/// moved together ([`sparse`], `crate::mips` `compact`): `heaps` bytes of
/// heaps, `taken` of them in pieces. Past [`COMPACT_SLACK_BLOCKS`] heaps'
/// worth and a quarter of the heaps, the free space is stranded in heaps
/// that hold a few textures each. With the card past its target
/// (`card_over`), the quarter is not waited for.
/// (LarpCity PR #5691: heap compaction.)
pub(crate) fn compaction_wanted(heaps: u64, taken: u64, block: u64, card_over: bool) -> bool {
    let free = heaps.saturating_sub(taken);
    let min_free = if block <= (8 << 20) {
        block.saturating_mul(COMPACT_SLACK_BLOCKS).max(COMPACT_MIN_FREE_BYTES)
    } else {
        block.saturating_mul(COMPACT_SLACK_BLOCKS)
    };
    let frac_ok = if block <= (8 << 20) {
        free.saturating_mul(10) >= heaps
    } else {
        free.saturating_mul(4) >= heaps
    };
    block != 0 && free >= min_free && (card_over || frac_ok)
}

/// [`compaction_wanted`]'s free space, in heaps. (LarpCity PR #5691.)
const COMPACT_SLACK_BLOCKS: u64 = 3;
/// Minimum free-byte floor for small-block (`<= 8 MiB`) pre-target compaction.
const COMPACT_MIN_FREE_BYTES: u64 = 64 << 20;

/// The pools' heaps, their count and bytes, and the bytes of all the
/// allocator's heaps (the rest are heaps of one texture); `None` before
/// the first texture. A pass over the heaps: for a line, not a frame.
pub(crate) fn blocks() -> Option<[u64; 3]> {
    block_usage().map(|[count, pooled, all, _]| [count, pooled, all])
}

/// Total bytes currently held in completely empty blocks across all texture
/// pools; `0` before the allocator initializes.
pub(crate) fn empty_bytes() -> u64 {
    let Some(Some(allocator)) = ALLOCATOR.get() else {
        return 0;
    };
    // SAFETY: the allocator is live for the run.
    unsafe { larp_d3d12ma_empty_bytes(allocator.0) }
}

/// Releases spare empty texture-pool blocks until total empty bytes is at or
/// below `max_bytes`, returning bytes freed. Never alters block sizing.
pub(crate) fn trim_empty(max_bytes: u64) -> u64 {
    let Some(Some(allocator)) = ALLOCATOR.get() else {
        return 0;
    };
    // SAFETY: the allocator is live for the run; empty blocks are freed outside D3D12MA's lock.
    unsafe { larp_d3d12ma_keep_empty(allocator.0, max_bytes) }
}

/// Ceiling for spare empty texture heaps at commit `pressure` for a pool block
/// size `block` (preserves 64 MiB block sizing on B580):
/// - `Normal`: caller ceiling `most`
/// - `Tight`: `most.min(2 * block)` (floor: 128 MiB on B580, 8 MiB on 8 GB cards)
/// - `Critical`: `0` (release all spare empty heaps)
fn empty_ceiling(most: u64, block: u64, pressure: crate::commit_pressure::CommitPressure) -> u64 {
    use crate::commit_pressure::CommitPressure;
    match pressure {
        CommitPressure::Normal => most,
        CommitPressure::Tight => most.min(block.saturating_mul(2)),
        CommitPressure::Critical => 0,
    }
}

/// Computes safe Card VRAM headroom for promotions/returns strictly AFTER
/// subtracting `pending_promotions` and `in_flight_drains`. Never credits
/// `retired_evictions` or compaction drains (DXGI `used` already reflects freed
/// memory once heaps actually return to the OS).
pub(crate) fn effective_headroom(
    target: u64,
    used: u64,
    pending_promotions: u64,
    in_flight_drains: u64,
) -> u64 {
    let committed = used
        .saturating_add(pending_promotions)
        .saturating_add(in_flight_drains);
    target.saturating_sub(committed)
}

/// Called once a frame from `cardmem::look()` (outside `LOOK`): under commit
/// pressure trims spare empty texture heaps down to [`empty_ceiling`].
pub(crate) fn keep_empty(most: u64) {
    let pressure = crate::commit_pressure::current();
    if pressure == crate::commit_pressure::CommitPressure::Normal {
        return;
    }
    let ceiling = empty_ceiling(most, block_bytes(), pressure);
    let _ = trim_empty(ceiling);
}

/// Called immediately on a rising commit-pressure transition (`commit_pressure::note`).
pub(crate) fn trim_empty_for_pressure(pressure: crate::commit_pressure::CommitPressure) {
    if pressure == crate::commit_pressure::CommitPressure::Normal {
        return;
    }
    let block = block_bytes();
    let ceiling = empty_ceiling(u64::MAX, block, pressure);
    let _ = trim_empty(ceiling);
}

/// Same pass, including allocated bytes for compaction.
pub(crate) fn block_usage() -> Option<[u64; 4]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut count, mut pooled, mut all, mut taken) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe {
        larp_d3d12ma_blocks(allocator.0, &mut count, &mut pooled);
        larp_d3d12ma_bytes(allocator.0, &mut all, &mut taken);
    }
    Some([count, pooled, all, taken])
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::sync::Mutex;

    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_DIMENSION_TEXTURE3D,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_NONE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        D3D12_TEXTURE_LAYOUT_UNKNOWN,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_BC7_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::core::Interface;

    use super::{
        ASIDE_OFF, ASIDE_ON, AsideMode, BLOCK_LARGE, BLOCK_SMALL_CARD, INFO_CACHE, NARROW_SEARCH,
        aside_flag_for, empty_ceiling, is_card_committed, larp_d3d12ma_aside_bytes, larp_d3d12ma_bytes,
        larp_d3d12ma_create, larp_d3d12ma_has_aside, larp_d3d12ma_move, larp_d3d12ma_sparse,
        larp_d3d12ma_texture, larp_d3d12ma_where, parse_aside_mode, resolve_block_bytes,
    };

    #[test]
    fn commit_pressure_empty_ceiling_preserves_b580_floor_and_empties_on_critical() {
        use crate::commit_pressure::CommitPressure::{Critical, Normal, Tight};
        // B580 (64 MiB blocks): Normal unchanged, Tight floors at 2*64 = 128 MiB, Critical = 0.
        let b580_most = 512 << 20;
        assert_eq!(empty_ceiling(b580_most, BLOCK_LARGE, Normal), b580_most);
        assert_eq!(empty_ceiling(b580_most, BLOCK_LARGE, Tight), 2 * BLOCK_LARGE);
        assert_eq!(empty_ceiling(64 << 20, BLOCK_LARGE, Tight), 64 << 20);
        assert_eq!(empty_ceiling(b580_most, BLOCK_LARGE, Critical), 0);

        // Small card (4 MiB blocks): Tight floors at 8 MiB, Critical = 0.
        assert_eq!(empty_ceiling(32 << 20, BLOCK_SMALL_CARD, Tight), 2 * BLOCK_SMALL_CARD);
        assert_eq!(empty_ceiling(32 << 20, BLOCK_SMALL_CARD, Critical), 0);
    }

    #[test]
    fn effective_headroom_subtracts_pending_promotions_and_in_flight_drains_first() {
        const MIB: u64 = 1 << 20;
        let target = 7000 * MIB;
        let used = 6800 * MIB;
        // Raw room is 200 MiB; pending promotions (70) + in-flight drains (80) leave 50 MiB.
        assert_eq!(super::effective_headroom(target, used, 70 * MIB, 80 * MIB), 50 * MIB);
        // Saturates cleanly to 0 when pending work exceeds raw room.
        assert_eq!(super::effective_headroom(target, used, 150 * MIB, 100 * MIB), 0);
        // Overflow safety.
        assert_eq!(super::effective_headroom(target, u64::MAX, 10 * MIB, 10 * MIB), 0);
        assert_eq!(super::effective_headroom(target, used, u64::MAX, 10 * MIB), 0);
    }

    /// Serializes tests that exercise the process-global `fail_growths` hook or `growth()`.
    static SHIM_GROWTH_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[repr(C)]
    struct TestHeap {
        heap: u64,
        taken: u64,
        size: u64,
        pool: i32,
    }

    unsafe extern "C" {
        fn larp_d3d12ma_info_key_equal(a: *const D3D12_RESOURCE_DESC, b: *const D3D12_RESOURCE_DESC) -> i32;
        fn larp_d3d12ma_pool_for(target: i32, on_small: i32, size: u64, block: u64) -> i32;
        fn larp_d3d12ma_block_for_pool(block: u64, pool: i32) -> u64;
        fn larp_d3d12ma_fail_growths(count: i32);
        fn larp_d3d12ma_sparse_test(
            entries: *const TestHeap,
            n: u64,
            most: u64,
            sparse: *mut u64,
            cap: u64,
            count: *mut u64,
            free: *mut u64,
        );
    }

    #[test]
    fn aside_mode_parsing_and_card_committed_predicate() {
        use std::ffi::OsStr;
        assert_eq!(parse_aside_mode(None), AsideMode::Auto);
        assert_eq!(parse_aside_mode(Some(OsStr::new(""))), AsideMode::Auto);
        assert_eq!(parse_aside_mode(Some(OsStr::new("auto"))), AsideMode::Auto);
        assert_eq!(parse_aside_mode(Some(OsStr::new("0"))), AsideMode::Off);
        assert_eq!(parse_aside_mode(Some(OsStr::new(" OFF "))), AsideMode::Off);
        assert_eq!(parse_aside_mode(Some(OsStr::new("false"))), AsideMode::Off);
        assert_eq!(parse_aside_mode(Some(OsStr::new("1"))), AsideMode::On);
        assert_eq!(parse_aside_mode(Some(OsStr::new("On"))), AsideMode::On);
        assert_eq!(parse_aside_mode(Some(OsStr::new("true"))), AsideMode::On);

        // (how & 3) == 2 && (how & 8) == 0: only direct committed Card allocations.
        assert!(!is_card_committed(0)); // pooled card
        assert!(!is_card_committed(1)); // pooled card past target
        assert!(is_card_committed(2)); // direct committed card
        assert!(!is_card_committed(4)); // pooled 4K card
        assert!(is_card_committed(6)); // direct committed with 4K bit
        assert!(!is_card_committed(8)); // pooled L0 ASIDE
        assert!(!is_card_committed(10)); // direct committed L0 ASIDE (8 | 2)
        assert!(!is_card_committed(12)); // pooled 4K L0 ASIDE (8 | 4)
        assert!(!is_card_committed(14)); // direct committed 4K L0 ASIDE (8 | 4 | 2)
    }

    #[test]
    fn aside_flag_disables_auto_on_large_cards_and_uma_and_honors_explicit_overrides() {
        // Discrete: Auto enables aside probe only on small cards, off on large cards.
        assert_eq!(aside_flag_for(AsideMode::Auto, false, false), ASIDE_OFF);
        assert_eq!(aside_flag_for(AsideMode::Auto, true, false), 0);
        // UMA (e.g. Intel 155H / 130V / B390): Auto always defaults to ASIDE_OFF.
        assert_eq!(aside_flag_for(AsideMode::Auto, false, true), ASIDE_OFF);
        assert_eq!(aside_flag_for(AsideMode::Auto, true, true), ASIDE_OFF);
        // Explicit overrides win everywhere.
        for uma in [false, true] {
            assert_eq!(aside_flag_for(AsideMode::On, false, uma), ASIDE_ON);
            assert_eq!(aside_flag_for(AsideMode::On, true, uma), ASIDE_ON);
            assert_eq!(aside_flag_for(AsideMode::Off, false, uma), ASIDE_OFF);
            assert_eq!(aside_flag_for(AsideMode::Off, true, uma), ASIDE_OFF);
        }
    }

    #[test]
    fn resolve_block_bytes_defaults_and_clamps_env_override() {
        use std::ffi::OsStr;
        assert_eq!(resolve_block_bytes(false, None), BLOCK_LARGE);
        assert_eq!(resolve_block_bytes(true, None), BLOCK_SMALL_CARD);
        assert_eq!(resolve_block_bytes(false, Some(OsStr::new(""))), BLOCK_LARGE);
        assert_eq!(resolve_block_bytes(true, Some(OsStr::new("0"))), BLOCK_SMALL_CARD);
        assert_eq!(resolve_block_bytes(true, Some(OsStr::new("abc"))), BLOCK_SMALL_CARD);
        assert_eq!(resolve_block_bytes(false, Some(OsStr::new("1"))), 2 << 20);
        assert_eq!(resolve_block_bytes(false, Some(OsStr::new(" 8 "))), 8 << 20);
        assert_eq!(resolve_block_bytes(true, Some(OsStr::new("512"))), 256 << 20);
    }

    #[test]
    fn pool_for_routes_all_five_tiers_64mib_and_unifies_4mib() {
        const MIB: u64 = 1 << 20;
        // SAFETY: pure C helper taking scalar values.
        unsafe {
            // B580 (64 MiB): Render/depth targets always route to pool 1.
            assert_eq!(larp_d3d12ma_pool_for(1, 0, 4 << 10, BLOCK_LARGE), 1);
            assert_eq!(larp_d3d12ma_pool_for(1, 1, 64 << 10, BLOCK_LARGE), 1);
            assert_eq!(larp_d3d12ma_pool_for(1, 0, 21 * MIB, BLOCK_LARGE), 1);

            // B580 (64 MiB): 4 KiB-aligned non-RT small textures route to pool 2.
            assert_eq!(larp_d3d12ma_pool_for(0, 1, 4 << 10, BLOCK_LARGE), 2);
            assert_eq!(larp_d3d12ma_pool_for(0, 1, 64 << 10, BLOCK_LARGE), 2);
            assert_eq!(larp_d3d12ma_pool_for(0, 1, 128 << 10, BLOCK_LARGE), 2);

            // B580 (64 MiB): exact 3-tier non-RT segregation.
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 64 << 10, BLOCK_LARGE), 0);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, MIB, BLOCK_LARGE), 0);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, MIB + 1, BLOCK_LARGE), 3);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 2 * MIB, BLOCK_LARGE), 3);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 4 * MIB, BLOCK_LARGE), 3);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 4 * MIB + 1, BLOCK_LARGE), 4);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 21 * MIB, BLOCK_LARGE), 4);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, BLOCK_LARGE, BLOCK_LARGE), 4);

            // Small card (4 MiB): RT/DS stays in pool 1, 4K tiny stays in pool 2,
            // all 64K non-RT unify into pool 0.
            assert_eq!(larp_d3d12ma_pool_for(1, 0, 2 * MIB, BLOCK_SMALL_CARD), 1);
            assert_eq!(larp_d3d12ma_pool_for(0, 1, 64 << 10, BLOCK_SMALL_CARD), 2);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 64 << 10, BLOCK_SMALL_CARD), 0);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 2 * MIB, BLOCK_SMALL_CARD), 0);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 4 * MIB, BLOCK_SMALL_CARD), 0);
            assert_eq!(larp_d3d12ma_pool_for(0, 0, 8 * MIB, 8 * MIB), 0);
        }
    }

    #[test]
    fn block_for_pool_matches_64mib_and_4mib_sizes() {
        const MIB: u64 = 1 << 20;
        // SAFETY: pure C helper taking scalar values.
        let large: [u64; 5] =
            std::array::from_fn(|pool| unsafe { larp_d3d12ma_block_for_pool(BLOCK_LARGE, pool as i32) });
        assert_eq!(large, [32 * MIB, 64 * MIB, 16 * MIB, 32 * MIB, 64 * MIB]);
        let small: [u64; 5] =
            std::array::from_fn(|pool| unsafe { larp_d3d12ma_block_for_pool(BLOCK_SMALL_CARD, pool as i32) });
        assert_eq!(small, [4 * MIB, 4 * MIB, 2 * MIB, 4 * MIB, 4 * MIB]);
    }

    #[test]
    fn info_key_equal_checks_every_desc_field() {
        let base = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 1024,
            Height: 512,
            DepthOrArraySize: 1,
            MipLevels: 10,
            Format: DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let same = base;
        // SAFETY: both pointers reference initialized D3D12_RESOURCE_DESC values.
        assert_eq!(unsafe { larp_d3d12ma_info_key_equal(&base, &same) }, 1);

        let variants: [(&str, D3D12_RESOURCE_DESC); 11] = [
            ("Dimension", D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D, ..base }),
            ("Alignment", D3D12_RESOURCE_DESC { Alignment: 4096, ..base }),
            ("Width", D3D12_RESOURCE_DESC { Width: 2048, ..base }),
            ("Height", D3D12_RESOURCE_DESC { Height: 1024, ..base }),
            ("DepthOrArraySize", D3D12_RESOURCE_DESC { DepthOrArraySize: 6, ..base }),
            ("MipLevels", D3D12_RESOURCE_DESC { MipLevels: 1, ..base }),
            ("Format", D3D12_RESOURCE_DESC { Format: DXGI_FORMAT_R8G8B8A8_UNORM, ..base }),
            (
                "SampleDesc.Count",
                D3D12_RESOURCE_DESC { SampleDesc: DXGI_SAMPLE_DESC { Count: 4, Quality: 0 }, ..base },
            ),
            (
                "SampleDesc.Quality",
                D3D12_RESOURCE_DESC { SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 1 }, ..base },
            ),
            ("Layout", D3D12_RESOURCE_DESC { Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..base }),
            ("Flags", D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, ..base }),
        ];

        for (field, other) in variants {
            // SAFETY: both pointers reference initialized D3D12_RESOURCE_DESC values.
            assert_eq!(
                unsafe { larp_d3d12ma_info_key_equal(&base, &other) },
                0,
                "expected InfoKey mismatch when {field} differs"
            );
        }
    }

    // LarpCity PR #5691: heap compaction.
    #[test]
    fn compaction_waits_for_stranded_space() {
        const B: u64 = BLOCK_LARGE;
        // Full heaps, or one heap's worth free: nothing to gain.
        assert!(!super::compaction_wanted(20 * B, 20 * B, B, false));
        assert!(!super::compaction_wanted(20 * B, 19 * B, B, false));
        // 37 heaps holding 16 heaps' worth: >3 blocks free and >25% free.
        assert!(super::compaction_wanted(37 * B, 16 * B, B, false));
        // Three heaps free of forty: under a quarter.
        assert!(!super::compaction_wanted(40 * B, 37 * B, B, false));
        // Exactly a quarter and >= 3 blocks free: 12 heaps with 3 free.
        assert!(super::compaction_wanted(12 * B, 9 * B, B, false));
        // No heaps, or an allocator not made.
        assert!(!super::compaction_wanted(0, 0, B, false));
        assert!(!super::compaction_wanted(10 * B, 0, 0, false));
    }

    // LarpCity PR #5691: heap compaction.
    #[test]
    fn past_the_cards_target_the_slack_alone_decides() {
        const B: u64 = BLOCK_LARGE;
        // 31 heaps with 4 heaps' worth free: under a quarter, taken only when the card is over.
        let (heaps, taken) = (31 * B, 27 * B);
        assert!(!super::compaction_wanted(heaps, taken, B, false));
        assert!(super::compaction_wanted(heaps, taken, B, true));
        // Two heaps' worth free is below COMPACT_SLACK_BLOCKS even over target.
        assert!(!super::compaction_wanted(40 * B, 38 * B, B, true));
        assert!(!super::compaction_wanted(10 * B, 0, 0, true));
    }

    #[cfg(test)]
    mod compaction_tests {
        #[test]
        fn small_blocks_compact_earlier_before_target() {
            const B: u64 = 4 << 20;
            let heaps = 330 * B; // 1320 MiB
            assert!(!crate::texheap::compaction_wanted(heaps, heaps - (60 << 20), B, false));
            assert!(!crate::texheap::compaction_wanted(heaps, heaps - (100 << 20), B, false));
            assert!(crate::texheap::compaction_wanted(heaps, heaps - (140 << 20), B, false));
            assert!(crate::texheap::compaction_wanted(heaps, heaps - (64 << 20), B, true));
            // 64 MiB B580 blocks keep the 25% threshold.
            const B64: u64 = 64 << 20;
            assert!(!crate::texheap::compaction_wanted(40 * B64, 34 * B64, B64, false)); // 15% < 25%
            assert!(crate::texheap::compaction_wanted(40 * B64, 30 * B64, B64, false)); // 25%
        }
    }

    #[test]
    fn sparse_tracks_elsewhere_per_pool_and_skips_cross_pool_and_rt() {
        const MIB: u64 = 1 << 20;
        let _guard = SHIM_GROWTH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let run = |entries: &[TestHeap], most: u64, cap: usize| -> (Vec<u64>, u64) {
            let mut out = vec![0u64; cap];
            let (mut count, mut free) = (0u64, 0u64);
            // SAFETY: `entries` and `out` are valid slices for the duration of the FFI call.
            unsafe {
                larp_d3d12ma_fail_growths(0);
                larp_d3d12ma_sparse_test(
                    entries.as_ptr(),
                    entries.len() as u64,
                    most,
                    out.as_mut_ptr(),
                    cap as u64,
                    &mut count,
                    &mut free,
                );
            }
            out.truncate(count as usize);
            (out, free)
        };

        // Cross-pool bug regression: a sparse heap in pool 4 MUST NOT be reported when only
        // pool 0 has denser free space (`relocate` cannot cross pools).
        let cross_pool = [
            TestHeap { heap: 0x4001, taken: 8 * MIB, size: 64 * MIB, pool: 4 },
            TestHeap { heap: 0x0001, taken: 20 * MIB, size: 32 * MIB, pool: 0 },
        ];
        assert_eq!(run(&cross_pool, 500, 8), (vec![], 0));

        // Only pools with an eligible sparse heap contribute to `*free`.
        let mixed = [
            TestHeap { heap: 0x4001, taken: 8 * MIB, size: 64 * MIB, pool: 4 },
            TestHeap { heap: 0x4002, taken: 40 * MIB, size: 64 * MIB, pool: 4 }, // 24 MiB free
            TestHeap { heap: 0x0001, taken: 20 * MIB, size: 32 * MIB, pool: 0 }, // 12 MiB free, no sparse heap in pool 0
        ];
        assert_eq!(run(&mixed, 500, 8), (vec![0x4001], 24 * MIB));

        // RT/DS target heaps (pool 1) are never reported and never contribute to `*free`.
        let rt_only = [
            TestHeap { heap: 0x1001, taken: 4 * MIB, size: 64 * MIB, pool: 1 },
            TestHeap { heap: 0x1002, taken: 40 * MIB, size: 64 * MIB, pool: 1 },
        ];
        assert_eq!(run(&rt_only, 500, 8), (vec![], 0));

        // A 100%-full denser heap leaves zero free space in its pool, so sparse heaps in that
        // pool cannot relocate and are not reported.
        let full_denser = [
            TestHeap { heap: 0x0001, taken: 4 * MIB, size: 32 * MIB, pool: 0 },
            TestHeap { heap: 0x0002, taken: 32 * MIB, size: 32 * MIB, pool: 0 },
        ];
        assert_eq!(run(&full_denser, 500, 8), (vec![], 0));

        // Multiple eligible pools: least-taken heaps returned first, `cap` honoured, `*free`
        // sums `elsewhere[p]` over every pool with at least one eligible sparse heap.
        let multi = [
            TestHeap { heap: 0x3001, taken: 10 * MIB, size: 32 * MIB, pool: 3 },
            TestHeap { heap: 0x3002, taken: 20 * MIB, size: 32 * MIB, pool: 3 }, // 12 MiB free
            TestHeap { heap: 0x0001, taken: 2 * MIB, size: 32 * MIB, pool: 0 },
            TestHeap { heap: 0x0002, taken: 24 * MIB, size: 32 * MIB, pool: 0 }, // 8 MiB free
            TestHeap { heap: 0x2001, taken: 1 * MIB, size: 16 * MIB, pool: 2 }, // no denser heap in pool 2 -> dropped
        ];
        assert_eq!(run(&multi, 500, 8), (vec![0x0001, 0x3001], 20 * MIB));
        assert_eq!(run(&multi, 500, 1), (vec![0x0001], 20 * MIB));
    }

    /// The shim's counts of its heaps grow a map and a list, which throw where
    /// memory is short: the shim answers a failure and gives the allocator's
    /// piece back, and nothing is thrown across to Rust (which would end the
    /// process). Also verifies per-pool `sparse` on live WARP D3D12MA heaps.
    #[test]
    fn a_failed_growth_of_the_shims_counts_is_an_answer_and_gives_the_piece_back() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};

        let _guard = SHIM_GROWTH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: plain DXGI and D3D12 calls; the shim's on a device and
        // allocator made here, with pointers to live locals.
        unsafe {
            let Ok(adapter) = CreateDXGIFactory1::<IDXGIFactory4>().and_then(|f| f.EnumWarpAdapter::<IDXGIAdapter>()) else {
                eprintln!("no WARP adapter: skipped");
                return;
            };
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).is_err() {
                eprintln!("no WARP device: skipped");
                return;
            }
            let device = device.expect("device");
            let mut heaps = std::ptr::null_mut();
            // 16 MiB block: pool 0 uses 8 MiB blocks, pool 4 uses 16 MiB blocks.
            larp_d3d12ma_create(device.as_raw(), adapter.as_raw(), 16 << 20, INFO_CACHE | NARROW_SEARCH, &mut heaps)
                .ok()
                .expect("allocator");
            let small_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 64,
                Height: 64,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            let place = |desc: &D3D12_RESOURCE_DESC, texture: &mut *mut c_void| {
                let (mut bytes, mut how, mut saved) = (0, 0, 0);
                larp_d3d12ma_texture(
                    heaps,
                    device.as_raw(),
                    desc,
                    D3D12_RESOURCE_STATE_COMMON.0,
                    1,
                    texture,
                    &mut bytes,
                    &mut how,
                    &mut saved,
                )
            };
            let taken = || {
                let (mut all, mut taken) = (0, 0);
                larp_d3d12ma_bytes(heaps, &mut all, &mut taken);
                taken
            };

            // Both tries (on 4 KiB, then at the default alignment) fail to count their piece.
            larp_d3d12ma_fail_growths(2);
            let mut raw = std::ptr::null_mut();
            assert_eq!(place(&small_desc, &mut raw), E_OUTOFMEMORY);
            assert!(raw.is_null());
            assert_eq!(taken(), 0, "the allocator's piece is given back");

            // And the shim works on: no lock is left taken, nothing is counted twice.
            larp_d3d12ma_fail_growths(0);
            place(&small_desc, &mut raw).ok().expect("placed once memory is there");
            let texture = ID3D12Resource::from_raw(raw);
            assert!(taken() > 0);
            let (mut heap_id, mut heap_taken, mut heap_size) = (0, 0, 0);
            larp_d3d12ma_where(heaps, texture.as_raw(), &mut heap_id, &mut heap_taken, &mut heap_size);
            assert_ne!(heap_id, 0);
            assert!(heap_taken > 0);
            assert!(heap_size > 0);

            // The sparse heaps' list cannot grow: none is found, nothing is free.
            let (mut sparse, mut count, mut free) = ([0u64; 4], 7, 7);
            larp_d3d12ma_fail_growths(1);
            larp_d3d12ma_sparse(heaps, 1000, sparse.as_mut_ptr(), 4, &mut count, &mut free);
            assert_eq!((count, free), (0, 0));
            drop(texture);
            assert_eq!(taken(), 0);

            // End-to-end per-pool check on WARP: build a denser pool-0 heap (>50% of 8 MiB)
            // alongside a lone sparse pool-4 heap (<=50% of 16 MiB). Pool 4 must NOT be reported.
            let med_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 512,
                Height: 512,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            let xl_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 1024,
                Height: 1536,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            let mut held = Vec::new();
            for _ in 0..5 {
                let mut t = std::ptr::null_mut();
                place(&med_desc, &mut t).ok().expect("pool 0 texture");
                held.push(ID3D12Resource::from_raw(t));
            }
            let mut xl = std::ptr::null_mut();
            place(&xl_desc, &mut xl).ok().expect("pool 4 texture");
            held.push(ID3D12Resource::from_raw(xl));

            let (mut sparse, mut count, mut free) = ([0u64; 8], 9, 9);
            larp_d3d12ma_sparse(heaps, 500, sparse.as_mut_ptr(), 8, &mut count, &mut free);
            assert_eq!((count, free), (0, 0), "pool-4 sparse heap must not match pool-0 denser free space");

            // Oversized texture (> 16 MiB) must use direct CreateCommittedResource (`how & 3 == 2`)
            // and stay out of pooled `larp_d3d12ma_bytes`.
            let before_taken = taken();
            let huge_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 2048,
                Height: 2560,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            let (mut huge, mut huge_bytes, mut huge_how, mut huge_saved) = (std::ptr::null_mut(), 0, 0, 0);
            larp_d3d12ma_texture(
                heaps,
                device.as_raw(),
                &huge_desc,
                D3D12_RESOURCE_STATE_COMMON.0,
                1,
                &mut huge,
                &mut huge_bytes,
                &mut huge_how,
                &mut huge_saved,
            )
            .ok()
            .expect("oversized committed texture");
            assert_eq!(huge_how & 3, 2);
            assert!(huge_bytes > 16 << 20);
            assert_eq!(taken(), before_taken, "committed texture must not enter pooled stats");
            drop(ID3D12Resource::from_raw(huge));

            // ASIDE_OFF skips probe and reports 0 aside bytes; move_to rejects RT/DS/UAV
            // and returns S_FALSE when moving a Card texture to Card.
            let mut off_heaps = std::ptr::null_mut();
            larp_d3d12ma_create(
                device.as_raw(),
                adapter.as_raw(),
                4 << 20,
                INFO_CACHE | ASIDE_OFF,
                &mut off_heaps,
            )
            .ok()
            .expect("aside-off allocator");
            assert_eq!(larp_d3d12ma_has_aside(off_heaps), 0);
            let (mut aa, mut at) = (9, 9);
            larp_d3d12ma_aside_bytes(off_heaps, &mut aa, &mut at);
            assert_eq!((aa, at), (0, 0));

            let (mut mv, mut mv_bytes, mut mv_how) = (std::ptr::null_mut(), 0, 0);
            let first_card = held[0].as_raw();
            assert_eq!(
                larp_d3d12ma_move(
                    heaps,
                    device.as_raw(),
                    first_card,
                    D3D12_RESOURCE_STATE_COPY_DEST.0,
                    0,
                    &mut mv,
                    &mut mv_bytes,
                    &mut mv_how,
                ),
                windows::Win32::Foundation::S_FALSE
            );
            assert!(mv.is_null());

            let rt_desc = D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..small_desc
            };
            let mut rt_raw = std::ptr::null_mut();
            place(&rt_desc, &mut rt_raw).ok().expect("rt texture");
            let rt_tex = ID3D12Resource::from_raw(rt_raw);
            assert_eq!(
                larp_d3d12ma_move(
                    heaps,
                    device.as_raw(),
                    rt_tex.as_raw(),
                    D3D12_RESOURCE_STATE_COPY_DEST.0,
                    1,
                    &mut mv,
                    &mut mv_bytes,
                    &mut mv_how,
                ),
                windows::Win32::Foundation::E_INVALIDARG
            );
            drop(rt_tex);

            drop(held);
            assert_eq!(taken(), 0);
        }
    }
}
