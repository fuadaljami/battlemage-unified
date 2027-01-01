//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`larp run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - what can be placed in the PC's memory instead is placed there
//!   ([`may_place`], asked when a copy is made);
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), which the
//!   title then streams by its own level choice;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

pub(crate) mod commit;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's.
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The launch names a budget of the card's memory (`larp run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
}

impl Figures {
    /// What the layer aims to stay under: the budget less a sixteenth of
    /// it, at least [`MARGIN_LEAST`].
    pub(crate) fn target(&self) -> u64 {
        self.budget.saturating_sub((self.budget / 16).max(MARGIN_LEAST))
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// The least margin between the budget and the target.
const MARGIN_LEAST: u64 = 256 << 20;
/// The bounds of [`Figures::reserve`].
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1 << 30;

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The last look at the system: the frame and the time of it, what it
/// gave, whether non-local shared memory is tight, and the bytes of the
/// streamed textures' heaps then.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    non_local_tight: bool,
    heaps: u64,
}

static LOOK: Mutex<Look> = Mutex::new(Look {
    frame: 0,
    at: None,
    figures: None,
    non_local_tight: false,
    heaps: 0,
});

/// Dynamic non-local (shared system RAM) pressure telemetry from the last look.
/// Always `false` on UMA or unknown architecture; updated dynamically per look on discrete GPUs.
static NON_LOCAL_TIGHT: AtomicBool = AtomicBool::new(false);

/// Margin divisor for non-local shared memory pressure (last 1/20th of shared budget).
const NON_LOCAL_MARGIN_DIVISOR: u64 = 20;

/// Whether non-local shared memory is tight for a discrete adapter:
/// always `false` on UMA (`Some(true)`), unknown (`None`), or zero shared budget.
pub(crate) fn is_non_local_tight_for(shared_budget: u64, shared_used: u64, uma: Option<bool>) -> bool {
    uma == Some(false)
        && shared_budget != 0
        && shared_used >= shared_budget.saturating_sub(shared_budget / NON_LOCAL_MARGIN_DIVISOR)
}

/// Latest dynamic non-local shared memory pressure state (`false` on UMA or pre-init).
#[allow(dead_code)]
pub(crate) fn is_non_local_tight() -> bool {
    NON_LOCAL_TIGHT.load(Relaxed)
}

/// The card's room under the target at the last look, with the count of
/// looks it is from, in one word ([`room`]): the count in the high 32 bits,
/// the room in the low 32 in [`ROOM_UNIT`]s, [`NO_FIGURES`] where the system
/// reports none. One word, so a reader never pairs one look's count with
/// another look's room: two words, however ordered, let a reader take the
/// count of one look and the room of the next. Before a look: count 0, no
/// figures.
static ROOM_LOOK: AtomicU64 = AtomicU64::new(NO_FIGURES as u64);
/// The room's unit in [`ROOM_LOOK`]: the pager's own (it counts its use in
/// 64 KiB). A room is rounded down to it, never up past what the look gave.
const ROOM_UNIT: u64 = 64 << 10;
const NO_FIGURES: u32 = u32::MAX;

/// A look that gave `room` (`None`: no figures), published in `word` in one
/// store with the next count of looks (wrapping at 32 bits; a count is only
/// compared with another for change).
fn publish_room(word: &AtomicU64, room: Option<u64>) {
    let units = room.map_or(NO_FIGURES, |r| (r / ROOM_UNIT).min(u64::from(NO_FIGURES - 1)) as u32);
    let _ = word.fetch_update(std::sync::atomic::Ordering::Release, Relaxed, |w| {
        Some(((w >> 32).wrapping_add(1) & 0xFFFF_FFFF) << 32 | u64::from(units))
    });
}

/// The count of looks and the room (`None`: no figures) in `word`, both of
/// one look ([`publish_room`]).
fn read_room(word: &AtomicU64) -> (u64, Option<u64>) {
    let w = word.load(std::sync::atomic::Ordering::Acquire);
    let units = w as u32;
    (w >> 32, (units != NO_FIGURES).then(|| u64::from(units) * ROOM_UNIT))
}

/// The card's room under the target as of the last look ([`ROOM_LOOK`]),
/// `None` where the system reports no figures, with the count of looks it
/// is from: without a look, for a caller under a lock of the title's, which
/// a look (this module's lock, the system's figures, the heaps' count)
/// must not be taken under (`crate::pager`'s loan). The room is the card's
/// free memory under the target past everything on it now, whoever's.
pub(crate) fn room() -> (u64, Option<u64>) {
    read_room(&ROOM_LOOK)
}

/// A look at the card that gave `room` (`None`: no figures), for tests.
#[cfg(test)]
pub(crate) fn set_room(room: Option<u64>) {
    publish_room(&ROOM_LOOK, room);
}

/// The figures of this frame and the streamed textures' heaps' bytes at the
/// look that gave them; the system is asked at the first call of a frame
/// (and after [`HELD`] where none begins). `None`: the system reports none,
/// or no host is made yet (the frame line's telemetry asks too, and must
/// not make one).
fn look() -> (Option<Figures>, u64) {
    // Before the look is kept: a later caller with a host gets its own.
    let Some(host) = crate::host::host_if_initialized() else {
        return (None, 0);
    };
    let frame = crate::frame::current();
    let out = {
        let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
            return (l.figures, l.heaps);
        }
        let asked = ASKED.load(Relaxed);
        let physical = host.adapter_memory();
        let uma = match crate::host::uma_known() {
            Some(true) => Some(true),
            _ if is_uma_memory(physical, false) => Some(true),
            other => other,
        };
        let mut non_local_tight = false;
        l.figures = host.video_memory().map(|[system, used, shared_budget, shared_used]| {
            non_local_tight = is_non_local_tight_for(shared_budget, shared_used, uma);
            Figures {
                budget: if asked == 0 { system } else { system.min(asked) },
                system,
                used,
            }
        });
        l.non_local_tight = non_local_tight;
        NON_LOCAL_TIGHT.store(non_local_tight, Relaxed);
        l.heaps = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
        publish_room(&ROOM_LOOK, l.figures.map(|f| f.target().saturating_sub(f.used)));
        PLACED_SINCE.store(0, Relaxed);
        (l.frame, l.at) = (frame, Some(Instant::now()));
        add(LOOKS, 1);
        if l.figures.is_some_and(|f| f.used > f.target()) {
            add(LOOKS_OVER, 1);
        }
        (l.figures, l.heaps)
    };
    if crate::commit_pressure::current() != crate::commit_pressure::CommitPressure::Normal {
        let target = spare_bytes_for(out.0, crate::texheap::empty_bytes(), crate::texheap::block_bytes());
        crate::texheap::keep_empty(target);
    }
    out
}

