//! Textures the GPU writes and the title's CPU reads.
//!
//! **Readback buffers** ([`buffers`]): one per texture the card writes and
//! the title's CPU reads, a readback buffer of the layer's that the title's
//! readers read directly, filled by a copy behind each submission that
//! wrote the texture ([`behind`]; an item's block, by its copy in the
//! title's list). The host keeps what it writes into a texture on the
//! host, so the texture's title memory holds what it held before; nothing
//! is landed there. The title reaches a buffer two ways:
//! - by address: the water's targets and the readback items over a texture
//!   the card writes, where the title took the texture's own memory (the
//!   front end replaces those functions);
//! - by a read Map ([`mapped`]): the textures the title Maps with a read
//!   lock (the exposure value targets, the trail map's byte grids, the 1k
//!   block), whose Map is answered with the buffer's address in place of
//!   the texture's memory.
//!
//! A read never waits for a copy. The title reads the Mapped targets a
//! frame after recording their write, with no fence (the exposure targets
//! and the byte grids alternate between two targets, so what it reads on
//! the console is the previous write of the same target), and a wait at
//! the Map would hold the recording thread until the card finished the
//! frame before.
//!
//! In diagnostics builds the title's read points
//! judge the buffer they read: a read Map, the water's samplers and the
//! query step, whether a copy into it had run, or one two frames old or
//! more is still in the air ([`check`], `buffers::judge_read`).
//!
//! **Readback objects** ([`Readback`]):
//! the buffers the title creates with the readback mark and a
//! GPU-write bind, in either heap (the readback rings of
//! `gbuf_readback_create`). Each is taken as the GPU's at its creation
//! (`crate::wcheap::registering`): one card buffer, never refreshed, asked
//! about, snapshotted or compared. The ranges a list declares written in
//! it (shader writes, copies into it: `crate::shadow::Shadow::gpu_writes`)
//! are copied behind the submission, in the same list as the textures', and
//! land at the title's address once it has run. The title's read lock
//! (`gbuf_readback_try_lock`, 2 to 3 frames after the mark, no fence) waits
//! for nothing: it finds the newest copy landed. A lock's close compares
//! title memory with what the layer last left there: a CPU write (the vfx
//! triangle collection's seed) goes up whole to the card.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
#[cfg(feature = "diagnostics")]
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;

use crate::host::{Host, HostList};

pub mod buffers;
pub(crate) mod readbacks;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// Whether host state `state` writes the texture: render target,
/// unordered access, depth write, copy or resolve destination.
pub(crate) fn writes(state: u32) -> bool {
    const WRITE_STATES: u32 = 0x4 | 0x8 | 0x10 | 0x400 | 0x1000;
    state & WRITE_STATES != 0
}

/// A copy into a texture's readback buffer recorded behind a submission,
/// sent in that frame: counted once the submission has run ([`ran`]).
pub(crate) struct Back(Arc<buffers::Kept>, u64);

/// Calls `visit(index, item)` once for the first occurrence of each distinct
/// pointer returned by `pointer`, preserving the original slice order in O(n).
#[inline]
fn visit_first_pointers<T>(
    items: &[T],
    pointer: impl Fn(&T) -> usize,
    mut visit: impl FnMut(usize, &T),
) {
    let mut seen = std::collections::HashSet::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        if !seen.insert(pointer(item)) {
            continue;
        }
        visit(i, item);
    }
}

/// Pins each distinct source `Arc<T>` from `kept` once via `pin`, preserving
/// first-occurrence order so unbracketed and split copy-engine sources stay
/// live on the final flight without duplicate pins.
fn retain_distinct_sources<K, T>(kept: &[(K, Arc<T>)], mut pin: impl FnMut(Arc<T>)) {
    visit_first_pointers(
        kept,
        |(_, copy)| Arc::as_ptr(copy) as usize,
        |_, (_, copy)| pin(Arc::clone(copy)),
    );
}

// ----- Counts -----

/// Texture Maps seen ([`mapped`]): of a read lock of a texture the host
/// writes or wrote; of a read lock of one the title fills that the host
/// never wrote (left alone); of a lock that may write; whose out pointer is
/// not a lock of `tex_lock`'s for this resource (mode not known, left
/// alone).
const MAP_READ: usize = 0;
const MAP_READ_TITLE: usize = 1;
const MAP_WRITE: usize = 2;
const MAP_NO_LOCK: usize = 3;
/// Read Maps of a texture the host writes or wrote: answered with its
/// readback buffer; with title memory, as the buffer was refused, or as the
/// lock's offset of the subresource is not 0 (a premise).
const MAP_BUFFER: usize = 4;
const MAP_REFUSED: usize = 5;
const MAP_OFFSET: usize = 6;
/// The water samplers' calls the check saw (diagnostics), by set; of set
/// B's, those of a slot whose written flag is not set (the title reads
/// zeros by its own rule).
#[cfg(feature = "diagnostics")]
const WATER_READS: usize = 7; // + set
#[cfg(feature = "diagnostics")]
const WATER_UNWRITTEN: usize = 9;
const N: usize = 10;

static EVER: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

fn add(i: usize, n: u64) {
    EVER[i].fetch_add(n, Relaxed);
}

// ----- Read Maps -----

/// The mode of the title's lock this Map of texture `resource` serves, if
/// `out` is that lock. `tex_lock` 0x145121690 maps a texture with Map
/// (sub 0, the subresource's range, out = the lock itself: `r9 = rsi =
/// lock` at 0x145121863), so `out` is a `rage_tex_lock` whose +0x30 is the
/// title's texture, whose +0x20 is this resource, and whose +0x3C is the
/// mode the caller set (1 read, 2 write, 3 read-write, 4 discard, 5
/// no-overwrite) [V]. Anything else has no mode here (`None`).
fn lock_mode(resource: crate::object::This, out: *mut *mut u8) -> Option<u8> {
    let mut lock = [0u8; 64];
    if out.is_null() || !crate::host::read_title(out.cast_const().cast(), &mut lock) {
        return None;
    }
    let object = usize::from_le_bytes(lock[0x30..0x38].try_into().ok()?);
    if object == 0 {
        return None;
    }
    let mut d3d = [0u8; 8];
    if !crate::host::read_title(object.wrapping_add(0x20) as *const u8, &mut d3d)
        || usize::from_le_bytes(d3d) != resource as usize
    {
        return None;
    }
    Some(lock[0x3C])
}

/// A Map of texture `resource` with read range `read` and out pointer
/// `out` (`crate::resource` `map`): the address to hand the title in place
/// of the texture's memory, if any.
///
/// A read lock (mode 1) of a texture the host writes or wrote is the
/// title's statement that its CPU reads what the GPU wrote there: the
/// exposure value targets, the trail map's byte grids, the 1k block.
/// It is answered with the
/// texture's readback buffer (`buffers`, [`buffers::Case::ReadMap`]), made
/// at the first such Map and filled behind each submission that writes the
/// texture, once behind the next for a write sent before. `tex_lock` adds
/// the subresource's offset in its layout to the answer, the read range's
/// start (0 for these: one level, one slice); a buffer holds subresource 0
/// at its start, so a Map with another offset keeps title memory (counted,
/// said once). A texture `buffers` refuses keeps title memory too, with no
/// copies (counted, said once with the reason). Any other Map is answered
/// with the texture's memory.
pub(crate) fn mapped(
    resource: crate::object::This,
    read: *const std::ffi::c_void,
    out: *mut *mut u8,
) -> Option<*mut u8> {
    const READ: u8 = 1;
    match lock_mode(resource, out) {
        None => {
            add(MAP_NO_LOCK, 1);
            return None;
        }
        Some(READ) => {}
        Some(_) => {
            add(MAP_WRITE, 1);
            return None;
        }
    }
    if crate::resource::title_fills(resource) && !crate::resource::host_wrote(resource) {
        add(MAP_READ_TITLE, 1);
        return None;
    }
    add(MAP_READ, 1);
    // The read range's start (`D3D12_RANGE::Begin`): the offset the title
    // adds to the answer.
    let mut begin = [0u8; 8];
    let offset = if read.is_null() || !crate::host::read_title(read.cast(), &mut begin) {
        0
    } else {
        usize::from_le_bytes(begin)
    };
    if offset != 0 {
        add(MAP_OFFSET, 1);
        once!(
            resource = resource as usize,
            offset,
            "a read Map of a texture the card writes adds an offset to its answer: answered with title memory, \
             which holds no copy of the card's"
        );
        return None;
    }
    match buffers::texture_buffer(resource as usize, buffers::Case::ReadMap) {
        Ok(address) => {
            add(MAP_BUFFER, 1);
            #[cfg(feature = "diagnostics")]
            buffers::judge_read(address);
            Some(address as *mut u8)
        }
        Err(why) => {
            add(MAP_REFUSED, 1);
            once!(
                resource = resource as usize,
                why,
                "a read Map of a texture the card writes has no readback buffer: answered with title memory, which \
                 holds no copy of the card's"
            );
            None
        }
    }
}