/// Physical dedicated VRAM / UMA process budget threshold at or below which
/// small-card sizing applies (`<= 10 GiB`).
pub(crate) const SMALL_CARD_MAX: u64 = 10 << 30;
/// Maximum BIOS carve-out dedicated VRAM treated as Intel/system UMA (`<= 128 MiB`).
pub(crate) const UMA_CARVEOUT_MAX: u64 = 128 << 20;

/// Whether the adapter should be treated as UMA (`uma == true` or `0 < physical <= 128 MiB`).
pub(crate) fn is_uma_memory(physical: u64, uma: bool) -> bool {
    uma || (physical > 0 && physical <= UMA_CARVEOUT_MAX)
}

/// Whether `host` is a UMA adapter (confirmed `ARCHITECTURE1::UMA` or `<= 128 MiB` carve-out).
pub(crate) fn is_uma_adapter(host: &crate::host::Host) -> bool {
    is_uma_memory(host.adapter_memory(), crate::host::is_uma_if_ready())
}

/// Pure small-card classification returning `None` when pre-init/unknown so
/// callers never latch an uninitialized state:
/// - Discrete GPUs (`!uma && physical > 128 MiB`): classify strictly from
///   `physical` dedicated VRAM (`<= 10 GiB` -> `Some(true)`, `> 10 GiB` ->
///   `Some(false)`), independent of dynamic DXGI budget.
/// - UMA (`uma == true` or `0 < physical <= 128 MiB`): classify from the first
///   valid non-zero `process_budget` (`<= 10 GiB` -> `Some(true)`, `> 10 GiB`
///   -> `Some(false)`), returning `None` while budget is missing or zero.
/// - Unknown (`!uma && physical == 0`): `None` (returns `false` without latching).
pub(crate) fn classify_small_card(physical: u64, uma: bool, process_budget: Option<u64>) -> Option<bool> {
    if is_uma_memory(physical, uma) {
        let budget = process_budget.filter(|&b| b > 0)?;
        Some(budget <= SMALL_CARD_MAX)
    } else if physical > 0 {
        Some(physical <= SMALL_CARD_MAX)
    } else {
        None
    }
}

/// Latch-once small-card cell: returns `false` while unclassified without
/// freezing pre-init state, and latches the first valid classification once
/// across concurrent callers.
pub(crate) struct SmallCardLatch {
    /// `0` = unclassified, `1` = large (`false`), `2` = small (`true`).
    state: AtomicU8,
    init: Mutex<()>,
}

impl SmallCardLatch {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU8::new(0),
            init: Mutex::new(()),
        }
    }

    pub(crate) fn get(&self) -> Option<bool> {
        match self.state.load(Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    pub(crate) fn resolve_with(&self, classify: impl FnOnce() -> Option<bool>) -> bool {
        if let Some(small) = self.get() {
            return small;
        }
        let _guard = self.init.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(small) = self.get() {
            return small;
        }
        match classify() {
            Some(small) => {
                self.state.store(if small { 2 } else { 1 }, Release);
                small
            }
            None => false,
        }
    }
}

static SMALL_CARD: SmallCardLatch = SmallCardLatch::new();

/// Unified latch-once small-card classification for an initialized `Host`,
/// shared by [`small_card`] and `crate::texheap`.
pub(crate) fn small_card_for_host(host: &crate::host::Host) -> bool {
    SMALL_CARD.resolve_with(|| {
        let physical = host.adapter_memory();
        let uma = crate::host::is_uma_if_ready();
        let process_budget = if is_uma_memory(physical, uma) {
            host.video_memory().map(|[system, ..]| system)
        } else {
            None
        };
        classify_small_card(physical, uma, process_budget)
    })
}

/// Whether the host adapter classifies as a small card (`<= 10 GiB`).
/// Always returns `false` before host init or while unknown without latching,
/// then shares the single latched adapter classification across the crate.
pub(crate) fn small_card() -> bool {
    if let Some(small) = SMALL_CARD.get() {
        return small;
    }
    let Some(host) = crate::host::host_if_initialized() else {
        return false;
    };
    small_card_for_host(host)
}

/// Whether the card's current usage exceeds its soft target (`used > target`).
pub(crate) fn over_target() -> bool {
    figures().is_some_and(|f| f.used > f.target())
}

/// The most bytes of empty streamed-texture heaps the pools keep together.
#[allow(dead_code)]
pub(crate) const SPARE_MOST: u64 = 1 << 30;
/// The bytes of empty streamed-texture heaps kept together on default 64 MiB blocks.
#[allow(dead_code)]
pub(crate) const SPARE_LEAST: u64 = 2 * crate::texheap::BLOCK_LARGE;

/// Empty-heap retention target for a given `block` size:
/// - `block <= 4 MiB`: floor `2 * block` (8 MiB), cap `4 * block` (16 MiB)
/// - `block > 4 MiB` (e.g. B580 64 MiB): floor `2 * block` (128 MiB), cap `min(16 * block, 1 GiB)`
#[allow(dead_code)]
pub(crate) fn spare_bytes_for(figures: Option<Figures>, kept: u64, block: u64) -> u64 {
    let least = block.saturating_mul(2).min(SPARE_MOST);
    let mult = if block <= (4 << 20) { 4 } else { 16 };
    let most = block.saturating_mul(mult).clamp(least, SPARE_MOST);
    let room = figures.map_or(0, |f| f.target().saturating_sub(f.used.saturating_sub(kept)));
    (room / 2).clamp(least, most)
}

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// Last available sample for logging. Calling look here could refresh the
/// budget and reset the allocation counters just to produce a report.
pub(crate) fn last_figures() -> Option<Figures> {
    LOOK.try_lock().ok()?.figures
}

/// The texture detail the player asked for (`larp_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/larp` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    let levels = levels.min(MOST_TEXTURE_DROP);
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        larp_core::i18n::text("status.texture_drop_inactive").to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: the use, with
/// what those heaps grew by since the frame's look, stays at or under the
/// target. With no figures, they may.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let (Some(f), at_look) = look() else { return true };
    let grown = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps.saturating_sub(at_look));
    f.used + grown + bytes <= f.target()
}