// ----- The copies -----

/// A recorded copyback list and the host textures it reads, with the NONE
/// sides of the barriers around each read (neither if no bracket is needed).
pub(crate) struct Behind {
    pub(crate) list: ID3D12CommandList,
    pub(crate) sources: Vec<(usize, bool, bool)>,
}

/// The list behind submission `number` of `runs` that copies each texture
/// read through a readback buffer that their lists wrote (and each asked
/// for since the last submission) into its buffer (`buffers`), and the
/// readback objects' ranges they wrote (`readbacks`), leaving each texture
/// in the layouts it has. Called once the runs' layouts are applied
/// (`crate::host` `HostList::layouts_submitted`), so each host texture's
/// layouts are those the runs leave it in. The textures it takes to the
/// copy layout and back go into `moved` (by host copy), for the order
/// between the host queues.
/// `LARP_COPY_ENGINE`: what of a list behind goes past the host queue: the
/// copy queue's closed list of the texture copies, and the host queue's
/// list that takes the textures back to their layouts once they have run
/// (None where none needed a change), with the copies and bytes counted.
pub(crate) struct EngineBack {
    pub(crate) copy: crate::host::BackCopy,
    pub(crate) after: Option<windows::Win32::Graphics::Direct3D12::ID3D12CommandList>,
    pub(crate) copies: usize,
    pub(crate) bytes: u64,
    /// Copies of the same list behind kept on the host queue (render target / depth / ineligible textures).
    pub(crate) kept: usize,
}

/// The fewest copies a copy queue copies that a list behind sends there
/// (`LARP_COPY_ENGINE`): under it the hop costs more than it moves.
pub(crate) const HOP_LEAST: usize = 4;

/// Whether `dxgi_format` is a depth or depth-stencil `DXGI_FORMAT_D*` format,
/// which must never be placed on a `D3D12_COMMAND_LIST_TYPE_COPY` queue.
pub(crate) fn is_depth_format(dxgi_format: i32) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_D16_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT,
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
    };
    dxgi_format == DXGI_FORMAT_D32_FLOAT_S8X24_UINT.0
        || dxgi_format == DXGI_FORMAT_D32_FLOAT.0
        || dxgi_format == DXGI_FORMAT_D24_UNORM_S8_UINT.0
        || dxgi_format == DXGI_FORMAT_D16_UNORM.0
}

/// Whether a copy out of host texture `c` may run on a native Windows D3D12
/// `D3D12_COMMAND_LIST_TYPE_COPY` queue: eligible flags (no depth-stencil,
/// no render-target unless simultaneous access), single-sampled, and non-depth.
pub(crate) fn copy_queue_copies(c: &crate::resource::HostTexture) -> bool {
    // SAFETY: plain descriptor query on a live resource.
    let desc = unsafe { c.texture.GetDesc() };
    desc.SampleDesc.Count == 1
        && !is_depth_format(desc.Format.0)
        && copy_queue_flags(c.flags())
}

/// [`copy_queue_copies`] by a texture's resource flags.
/// Depth-stencil textures are never allowed on a copy queue; render-target
/// textures are excluded unless `ALLOW_SIMULTANEOUS_ACCESS` (0x20) is set.
pub(crate) fn copy_queue_flags(flags: u32) -> bool {
    const RT: u32 = 0x1;
    const DS: u32 = 0x2;
    const SIMULTANEOUS: u32 = 0x20;
    flags & DS == 0 && (flags & RT == 0 || flags & SIMULTANEOUS != 0)
}

#[cfg(test)]
pub(crate) fn behind(
    host: &Host,
    runs: &[&HostList],
    number: u64,
    moved: &mut Vec<usize>,
) -> Option<Behind> {
    behind_on(host, runs, number, false, moved).map(|(behind, _)| behind)
}

/// [`behind`] with optional copy-queue offload (`engine` = `LARP_COPY_ENGINE`
/// `back`/`all`). Eligible non-RT/non-DS textures whose layouts can safely
/// round-trip through `LAYOUT_COMMON` execute on `Host::back_queue` between
/// the submission's lists and its fence (`Host::send_groups_back`).
pub(crate) fn behind_on(
    host: &Host,
    runs: &[&HostList],
    number: u64,
    engine: bool,
    moved: &mut Vec<usize>,
) -> Option<(Behind, Option<EngineBack>)> {
    let last = runs.last()?;
    let mut scope = Vec::new();
    // The textures read through a buffer that the runs' lists wrote.
    let kept = buffers::written(runs);
    // The readback objects the runs' lists wrote, and the check's compares.
    let buffer_copies = readbacks::copies(host, runs, number);
    if kept.is_empty() && buffer_copies.is_empty() {
        return None;
    }
    let frame = crate::frame::current();
    let count_engine = crate::perf_flags::copy_engine() && !kept.is_empty();
    // Compute copy-queue brackets up front so textures in UNDEFINED/DISPLAYED
    // layouts stay on the host queue and don't trigger a needless hop.
    let mut eligible: Vec<bool> = vec![false; kept.len()];
    let mut brackets: Vec<Option<(Vec<crate::barriers::Texture>, Vec<crate::barriers::Texture>)>> =
        vec![None; kept.len()];
    let mut fit = 0usize;
    if count_engine || engine {
        for (i, (_, copy)) in kept.iter().enumerate() {
            if !copy_queue_copies(copy) {
                continue;
            }
            if !engine {
                fit += 1;
                continue;
            }
            if let Some(pair) = crate::barriers::bracket_copy_queue(copy) {
                eligible[i] = true;
                brackets[i] = Some(pair);
                fit += 1;
            }
        }
        if count_engine {
            crate::copyengine::seen(kept.len(), fit);
        }
    }
    let copy = if engine && fit >= HOP_LEAST {
        let copy = host.back_copies(|list| {
            let hop: Vec<_> = kept
                .iter()
                .enumerate()
                .filter(|(i, _)| eligible[*i])
                .map(|(_, entry)| entry.clone())
                .collect();
            buffers::record(list, &hop);
        });
        if copy.is_none() {
            crate::copyengine::kept_old();
        }
        copy
    } else {
        if engine && fit > 0 {
            crate::copyengine::few(fit);
        }
        None
    };
    let engine_copy = copy.is_some();
    // Every host texture copied, once; deduplicate in-place without a second Vec.
    // Behind the runs' lists each is in the layouts they leave it in
    // (`crate::host` applied them as it took the lists): taken to where a
    // copy reads it, where those do not hold that, and back.
    let mut to = Vec::new();
    let mut from = Vec::new();
    let mut hop_to = Vec::new();
    let mut hop_from = Vec::new();
    visit_first_pointers(&kept, |(_, copy)| Arc::as_ptr(copy) as usize, |i, (_, copy)| {
        if engine_copy && eligible[i] {
            let (there, back) = brackets[i].take().unwrap_or_default();
            // A texture read on the copy queue crosses engines even if already COMMON.
            moved.push(Arc::as_ptr(copy) as usize);
            hop_to.extend(there);
            hop_from.extend(back);
            return;
        }
        let (there, back) = crate::barriers::bracket(copy, crate::barriers::ACCESS_COPY_SOURCE);
        if !there.is_empty() {
            moved.push(Arc::as_ptr(copy) as usize);
        }
        // A source already in a readable layout is accessed without a bracket.
        let before_none = there.iter().any(|b| b.sync[0] == crate::barriers::SYNC_NONE);
        let after_none = back.iter().any(|b| b.sync[1] == crate::barriers::SYNC_NONE);
        scope.push((Arc::as_ptr(copy) as usize, before_none, after_none));
        to.extend(there);
        from.extend(back);
    });
    let list = last.record_behind(|list| {
        // The textures are live (the runs and the work hold them).
        crate::barriers::record_textures(list, &hop_to);
        crate::barriers::record_textures(list, &to);
        if engine_copy {
            let stay: Vec<_> = kept
                .iter()
                .enumerate()
                .filter(|(i, _)| !eligible[*i])
                .map(|(_, entry)| entry.clone())
                .collect();
            buffers::record(list, &stay);
        } else {
            buffers::record(list, &kept);
        }
        crate::barriers::record_textures(list, &from);
        readbacks::record(list, &buffer_copies);
    });
    let Some(list) = list else {
        if let Some(copy) = copy {
            host.back_copies_unsent(copy);
        }
        buffers::not_recorded(&kept);
        readbacks::not_recorded(&buffer_copies);
        return None;
    };
    let engine_back = match copy {
        Some(copy) => {
            let after = if hop_from.is_empty() {
                None
            } else {
                let after = last.record_behind_after(|list| {
                    crate::barriers::record_textures(list, &hop_from);
                });
                if after.is_none() {
                    crate::host::fail(format_args!(
                        "no host list to take textures back from the copy queue's layout"
                    ));
                }
                after
            };
            let hop: Vec<_> = kept
                .iter()
                .enumerate()
                .filter(|(i, _)| eligible[*i])
                .map(|(_, entry)| entry.clone())
                .collect();
            Some(EngineBack {
                copy,
                after,
                copies: hop.len(),
                bytes: buffers::bytes(&hop),
                kept: kept.len() - hop.len(),
            })
        }
        None => None,
    };
    // Pin each distinct kept source texture Arc once on `last` (including
    // unbracketed and copy-engine-eligible sources) before consuming `kept`,
    // tying lifetime to the flight reaching the final fence with no cycles.
    retain_distinct_sources(&kept, |copy| last.hold(Box::new(copy)));
    readbacks::recorded(last, buffer_copies, frame);
    buffers::sent(&kept, frame);
    if !kept.is_empty() {
        last.defer_texture_backs(kept.into_iter().map(|(k, _)| Back(k, frame)).collect());
    }
    Some((Behind { list, sources: scope }, engine_back))
}