/// Whether a copy of title memory of `bytes` may be made in the card's
/// memory instead of the PC's (`crate::shadow`): with it the use stays
/// under four fifths of the budget. Copies are made as the world loads,
/// before its textures and targets are on the card: the fifth is theirs.
/// With no figures, it may. What was allowed since the frame's look is
/// counted with the use: a load makes many copies between two looks.
pub(crate) fn may_place(bytes: u64) -> bool {
    let Some(f) = figures() else { return true };
    reserve_placement(&PLACED_SINCE, f.used, f.budget / 10 * 8, bytes)
}

fn reserve_placement(placed: &AtomicU64, used: u64, limit: u64, bytes: u64) -> bool {
    placed
        .fetch_update(Relaxed, Relaxed, |current| {
            let next = current.checked_add(bytes)?;
            (next <= limit.checked_sub(used)?).then_some(next)
        })
        .is_ok()
}

/// Pure testable gate for native discrete Battlemage (`8086:e20b`) write-only
/// `D3D12_HEAP_TYPE_GPU_UPLOAD` placement. Fails closed on any missing or
/// adverse condition:
/// - must be native discrete Xe2-HPG (`is_native_discrete_xe2_hpg == true`)
/// - must have a known non-small card classification (`small_card == Some(false)`)
/// - commit pressure must be `Normal`
/// - VRAM `figures` must be known (`Some(f)` with `f.budget > 0`), not over
///   soft target (`f.used <= f.target()`), and a single atomic reservation on
///   `placed` must satisfy `used + placed + bytes <= min(budget * 8 / 10, target)`.
fn may_place_native_upload_for(
    is_native_discrete_xe2_hpg: bool,
    small_card: Option<bool>,
    pressure: crate::commit_pressure::CommitPressure,
    figures: Option<Figures>,
    placed: &AtomicU64,
    bytes: u64,
) -> bool {
    if !is_native_discrete_xe2_hpg
        || small_card != Some(false)
        || pressure != crate::commit_pressure::CommitPressure::Normal
    {
        return false;
    }
    let Some(f) = figures else {
        return false;
    };
    let target = f.target();
    if f.budget == 0 || f.used > target {
        return false;
    }
    let limit = (f.budget / 10 * 8).min(target);
    reserve_placement(placed, f.used, limit, bytes)
}

/// Strict native discrete Battlemage (`8086:e20b`) gate for write-only
/// `D3D12_HEAP_TYPE_GPU_UPLOAD` staging and texture-event upload allocations.
///
/// Unlike [`may_place`] (used by Wine and shadow copies), this fails closed when
/// VRAM figures or small-card classification are unavailable, requires `Normal`
/// commit pressure and `!over_target`, and performs a single atomic reservation
/// on [`PLACED_SINCE`] (never double-reserving).
pub(crate) fn may_place_native_upload(host: &crate::host::Host, bytes: u64) -> bool {
    if !crate::host::is_native_discrete_xe2_hpg() {
        return false;
    }
    let _ = small_card_for_host(host);
    let small = SMALL_CARD.get();
    let pressure = crate::commit_pressure::current();
    if small != Some(false) || pressure != crate::commit_pressure::CommitPressure::Normal {
        return false;
    }
    may_place_native_upload_for(true, small, pressure, figures(), &PLACED_SINCE, bytes)
}

/// Alias pool sharing mode (`LARP_ALIAS_SHARE=0|buffers|uav|1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AliasShare {
    None,
    BuffersOnly,
    Uav,
    All,
}

/// Whether the host copies of all eligible resources in the title's alias pool
/// share memory as the title's resources share pages (`crate::poolheap`), as
/// far as is known now.
pub(crate) fn share_pool() -> bool {
    share_pool_why().is_some() && shared_mode() == AliasShare::All
}

/// Whether the host copies of 2D non-RT/DS UAV textures in the title's alias
/// pool share memory (`crate::poolheap`): `LARP_ALIAS_SHARE=uav` or `all`/`1`.
pub(crate) fn share_pool_uav() -> bool {
    share_pool_why().is_some() && matches!(shared_mode(), AliasShare::Uav | AliasShare::All)
}

/// Whether the host copies of buffers in the title's alias pool share memory
/// (`crate::poolheap`): where the pool shares in any non-`None` mode.
pub(crate) fn share_pool_buffers() -> bool {
    share_pool_why().is_some() && shared_mode() != AliasShare::None
}

fn shared_mode_for(asked: Option<AliasShare>, is_xe_hpg: bool, small_card: bool) -> AliasShare {
    asked.unwrap_or(if is_xe_hpg && small_card { AliasShare::Uav } else { AliasShare::All })
}

fn shared_mode() -> AliasShare {
    shared_mode_for(asked_mode(), crate::host::is_intel_xe_hpg(), small_card())
}

/// As [`share_pool`], with the reason.
pub(crate) fn share_pool_why() -> Option<&'static str> {
    by_card().or_else(|| BY_NEED.get().copied())
}