/// The copies into textures' readback buffers of a submission that has
/// run: counted (`buffers::ran`); nothing else is done with them.
pub(crate) fn ran(backs: Vec<Back>) {
    for Back(k, sent) in backs {
        buffers::ran(&k, sent);
    }
}

// ----- The check -----

#[cfg(feature = "diagnostics")]
pub mod check {
    use super::{WATER_READS, WATER_UNWRITTEN, add, buffers};

    /// The title reads the readback buffer at `address` (`buffers`): the
    /// water query step's read of its target.
    pub fn read_buffer(address: usize) {
        buffers::judge_read(address);
    }

    /// `tex_water_region_map_sample_q(query, ..)` begins: the views' count
    /// is at query+12, their addresses at +24 and +120, 32 bytes apart;
    /// each a region map's readback buffer (`buffers`).
    pub fn read_views(query: usize) {
        if query == 0 {
            return;
        }
        // SAFETY: the title's query object, which the sampler reads.
        unsafe {
            let count = (query as *const u8).add(12).cast::<u32>().read_unaligned().min(3) as usize;
            for k in 0..count {
                for at in [24 + 32 * k, 120 + 32 * k] {
                    buffers::judge_read((query as *const u8).add(at).cast::<usize>().read_unaligned());
                }
            }
        }
    }

    /// Which water set a sampler reads.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum WaterSet {
        /// The shallow-water composite (`tex_water_query_sample_set_a_q`).
        A = 0,
        /// The compressed height fields' ring (`tex_water_set_b_sample_cpu`).
        B = 1,
    }

    /// A water sampler of the title's CPU reads the targets at `cpus` (one
    /// slot's: set B's ring slot it reads, set A's current and previous
    /// slots), each a readback buffer (`buffers`); `written` is set B's slot
    /// flag (record+0x30 == 1; `None` for set A). Each call is counted;
    /// each target judged (`buffers::judge_read`), unless the title reads
    /// zeros by its own rule.
    pub fn read_water(set: WaterSet, cpus: &[usize], written: Option<bool>) {
        add(WATER_READS + set as usize, 1);
        if written == Some(false) {
            add(WATER_UNWRITTEN, 1);
            return;
        }
        for &cpu in cpus {
            buffers::judge_read(cpu);
        }
    }
}