fn parse_bool_override(value: Option<&std::ffi::OsStr>) -> Option<bool> {
    let text = value?.to_str()?.trim();
    if text.eq_ignore_ascii_case("1")
        || text.eq_ignore_ascii_case("true")
        || text.eq_ignore_ascii_case("on")
        || text.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if text.eq_ignore_ascii_case("0")
        || text.eq_ignore_ascii_case("false")
        || text.eq_ignore_ascii_case("off")
        || text.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

fn parse_alias_share_override(value: Option<&std::ffi::OsStr>) -> Option<AliasShare> {
    const WORDS: [&str; 12] = ["1", "true", "on", "yes", "all", "uav", "buffers", "0", "false", "off", "no", "none"];
    match larp_core::switch::word_in("LARP_ALIAS_SHARE", value, &WORDS) {
        Some("1" | "true" | "on" | "yes" | "all") => Some(AliasShare::All),
        Some("uav") => Some(AliasShare::Uav),
        Some("buffers") => Some(AliasShare::BuffersOnly),
        Some("0" | "false" | "off" | "no" | "none") => Some(AliasShare::None),
        _ => None,
    }
}

fn asked_mode() -> Option<AliasShare> {
    static ASKED: std::sync::LazyLock<Option<AliasShare>> =
        std::sync::LazyLock::new(|| parse_alias_share_override(std::env::var_os("LARP_ALIAS_SHARE").as_deref()));
    *ASKED
}

fn share_asked() -> Option<bool> {
    asked_mode().map(|mode| mode != AliasShare::None)
}

fn by_card() -> Option<&'static str> {
    static DECIDED: std::sync::OnceLock<Option<&str>> = std::sync::OnceLock::new();
    if let Some(&why) = DECIDED.get() {
        return why;
    }
    let asked = share_asked();
    let uma = asked.is_none() && crate::host::is_uma_if_ready();
    let budget = if asked.is_none() && !uma { figures().map(|f| f.budget) } else { None };
    let decision = share_decision(asked, uma, budget, crate::host::on_wine())?;
    *DECIDED.get_or_init(|| {
        let said = match (decision.share, shared_mode()) {
            (false, _) | (true, AliasShare::None) => "off",
            (true, AliasShare::BuffersOnly) => "on for buffers",
            (true, AliasShare::Uav) => "on for buffers and 2D UAV textures",
            (true, AliasShare::All) => "on",
        };
        match decision.source {
            ShareSource::Override => tracing::info!(
                "alias pool: host memory sharing {said} (LARP_ALIAS_SHARE)"
            ),
            ShareSource::Uma => {
                tracing::info!("alias pool: host memory sharing {said} (UMA host); LARP_ALIAS_SHARE=0 turns it off");
            }
            ShareSource::Budget { budget, threshold } => tracing::info!(
                "alias pool: host memory sharing {said} (card budget {} MB, threshold {} MB, wine {}){}; \
                 LARP_ALIAS_SHARE=1, uav, buffers or 0 sets it",
                budget >> 20,
                threshold >> 20,
                crate::host::on_wine(),
                if !decision.share && shares_by_need(may_share_by_need(), budget, u64::MAX).is_some() {
                    format!("; a pool whose members would take over {SHARE_OVER}% of that budget still shares")
                } else {
                    String::new()
                }
            ),
        }
        decision.share.then(|| decision.source.why())
    })
}

/// Whether [`share_pool`] may still become true by what a placement of the
/// pool needs ([`share_pool_of`]): discrete NVIDIA card on native Windows
/// only (Intel B580 and AMD unaffected). Not before there are figures to go by.
pub(crate) fn may_share_by_need() -> bool {
    static NVIDIA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    may_share_by_need_on(
        share_asked(),
        figures().is_some(),
        crate::host::on_wine(),
        crate::host::host_if_initialized().is_some_and(|h| *NVIDIA.get_or_init(|| h.is_discrete_nvidia())),
    )
}

fn may_share_by_need_on(asked: Option<bool>, has_figures: bool, wine: bool, discrete_nvidia: bool) -> bool {
    asked.is_none() && has_figures && !wine && discrete_nvidia
}

/// Whether the members of a placement of the pool share memory, whose host
/// copies come to `own` bytes with memory of their own each: the reason, if
/// they do. Once one shares, every later one does.
pub(crate) fn share_pool_of(own: u64, budget: Option<u64>) -> Option<&'static str> {
    share_pool_why().or_else(|| {
        let why = shares_by_need(may_share_by_need(), budget?, own)?;
        Some(*BY_NEED.get_or_init(|| why))
    })
}

static BY_NEED: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

fn shares_by_need(by_need: bool, budget: u64, own: u64) -> Option<&'static str> {
    (by_need && budget < SHARE_BY_NEED_UNDER && own > budget / 100 * SHARE_OVER)
        .then_some("memory of their own each would take too much of the card's budget")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShareSource {
    Override,
    Uma,
    Budget { budget: u64, threshold: u64 },
}