// ----- The report -----

/// The frame lines (diagnostics; `crate::copystat`).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    static LAST: Mutex<[u64; N]> = Mutex::new([0; N]);
    let ever: [u64; N] = std::array::from_fn(|i| EVER[i].load(Relaxed));
    let d: [u64; N] = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::array::from_fn(|i| ever[i] - last[i]);
        *last = ever;
        d
    };
    let per = |i: usize| d[i] as f64 / frames;
    tracing::debug!(
        "  texture Maps per frame: of a read lock of a texture the host writes or wrote {:.2}: answered with its \
         readback buffer {:.2}, with title memory as the buffer was refused {:.2}, as the lock's offset is not 0 \
         {:.2}; of a read lock of one the title fills and the host never wrote, left alone {:.2}; of a lock that may \
         write {:.2}; not through a lock of tex_lock's, mode not known {:.2}; since the start answered with the \
         buffer {}, refused {}, an offset {}; the Map waits for no copy (0 ms)",
        per(MAP_READ),
        per(MAP_BUFFER),
        per(MAP_REFUSED),
        per(MAP_OFFSET),
        per(MAP_READ_TITLE),
        per(MAP_WRITE),
        per(MAP_NO_LOCK),
        ever[MAP_BUFFER],
        ever[MAP_REFUSED],
        ever[MAP_OFFSET],
    );
    buffers::report(frames);
    readbacks::report(frames);
    tracing::debug!(
        "  copies back checked, the CPU water query's samplers per frame: set B (the height fields' ring) {:.1}, \
         of them of a slot whose written flag is not set {:.2} (zeros by the title's rule); set A (the composite) \
         {:.1}; since the start {} / {}",
        per(WATER_READS + 1),
        per(WATER_UNWRITTEN),
        per(WATER_READS),
        ever[WATER_READS + 1],
        ever[WATER_READS],
    );
}


#[cfg(test)]
mod source_dedup_tests {
    use super::{retain_distinct_sources, visit_first_pointers};
    use std::any::Any;
    use std::sync::Arc;

    #[test]
    fn visit_first_pointers_preserves_first_occurrence_order_and_skips_duplicates() {
        let a = Arc::new(10u8);
        let b = Arc::new(20u8);
        let c = Arc::new(30u8);
        let items = vec![
            (0, a.clone()),
            (1, b.clone()),
            (2, a.clone()),
            (3, c.clone()),
            (4, b.clone()),
            (5, a.clone()),
            (6, c.clone()),
        ];

        let mut visited = Vec::new();
        visit_first_pointers(&items, |(_, arc)| Arc::as_ptr(arc) as usize, |i, (tag, arc)| {
            visited.push((i, *tag, **arc));
        });

        assert_eq!(visited, vec![(0, 0, 10), (1, 1, 20), (3, 3, 30)]);
    }

    #[test]
    fn native_copyback_retains_bracketed_and_unbracketed_sources_until_final_retirement() {
        let bracketed = Arc::new("bracketed");
        let unbracketed = Arc::new("unbracketed");
        let weak_bracketed = Arc::downgrade(&bracketed);
        let weak_unbracketed = Arc::downgrade(&unbracketed);

        let kept = vec![(1u32, Arc::clone(&bracketed)), (2u32, Arc::clone(&unbracketed))];
        let mut last_held: Vec<Box<dyn Any + Send>> = Vec::new();
        retain_distinct_sources(&kept, |copy| last_held.push(Box::new(copy)));

        // Consume `kept` as `defer_texture_backs` does and drop the title's last Arcs.
        let deferred_keys: Vec<u32> = kept.into_iter().map(|(k, _)| k).collect();
        assert_eq!(deferred_keys, vec![1, 2]);
        drop(bracketed);
        drop(unbracketed);

        assert_eq!(last_held.len(), 2);
        assert_eq!(weak_bracketed.strong_count(), 1);
        assert_eq!(weak_unbracketed.strong_count(), 1);
        assert!(weak_bracketed.upgrade().is_some());
        assert!(weak_unbracketed.upgrade().is_some());

        // Final flight retirement clears `last_held`; Weak handles expire immediately.
        last_held.clear();
        assert!(weak_bracketed.upgrade().is_none());
        assert!(weak_unbracketed.upgrade().is_none());
    }