impl ShareSource {
    fn why(self) -> &'static str {
        match self {
            ShareSource::Override => "LARP_ALIAS_SHARE",
            ShareSource::Uma => "the card's memory is the system's",
            ShareSource::Budget { threshold: SHARE_UNDER_WINE, .. } => "the card's budget is under 16 GB",
            ShareSource::Budget { .. } => "the card's budget is under 10 GB",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShareDecision {
    share: bool,
    source: ShareSource,
}

fn share_decision(asked: Option<bool>, uma: bool, budget: Option<u64>, wine: bool) -> Option<ShareDecision> {
    if let Some(share) = asked {
        return Some(ShareDecision { share, source: ShareSource::Override });
    }
    if uma {
        return Some(ShareDecision { share: true, source: ShareSource::Uma });
    }
    let budget = budget?;
    let threshold = share_under(wine);
    Some(ShareDecision { share: budget < threshold, source: ShareSource::Budget { budget, threshold } })
}

/// Explicit `LARP_PACK_COPIES=1|0` override, read once.
pub(crate) fn pack_copies_forced() -> Option<bool> {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| parse_bool_override(std::env::var_os("LARP_PACK_COPIES").as_deref()));
    *ASKED
}

/// Whether the small host copies are packed into heaps they share
/// (`crate::copyheaps`): on an AMD card whose budget is under
/// [`COPY_PACK_UNDER`], on native Windows ([`packs_on`]), where a committed
/// buffer of 64 KiB takes 256 KiB. Packing saves memory and nothing else, so
/// other cards make each copy committed. `LARP_PACK_COPIES=1` or `0` says it
/// for the run, whatever the card.
pub(crate) fn pack_copies() -> bool {
    // By the first figures there are, and then for the run, as
    // [`share_pool`].
    static BY_CARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    pack_copies_forced().unwrap_or_else(|| match BY_CARD.get() {
        Some(&pack) => pack,
        None => figures().is_some_and(|f| {
            *BY_CARD.get_or_init(|| {
                packs_on(
                    crate::host::host_if_initialized().is_some_and(|h| h.is_amd()),
                    crate::host::is_intel() && small_card(),
                    crate::host::on_wine(),
                    f.budget,
                )
            })
        }),
    })
}

/// Whether 256 KiB `copyheaps` packing should take priority over 16 MiB
/// `ownedslab` slabs: true when forced (`LARP_PACK_COPIES=1`), on constrained
/// native Windows AMD cards (`< 10 GiB` budget, where 16 MiB slabs fragment
/// scarce VRAM), or when `ownedslab` lacks D3D12 Tight Alignment (always true
/// here, so native Windows AMD `< 17 GiB` packs `<= 192 KiB` copies in 256 KiB
/// heaps first; Intel B580, NVIDIA, Wine, and AMD `>= 17 GiB` are unaffected).
pub(crate) fn prefer_copyheaps_first() -> bool {
    prefer_copyheaps_first_for(pack_copies_forced(), pack_copies(), figures().map(|f| f.budget), false)
}

fn prefer_copyheaps_first_for(forced: Option<bool>, packed: bool, budget: Option<u64>, tight_align: bool) -> bool {
    if forced == Some(true) {
        return true;
    }
    if !packed {
        return false;
    }
    let tight_budget = budget.is_some_and(|b| b < SHARE_UNDER);
    tight_budget || !tight_align
}

/// [`pack_copies`]' rule by the card: an AMD card's with a budget under
/// [`COPY_PACK_UNDER`], or a physical `< 10 GiB` Intel card (`intel_small`),
/// on Windows' own driver. Under Wine the calls go to vkd3d-proton, whose small
/// committed buffers were not measured, so there each copy stays committed
/// (`LARP_PACK_COPIES=1` still packs them).
fn packs_on(amd: bool, intel_small: bool, wine: bool, budget: u64) -> bool {
    !wine && ((amd && budget < COPY_PACK_UNDER) || intel_small)
}

/// The budget under which the alias pool's host copies share memory natively
/// ([`share_pool`]): kept at 10 GiB so 12–16 GB Intel/AMD GPUs avoid Tier-2
/// aliasing hazards.
const SHARE_UNDER: u64 = 10 << 30;
/// Under Wine/Proton, cards up to 16 GB share by budget.
const SHARE_UNDER_WINE: u64 = 16 << 30;
/// Percentage of the budget past which a 12–16 GB discrete NVIDIA card on
/// native Windows shares the alias pool by need ([`shares_by_need`]).
const SHARE_OVER: u64 = 25;
/// Upper budget bound for share-by-need: stops at 16 GiB so 20–24 GB cards
/// keep dedicated memory per target.
const SHARE_BY_NEED_UNDER: u64 = 16 << 30;
/// The budget under which small host copies pack into shared 256 KiB heaps on
/// native Windows AMD cards (`crate::copyheaps`, [`pack_copies`]): covers
/// 8–16 GB AMD GPUs (whose DXGI budget sits under 17 GiB) to eliminate AMD's
/// 256 KiB minimum committed allocation bloat.
const COPY_PACK_UNDER: u64 = 17 << 30;

fn share_under(wine: bool) -> u64 {
    if wine { SHARE_UNDER_WINE } else { SHARE_UNDER }
}

/// The bytes [`may_place`] allowed since the last look at the system.
static PLACED_SINCE: AtomicU64 = AtomicU64::new(0);

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed on 4 KiB, and the bytes
/// that took less than the default alignment would have
/// (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all]| {
        let taken = crate::texheap::bytes().map_or(0, |[_, taken]| taken.saturating_sub(all.saturating_sub(pooled)));
        let [moved, moved_bytes, dropped, no_room] = crate::mips::compacted();
        format!(
            "; the streamed textures' heaps: {blocks} blocks ({} MB pooled, {} MB of them taken), {} MB in heaps of one \
             texture; compacted since the start: {moved} textures moved ({} MB), {dropped} kept ones dropped from \
             sparse heaps, {no_room} moves with no room",
            mb(pooled),
            mb(taken),
            mb(all.saturating_sub(pooled)),
            mb(moved_bytes)
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} on 4 KiB, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        if f.budget < f.system { " (--card-budget)" } else { "" },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    ) + &commit::summary_line()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::*;

    #[test]
    fn a_look_is_read_with_its_own_room() {
        let word = AtomicU64::new(NO_FIGURES as u64);
        assert_eq!(read_room(&word), (0, None));
        publish_room(&word, Some(300 << 20));
        assert_eq!(read_room(&word), (1, Some(300 << 20)));
        // Rounded down to the pager's 64 KiB, never up past what was seen.
        publish_room(&word, Some((1 << 20) + 1));
        assert_eq!(read_room(&word), (2, Some(1 << 20)));
        publish_room(&word, None);
        assert_eq!(read_room(&word), (3, None));
        // More room than the word holds: the most it holds, still a room.
        publish_room(&word, Some(u64::MAX));
        assert_eq!(read_room(&word), (4, Some(u64::from(NO_FIGURES - 1) * ROOM_UNIT)));
        // The count wraps at 32 bits.
        word.store((0xFFFF_FFFF << 32) | u64::from(NO_FIGURES), Relaxed);
        publish_room(&word, Some(ROOM_UNIT));
        assert_eq!(read_room(&word), (0, Some(ROOM_UNIT)));
    }

    /// The room of the look with `count`, for the race test: a function of
    /// the count, so a read that pairs one look's count with another's room
    /// shows.
    fn room_of(count: u64) -> u64 {
        (count % 4093 + 1) * ROOM_UNIT
    }

    /// Review on #2203: a reader must never take one look's count with
    /// another look's room. A writer publishes looks whose room is a
    /// function of their count while readers on other threads check every
    /// read against it; one word leaves no state between a look's room and
    /// its count for a reader to fall into.
    #[test]
    fn a_reader_never_pairs_one_looks_count_with_anothers_room() {
        static WORD: AtomicU64 = AtomicU64::new(NO_FIGURES as u64);
        static READING: AtomicUsize = AtomicUsize::new(0);
        static DONE: AtomicBool = AtomicBool::new(false);
        let readers: Vec<_> = (0..3)
            .map(|_| {
                std::thread::spawn(|| {
                    let (mut reads, mut last) = (0u64, 0u64);
                    loop {
                        let (count, room) = read_room(&WORD);
                        reads += 1;
                        if reads == 1 {
                            READING.fetch_add(1, Relaxed);
                        }
                        if count == 0 {
                            assert_eq!(room, None, "before the first look");
                        } else {
                            assert_eq!(room, Some(room_of(count)), "look {count} read with another look's room");
                        }
                        assert!(count >= last, "a look read before one already read");
                        last = count;
                        if DONE.load(Relaxed) {
                            break reads;
                        }
                    }
                })
            })
            .collect();
        // The looks start once every reader has read: on a loaded machine the
        // writer could otherwise publish them all before any reader ran.
        while READING.load(Relaxed) < readers.len() {
            std::thread::yield_now();
        }
        for count in 1..=200_000 {
            publish_room(&WORD, Some(room_of(count)));
        }
        DONE.store(true, Relaxed);
        let reads: u64 = readers.into_iter().map(|r| r.join().expect("a reader held")).sum();
        assert!(reads > 0);
        assert_eq!(read_room(&WORD), (200_000, Some(room_of(200_000))));
    }

    #[test]
    fn copies_are_packed_only_on_an_amd_card_under_17_gib() {
        let gb = |n: u64| n << 30;
        // 8–16 GB native Windows AMD cards: packed.
        assert!(packs_on(true, false, false, gb(6) + (512 << 20)));
        assert!(packs_on(true, false, false, gb(10) - 1));
        assert!(packs_on(true, false, false, gb(15)));
        assert!(packs_on(true, false, false, COPY_PACK_UNDER - 1));
        // Small (<10 GiB) native Windows Intel cards: packed.
        assert!(packs_on(false, true, false, gb(8)));
        // >= 17 GiB AMD cards, 12 GB Intel B580 (intel_small=false), and NVIDIA: unshared/unpacked.
        assert!(!packs_on(true, false, false, COPY_PACK_UNDER));
        assert!(!packs_on(true, false, false, gb(24)));
        assert!(!packs_on(false, false, false, gb(6)));
        assert!(!packs_on(false, false, false, gb(12)));
        assert!(!packs_on(false, false, false, gb(15)));
        assert!(!packs_on(false, false, false, gb(23)));
    }

    #[test]
    fn copies_are_not_packed_by_default_under_wine() {
        let gb = |n: u64| n << 30;
        // The same AMD and small Intel cards under vkd3d-proton: not measured there, so
        // as before.
        assert!(!packs_on(true, false, true, gb(6) + (512 << 20)));
        assert!(!packs_on(true, false, true, gb(15)));
        assert!(!packs_on(false, true, true, gb(8)));
        assert!(!packs_on(false, false, true, gb(6)));
    }

    #[test]
    fn small_card_uses_physical_vram_at_or_below_10_gib_and_scales_spare_bytes() {
        let mb = |n: u64| n << 20;
        let gb = |n: u64| n << 30;
        // Unknown / pre-init does not classify (returns None -> false without latching).
        assert_eq!(classify_small_card(0, false, None), None);
        assert_eq!(classify_small_card(0, false, Some(gb(8))), None);
        // Discrete GPUs: 0 / 9 / 10 / 12 GiB boundary (<= 10 GiB -> true, > 10 GiB -> false).
        assert_eq!(classify_small_card(gb(8), false, None), Some(true));
        assert_eq!(classify_small_card(gb(9), false, Some(gb(16))), Some(true));
        assert_eq!(classify_small_card(gb(10), false, Some(gb(16))), Some(true));
        assert_eq!(classify_small_card(gb(10) + 1, false, Some(gb(6))), Some(false));
        assert_eq!(classify_small_card(gb(12), false, Some(gb(6))), Some(false)); // B580 stays large under falling budget
        assert_eq!(classify_small_card(gb(16), false, Some(gb(7))), Some(false));

        // UMA (uma == true or 0 < physical <= 128 MiB): classifies from first valid DXGI budget.
        assert_eq!(classify_small_card(mb(128), true, None), None);
        assert_eq!(classify_small_card(mb(128), true, Some(0)), None);
        assert_eq!(classify_small_card(mb(128), true, Some(gb(9))), Some(true));
        assert_eq!(classify_small_card(mb(128), true, Some(gb(10))), Some(true));
        assert_eq!(classify_small_card(mb(128), true, Some(gb(12))), Some(false));
        assert_eq!(classify_small_card(mb(128), true, Some(20_685 << 20)), Some(false)); // 32 GB B390 (~20.2 GiB)
        assert_eq!(classify_small_card(mb(128), false, Some(20_685 << 20)), Some(false)); // 128 MiB carve-out fallback
        assert_eq!(classify_small_card(mb(128), false, Some(gb(8))), Some(true)); // 16 GB UMA carve-out
        assert_eq!(classify_small_card(0, true, Some(gb(8))), Some(true));

        let figs = |budget, used| Some(Figures { budget, system: budget, used });
        let over_8g = figs(gb(8), gb(8));
        let room_8g = figs(gb(8), gb(6));
        assert_eq!(spare_bytes_for(over_8g, 0, mb(4)), mb(8));
        assert_eq!(spare_bytes_for(room_8g, 0, mb(4)), mb(16));
        assert_eq!(spare_bytes_for(None, 0, mb(4)), mb(8));
        // B580 64 MiB block remains untouched (128 MiB floor, 1 GiB cap).
        assert_eq!(spare_bytes_for(over_8g, 0, mb(64)), mb(128));
        assert_eq!(spare_bytes_for(figs(gb(12), gb(6)), 0, mb(64)), mb(1024));
    }

    #[test]
    fn small_card_latch_does_not_freeze_pre_init_and_handles_moving_budgets_and_concurrency() {
        let mb = |n: u64| n << 20;
        let gb = |n: u64| n << 30;

        // 1. Pre-init / unknown returns false WITHOUT latching, then latches first valid UMA budget.
        let b390 = SmallCardLatch::new();
        assert!(!b390.resolve_with(|| classify_small_card(0, false, None)));
        assert_eq!(b390.get(), None);
        assert!(!b390.resolve_with(|| classify_small_card(mb(128), true, Some(0))));
        assert_eq!(b390.get(), None);
        // First valid 32 GB B390 budget (~20.2 GiB) latches false; later dip to 7 GiB cannot flip it!
        assert!(!b390.resolve_with(|| classify_small_card(mb(128), true, Some(20_685 << 20))));
        assert_eq!(b390.get(), Some(false));
        assert!(!b390.resolve_with(|| classify_small_card(mb(128), true, Some(gb(7)))));
        assert_eq!(crate::texheap::resolve_block_bytes(b390.get().unwrap(), None), crate::texheap::BLOCK_LARGE);

        // 2. 16 GB UMA (155H / 130V) latches true on first valid ~8 GiB budget; later bump cannot flip it!
        let uma16 = SmallCardLatch::new();
        assert!(!uma16.resolve_with(|| classify_small_card(mb(128), true, None)));
        assert_eq!(uma16.get(), None);
        assert!(uma16.resolve_with(|| classify_small_card(mb(128), true, Some(gb(8)))));
        assert_eq!(uma16.get(), Some(true));
        assert!(uma16.resolve_with(|| classify_small_card(mb(128), true, Some(gb(16)))));
        assert_eq!(crate::texheap::resolve_block_bytes(uma16.get().unwrap(), None), crate::texheap::BLOCK_SMALL_CARD);

        // 3. Discrete 12 GB Arc B580 stays false & 64 MiB even under falling DXGI budget.
        let b580 = SmallCardLatch::new();
        assert!(!b580.resolve_with(|| classify_small_card(gb(12), false, Some(gb(6)))));
        assert_eq!(b580.get(), Some(false));
        assert_eq!(crate::texheap::resolve_block_bytes(b580.get().unwrap(), None), crate::texheap::BLOCK_LARGE);

        // 4. Concurrent initialization: 8 racing threads evaluate classify exactly once and agree.
        let concurrent = SmallCardLatch::new();
        let calls = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(8);
        let results: Vec<bool> = std::thread::scope(|s| {
            let concurrent = &concurrent;
            let calls = &calls;
            let barrier = &barrier;
            let workers: Vec<_> = (0..8)
                .map(|idx| {
                    let budget = if idx % 2 == 0 { gb(20) } else { gb(8) };
                    s.spawn(move || {
                        barrier.wait();
                        concurrent.resolve_with(|| {
                            calls.fetch_add(1, Relaxed);
                            classify_small_card(mb(128), true, Some(budget))
                        })
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        assert_eq!(calls.load(Relaxed), 1);
        let latched = concurrent.get().expect("first concurrent caller must latch");
        assert!(results.iter().all(|&r| r == latched));
    }

    #[test]
    fn non_local_tight_is_dynamic_on_discrete_and_always_false_on_uma() {
        let mb = |n: u64| n << 20;
        // Discrete GPU: dynamic threshold at 95% (last 1/20th) of shared budget.
        assert!(is_non_local_tight_for(mb(1000), mb(950), Some(false)));
        assert!(!is_non_local_tight_for(mb(1000), mb(950) - 1, Some(false)));
        assert!(!is_non_local_tight_for(0, u64::MAX, Some(false)));
        // UMA and unknown: always false regardless of shared usage.
        assert!(!is_non_local_tight_for(mb(1000), mb(1000), Some(true)));
        assert!(!is_non_local_tight_for(mb(1000), mb(1200), Some(true)));
        assert!(!is_non_local_tight_for(mb(1000), mb(1000), None));
    }

    #[test]
    fn prefer_copyheaps_first_gates_on_forced_pack_and_budget() {
        let gb = |n: u64| n << 30;
        // Forced on overrides everything; unpacked (Intel/NV/Wine/AMD >= 17 GiB) stays false.
        assert!(prefer_copyheaps_first_for(Some(true), false, Some(gb(24)), true));
        assert!(!prefer_copyheaps_first_for(None, false, Some(gb(8)), false));
        assert!(!prefer_copyheaps_first_for(Some(false), false, Some(gb(8)), false));
        // Packed native Windows AMD: constrained (< 10 GiB) or non-tight-aligned prefers copyheaps.
        assert!(prefer_copyheaps_first_for(None, true, Some(gb(8)), true));
        assert!(prefer_copyheaps_first_for(None, true, Some(gb(15)), false));
        assert!(!prefer_copyheaps_first_for(None, true, Some(gb(15)), true));
    }

    #[test]
    fn share_by_need_gates_on_discrete_native_windows_nvidia_only() {
        // Discrete native Windows NVIDIA without override and with figures: eligible.
        assert!(may_share_by_need_on(None, true, false, true));
        // Intel B580 and AMD (discrete_nvidia == false): never share by need.
        assert!(!may_share_by_need_on(None, true, false, false));
        // Wine, missing figures, or explicit LARP_ALIAS_SHARE override: never share by need.
        assert!(!may_share_by_need_on(None, true, true, true));
        assert!(!may_share_by_need_on(None, false, false, true));
        assert!(!may_share_by_need_on(Some(false), true, false, true));
        assert!(!may_share_by_need_on(Some(true), true, false, true));
    }

    #[test]
    fn a_larger_card_shares_its_pool_only_where_the_pool_takes_much_of_it() {
        let mb = |n: u64| n << 20;
        assert!(shares_by_need(true, mb(11323), mb(5500)).is_some());
        assert!(shares_by_need(true, mb(11323), mb(3400)).is_some());
        assert!(shares_by_need(true, mb(12200), mb(3400)).is_some());
        assert!(shares_by_need(true, mb(11323), mb(1800)).is_none());
        assert!(shares_by_need(true, mb(23400), mb(5855)).is_none());
        assert!(shares_by_need(true, mb(23500), mb(5855)).is_none());
        assert!(shares_by_need(true, mb(15200), mb(5855)).is_some());
        assert!(shares_by_need(true, mb(16383), mb(5855)).is_some());
        assert!(shares_by_need(true, mb(16384), mb(5855)).is_none());
        assert!(shares_by_need(true, mb(16384), u64::MAX).is_none());
        assert!(shares_by_need(false, mb(11323), mb(5500)).is_none());
        assert!(shares_by_need(false, mb(15500), mb(15000)).is_none());
    }

    #[test]
    fn a_sharing_decision_gives_its_reason_in_words() {
        let gib = |n: u64| n << 30;
        let why = |asked, uma, budget, wine| {
            share_decision(asked, uma, budget, wine).filter(|d| d.share).map(|d| d.source.why())
        };
        assert_eq!(why(Some(true), false, None, false), Some("LARP_ALIAS_SHARE"));
        assert_eq!(why(None, true, None, false), Some("the card's memory is the system's"));
        assert_eq!(why(None, false, Some(gib(8)), false), Some("the card's budget is under 10 GB"));
        assert_eq!(why(None, false, Some(gib(12)), true), Some("the card's budget is under 16 GB"));
        assert_eq!(why(None, false, Some(gib(12)), false), None);
        assert_eq!(why(Some(false), true, Some(gib(8)), true), None);
    }

    #[test]
    fn alias_share_uav_defaults_only_to_small_card_alchemist() {
        use std::ffi::OsStr;
        assert_eq!(parse_alias_share_override(Some(OsStr::new("uav"))), Some(AliasShare::Uav));
        assert_eq!(parse_alias_share_override(Some(OsStr::new(" UAV "))), Some(AliasShare::Uav));
        assert_eq!(parse_alias_share_override(Some(OsStr::new("buffers"))), Some(AliasShare::BuffersOnly));
        assert_eq!(parse_alias_share_override(Some(OsStr::new("all"))), Some(AliasShare::All));
        assert_eq!(parse_alias_share_override(Some(OsStr::new("none"))), Some(AliasShare::None));
        assert_eq!(parse_alias_share_override(Some(OsStr::new("invalid"))), None);
        assert_eq!(shared_mode_for(None, true, true), AliasShare::Uav);
        assert_eq!(shared_mode_for(None, true, false), AliasShare::All);
        assert_eq!(shared_mode_for(None, false, true), AliasShare::All);
        assert_eq!(shared_mode_for(None, false, false), AliasShare::All);
        assert_eq!(shared_mode_for(Some(AliasShare::BuffersOnly), true, true), AliasShare::BuffersOnly);
        assert_eq!(shared_mode_for(Some(AliasShare::Uav), false, false), AliasShare::Uav);
    }

    #[test]
    fn only_one_racing_request_can_take_the_last_bytes() {
        let placed = AtomicU64::new(0);
        let barrier = std::sync::Barrier::new(8);
        let winners = std::thread::scope(|s| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        reserve_placement(&placed, 16, 24, 8)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| usize::from(w.join().unwrap()))
                .sum::<usize>()
        });
        assert_eq!(winners, 1);
        assert_eq!(placed.load(Relaxed), 8);
        assert!(!reserve_placement(&placed, 25, 24, 0));
        assert!(!reserve_placement(&placed, 0, u64::MAX, u64::MAX));
        assert_eq!(placed.load(Relaxed), 8);
    }

    #[test]
    fn may_place_native_upload_strict_gate_matrix() {
        use crate::commit_pressure::CommitPressure::{Critical, Normal, Tight};
        use crate::host::{AMD, INTEL, native_discrete_xe2_hpg_for};

        let gib = |n: u64| n << 30;
        let mib = |n: u64| n << 20;
        let b580 = native_discrete_xe2_hpg_for(true, INTEL, 0xe20b, Some(false));
        assert!(b580);

        // 12 GiB B580 figures: budget = 10 GiB -> 80% = 8 GiB, target = 9.375 GiB.
        let healthy = Figures { budget: gib(10), system: gib(10), used: gib(4) };
        let placed = AtomicU64::new(0);
        // Valid native B580 + known non-small + Normal + within 80% & !over_target -> true,
        // reserving `bytes` atomically once.
        assert!(may_place_native_upload_for(b580, Some(false), Normal, Some(healthy), &placed, mib(16)));
        assert_eq!(placed.load(Relaxed), mib(16));

        // Exact 80% ceiling succeeds; +1 byte past 80% fails without changing `placed`.
        let placed_edge = AtomicU64::new(0);
        let room_to_80 = gib(10) / 10 * 8 - gib(4);
        assert!(may_place_native_upload_for(
            b580,
            Some(false),
            Normal,
            Some(healthy),
            &placed_edge,
            room_to_80
        ));
        assert_eq!(placed_edge.load(Relaxed), room_to_80);
        assert!(!may_place_native_upload_for(b580, Some(false), Normal, Some(healthy), &placed_edge, 1));
        assert_eq!(placed_edge.load(Relaxed), room_to_80);

        // Fails closed on missing figures (`None`) and zero budget.
        let placed_none = AtomicU64::new(0);
        assert!(!may_place_native_upload_for(b580, Some(false), Normal, None, &placed_none, mib(16)));
        assert!(!may_place_native_upload_for(
            b580,
            Some(false),
            Normal,
            Some(Figures { budget: 0, system: 0, used: 0 }),
            &placed_none,
            0
        ));
        assert_eq!(placed_none.load(Relaxed), 0);

        // Fails closed on `over_target` (`used > target`) and projected target overflow.
        let over_target = Figures { budget: gib(10), system: gib(10), used: healthy.target() + 1 };
        assert!(!may_place_native_upload_for(b580, Some(false), Normal, Some(over_target), &placed_none, mib(16)));
        // Tight synthetic budget (512 MiB) where target (256 MiB) < 80% (409.6 MiB).
        let tight_target = Figures { budget: mib(512), system: mib(512), used: mib(250) };
        assert!(!may_place_native_upload_for(b580, Some(false), Normal, Some(tight_target), &placed_none, mib(16)));

        // Fails closed on `> 80%` budget even when `used <= target`.
        let over_80 = Figures { budget: gib(10), system: gib(10), used: gib(8) + 1 };
        assert!(over_80.used <= over_80.target());
        assert!(!may_place_native_upload_for(b580, Some(false), Normal, Some(over_80), &placed_none, mib(16)));

        // Fails closed on Tight / Critical commit pressure.
        assert!(!may_place_native_upload_for(b580, Some(false), Tight, Some(healthy), &placed_none, mib(16)));
        assert!(!may_place_native_upload_for(b580, Some(false), Critical, Some(healthy), &placed_none, mib(16)));

        // Fails closed on small card (`Some(true)`) and pre-init unknown small card (`None`).
        assert!(!may_place_native_upload_for(b580, Some(true), Normal, Some(healthy), &placed_none, mib(16)));
        assert!(!may_place_native_upload_for(b580, None, Normal, Some(healthy), &placed_none, mib(16)));

        // Fails closed on non-B580 adapters: Alchemist, Intel UMA, Wine, NVIDIA, AMD, unknown UMA.
        let rejected_adapters = [
            native_discrete_xe2_hpg_for(true, INTEL, 0x56a0, Some(false)),  // Alchemist A770
            native_discrete_xe2_hpg_for(true, INTEL, 0x7d55, Some(true)),   // Meteor Lake UMA
            native_discrete_xe2_hpg_for(true, INTEL, 0x64a0, Some(true)),   // Lunar Lake 130V UMA
            native_discrete_xe2_hpg_for(true, INTEL, 0xb080, Some(true)),   // Panther Lake B390 UMA
            native_discrete_xe2_hpg_for(true, INTEL, 0xe20b, Some(true)),   // UMA flag true
            native_discrete_xe2_hpg_for(true, INTEL, 0xe20b, None),         // Pre-init UMA unknown
            native_discrete_xe2_hpg_for(false, INTEL, 0xe20b, Some(false)), // Wine/Proton
            native_discrete_xe2_hpg_for(false, 0x10de, 0x2805, Some(false)),// NVIDIA
            native_discrete_xe2_hpg_for(false, AMD, 0x744c, Some(false)),   // AMD
        ];
        for allowed in rejected_adapters {
            assert!(!allowed);
            assert!(!may_place_native_upload_for(allowed, Some(false), Normal, Some(healthy), &placed_none, mib(16)));
        }
        assert_eq!(placed_none.load(Relaxed), 0);
    }
}