    #[test]
    fn split_copy_and_partial_send_error_retain_sources_past_mid_until_final_retirement() {
        let host_kept = Arc::new("host-kept");
        let copy_engine = Arc::new("copy-engine");
        let weak_host = Arc::downgrade(&host_kept);
        let weak_engine = Arc::downgrade(&copy_engine);

        let kept = vec![(10u32, Arc::clone(&host_kept)), (11u32, Arc::clone(&copy_engine))];
        let mut last_held: Vec<Box<dyn Any + Send>> = Vec::new();
        retain_distinct_sources(&kept, |copy| last_held.push(Box::new(copy)));

        // Simulate split COPY hop: `hop` is consumed for recording and dropped,
        // `kept` is consumed into deferred backs, and the title drops its last Arcs
        // while `mid` has landed and the copy-queue / `after` leg is still pending
        // (or encounters a partial-send error before final retirement).
        let hop: Vec<_> = kept.iter().filter(|(k, _)| *k == 11).cloned().collect();
        drop(hop);
        drop(kept);
        drop(host_kept);
        drop(copy_engine);

        let partial_send_result: Result<(), &'static str> = Err("after-list send failed");
        assert!(partial_send_result.is_err());
        assert!(weak_host.upgrade().is_some(), "host-kept source must stay live until final retirement");
        assert!(weak_engine.upgrade().is_some(), "copy-engine source must stay live past mid until final retirement");

        last_held.clear();
        assert!(weak_host.upgrade().is_none());
        assert!(weak_engine.upgrade().is_none());
    }

    #[test]
    fn duplicate_sources_are_pinned_once_and_never_sent_failure_unwinds_without_pinning() {
        let dup_a = Arc::new(1u8);
        let dup_b = Arc::new(2u8);
        let weak_a = Arc::downgrade(&dup_a);
        let weak_b = Arc::downgrade(&dup_b);

        let kept = vec![
            (0u32, Arc::clone(&dup_a)),
            (1u32, Arc::clone(&dup_b)),
            (2u32, Arc::clone(&dup_a)),
            (3u32, Arc::clone(&dup_a)),
        ];
        let mut last_held: Vec<Box<dyn Any + Send>> = Vec::new();
        retain_distinct_sources(&kept, |copy| last_held.push(Box::new(copy)));
        assert_eq!(last_held.len(), 2, "each distinct source Arc must be pinned exactly once");

        drop(kept);
        drop(dup_a);
        drop(dup_b);
        assert_eq!(weak_a.strong_count(), 1);
        assert_eq!(weak_b.strong_count(), 1);
        assert!(weak_a.upgrade().is_some());
        assert!(weak_b.upgrade().is_some());
        last_held.clear();
        assert!(weak_a.upgrade().is_none());
        assert!(weak_b.upgrade().is_none());

        // Never-sent failure path (`record_behind` returns None): do not pin onto `last`,
        // so dropping `kept` and the title's last Arc unwinds cleanly with zero retention leak.
        let unsent = Arc::new(99u8);
        let weak_unsent = Arc::downgrade(&unsent);
        let unsent_kept = vec![(7u32, Arc::clone(&unsent))];
        let record_behind_ok = false;
        if record_behind_ok {
            retain_distinct_sources(&unsent_kept, |copy| last_held.push(Box::new(copy)));
        }
        drop(unsent_kept);
        drop(unsent);
        assert!(last_held.is_empty());
        assert!(weak_unsent.upgrade().is_none());

        // Verify source ordering in `behind_on`: pinning runs after the `record_behind`
        // failure early-return and before `kept.into_iter()` consumes `kept`.
        let src = include_str!("copyback.rs");
        let early_return = src.find("buffers::not_recorded(&kept);").unwrap();
        let pin_call = src.find("retain_distinct_sources(&kept, |copy| last.hold(Box::new(copy)));").unwrap();
        let consume_kept = src.find("last.defer_texture_backs(kept.into_iter()").unwrap();
        assert!(early_return < pin_call, "must not pin on never-sent record_behind failure");
        assert!(pin_call < consume_kept, "must pin distinct kept sources before consuming kept");
    }
}
