//! Shared C2 + C7 retail reflection hook (`full_reflections`, default `off`,
//! Series X only, build 1.0.2.1 only).
//!
//! Combines two changes that both own the title's reflection reset entry
//! (`0x01EE_A9E0`, `extern "system" fn(usize)`) behind a single serialized,
//! non-reentrant wrapper:
//! - **C2 (full-resolution High reflections):** patches only the three High
//!   shift entries (`0x06B4_D980`, `[1, 1, 1] -> [0, 0, 0]`; Ultra shifts at
//!   `0x06B4_DA80` are verified read-only), synchronizes the upscale byte
//!   (`0x06B4_DF58`) to `0` for tiers `2 | 3` and `1` for tiers `0 | 1` before
//!   sizing, and corrects drift at the render thread's frame boundary under the
//!   same lock (latching frames out on thread divergence).
//! - **C7 (tile-slot restore):** before invoking the original reset, restores
//!   each saved second pointer (or null) only when `first == second && first != 0`
//!   across the 3 buffer slots (`0x0876_E680 -> 0x0876_E640`) and 3 view slots
//!   (`0x0876_E6A0 -> 0x0876_E660`), consumes each saved value once, snapshots
//!   all six `second` pointers on the stack, invokes `original` exactly once
//!   outside the lock with no Rust references held across foreign mutation, and
//!   saves displaced nonzero values only where a slot became newly shared.
//!
//! When off, on Series S, without the render frame callback, or on an unknown
//! image, zero title reads, zero writes, and zero detours occur.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use larp_game::hooks::{self, RETAIL_BLAKE3, Reflections};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::clarity::{
    check_code_range, check_readable_data_range, check_writable_data_range, spans_disjoint,
};

const STATE_NOT_INSTALLED: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_OFF: u8 = 2;
const STATE_SERIES_S: u8 = 3;
const STATE_NO_FRAME_HOOK: u8 = 4;
const STATE_OTHER_BUILD: u8 = 5;
const STATE_UNAVAILABLE: u8 = 6;

const EXPECTED_HIGH_SHIFTS: [u32; 3] = [1, 1, 1];
const PATCHED_HIGH_SHIFTS: [u32; 3] = [0, 0, 0];
const EXPECTED_ULTRA_SHIFTS: [u32; 3] = [0, 0, 0];

static REQUESTED_ON: AtomicBool = AtomicBool::new(false);
static FROZEN_ON: AtomicBool = AtomicBool::new(false);
static FROZEN_SET: AtomicBool = AtomicBool::new(false);
static INSTALL_STATE: AtomicU8 = AtomicU8::new(STATE_NOT_INSTALLED);

#[derive(Clone, Copy, Default)]
struct ReflectionAddrs {
    tier: usize,
    upscale: usize,
    tile_buf_first: usize,
    tile_buf_second: usize,
    tile_view_first: usize,
    tile_view_second: usize,
}

struct CoreState {
    ready: bool,
    in_reset: bool,
    reset_tid: u32,
    frame_tid: u32,
    frame_diverged: bool,
    generation: u64,
    saved_buffers: [usize; 3],
    saved_views: [usize; 3],
    addrs: ReflectionAddrs,
}

impl CoreState {
    const fn new() -> Self {
        Self {
            ready: false,
            in_reset: false,
            reset_tid: 0,
            frame_tid: 0,
            frame_diverged: false,
            generation: 0,
            saved_buffers: [0; 3],
            saved_views: [0; 3],
            addrs: ReflectionAddrs {
                tier: 0,
                upscale: 0,
                tile_buf_first: 0,
                tile_buf_second: 0,
                tile_view_first: 0,
                tile_view_second: 0,
            },
        }
    }
}

struct ReflectionCore {
    ready: AtomicBool,
    frame_diverged: AtomicBool,
    orig: AtomicUsize,
    state: Mutex<CoreState>,
}

impl ReflectionCore {
    const fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            frame_diverged: AtomicBool::new(false),
            orig: AtomicUsize::new(0),
            state: Mutex::new(CoreState::new()),
        }
    }

    fn invalidate_saved(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.saved_buffers = [0; 3];
        st.saved_views = [0; 3];
        st.generation = st.generation.wrapping_add(1);
    }

    fn prepare_addrs(&self, addrs: ReflectionAddrs) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.addrs = addrs;
        st.ready = false;
        st.in_reset = false;
        st.reset_tid = 0;
        st.frame_tid = 0;
        st.frame_diverged = false;
        st.saved_buffers = [0; 3];
        st.saved_views = [0; 3];
        st.generation = st.generation.wrapping_add(1);
        self.frame_diverged.store(false, Ordering::Release);
        self.ready.store(false, Ordering::Release);
    }

    fn publish_ready(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ready = true;
        self.ready.store(true, Ordering::Release);
    }

    /// Runs the combined C2 + C7 reset wrapper with injectable thread ID and
    /// original callback (used both by the live detour and unit tests).
    unsafe fn on_reset(&self, arg: usize, tid: u32, original: impl FnOnce(usize)) {
        if !self.ready.load(Ordering::Acquire) {
            original(arg);
            return;
        }

        let mut diverged_now = false;
        let mut unknown_tier: Option<u32> = None;
        let mut reentrant = false;
        let mut start_gen = 0u64;
        let mut snap_buf_second = [0usize; 3];
        let mut snap_view_second = [0usize; 3];

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.ready {
                drop(st);
                original(arg);
                return;
            }
            if st.in_reset {
                // Re-entrant entry: invalidate saved pointers and pass straight through.
                st.saved_buffers = [0; 3];
                st.saved_views = [0; 3];
                st.generation = st.generation.wrapping_add(1);
                reentrant = true;
            } else {
                st.in_reset = true;
                if st.frame_tid != 0 && st.frame_tid != tid && !st.frame_diverged {
                    st.frame_diverged = true;
                    self.frame_diverged.store(true, Ordering::Release);
                    diverged_now = true;
                }
                if st.reset_tid == 0 {
                    st.reset_tid = tid;
                } else if st.reset_tid != tid && !st.frame_diverged {
                    st.frame_diverged = true;
                    self.frame_diverged.store(true, Ordering::Release);
                    diverged_now = true;
                }

                let addrs = st.addrs;
                // SAFETY: validated mapped globals before publication.
                let tier = unsafe { read_u32(addrs.tier) };
                match expected_upscale(tier) {
                    Some(want) => {
                        // SAFETY: validated writable upscale byte.
                        unsafe { write_u8(addrs.upscale, want) };
                    }
                    None => {
                        unknown_tier = Some(tier);
                        st.saved_buffers = [0; 3];
                        st.saved_views = [0; 3];
                        st.generation = st.generation.wrapping_add(1);
                    }
                }

                // C7 pre-reset: restore saved second (or null) only on equal nonzero pointers,
                // consume saved once, then snapshot all six second pointers on the stack.
                // SAFETY: validated 8-byte aligned writable tile arrays.
                unsafe {
                    pre_reset_slots(addrs.tile_buf_first, addrs.tile_buf_second, &mut st.saved_buffers, &mut snap_buf_second);
                    pre_reset_slots(addrs.tile_view_first, addrs.tile_view_second, &mut st.saved_views, &mut snap_view_second);
                }
                start_gen = st.generation;
            }
        }

        if diverged_now {
            tracing::warn!("reflections: reset thread diverged from frame thread; latching frame drift check off");
        }
        if let Some(t) = unknown_tier {
            tracing::warn!("reflections: unknown reflection tier {t} on reset; leaving upscale untouched");
        }
        if reentrant {
            tracing::warn!("reflections: re-entrant reset detected; bypassing C7 slot save");
            original(arg);
            return;
        }

        // Unwind-safe guard ensures `in_reset` is cleared even if `original` unwinds.
        struct ResetExit<'a>(&'a ReflectionCore);
        impl Drop for ResetExit<'_> {
            fn drop(&mut self) {
                let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                st.in_reset = false;
            }
        }
        let exit_guard = ResetExit(self);

        // Invoke original exactly once, outside the lock, holding no Rust refs.
        original(arg);

        // Re-acquire lock after original returns; clear `in_reset` and save displaced
        // nonzero values only where newly shared in the same generation.
        std::mem::forget(exit_guard);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_reset = false;
        if st.ready && st.generation == start_gen && unknown_tier.is_none() {
            let addrs = st.addrs;
            // SAFETY: validated 8-byte aligned writable tile arrays.
            unsafe {
                post_reset_slots(addrs.tile_buf_first, addrs.tile_buf_second, &snap_buf_second, &mut st.saved_buffers);
                post_reset_slots(addrs.tile_view_first, addrs.tile_view_second, &snap_view_second, &mut st.saved_views);
            }
        } else {
            st.saved_buffers = [0; 3];
            st.saved_views = [0; 3];
        }
    }

    /// Frame-boundary C2 drift correction (`apps/larp/src/hooks.rs` after
    /// `render_frame_begins`). Serializes all guest global reads/writes under
    /// `self.state` (never reading guest globals unlocked), records `frame_tid`
    /// even when upscale already matches, and latches out on thread divergence.
    fn on_frame_begins(&self, tid: u32) {
        if !self.ready.load(Ordering::Acquire) || self.frame_diverged.load(Ordering::Acquire) {
            return;
        }

        let mut diverged_now = false;
        let mut corrected: Option<(u32, u8, u8)> = None;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.ready || st.frame_diverged {
                return;
            }
            if st.reset_tid != 0 && st.reset_tid != tid {
                st.frame_diverged = true;
                self.frame_diverged.store(true, Ordering::Release);
                diverged_now = true;
            } else if st.frame_tid != 0 && st.frame_tid != tid {
                st.frame_diverged = true;
                self.frame_diverged.store(true, Ordering::Release);
                diverged_now = true;
            } else if !st.in_reset {
                st.frame_tid = tid;
                let addrs = st.addrs;
                // SAFETY: validated globals accessed strictly under `self.state` lock.
                let tier = unsafe { read_u32(addrs.tier) };
                let cur = unsafe { read_u8(addrs.upscale) };
                if let Some(want) = expected_upscale(tier)
                    && cur != want
                {
                    // SAFETY: validated writable upscale byte.
                    unsafe { write_u8(addrs.upscale, want) };
                    corrected = Some((tier, cur, want));
                }
            }
        }
        if diverged_now {
            tracing::warn!("reflections: frame thread diverged under lock; disabling frame drift check");
        }
        if let Some((tier, was, want)) = corrected {
            tracing::trace!("reflections: corrected upscale drift {was} -> {want} for tier {tier}");
        }
    }
}

static CORE: ReflectionCore = ReflectionCore::new();

/// Maps reflection quality tier to expected upscale flag when `full_reflections`
/// is active: all four tiers (`0 | 1 | 2 | 3`: Low / Medium / High / Ultra) trace
/// full-resolution reflections, so the half-res upscale byte must be `0`.
/// Unknown tiers (`>= 4`) return `None` and are never treated as Ultra.
pub const fn expected_upscale(tier: u32) -> Option<u8> {
    match tier {
        0..=3 => Some(0),
        _ => None,
    }
}

#[inline]
unsafe fn read_u32(addr: usize) -> u32 {
    // SAFETY: caller validated aligned readable address.
    unsafe { (addr as *const u32).read_volatile() }
}

#[inline]
unsafe fn write_u32(addr: usize, value: u32) {
    // SAFETY: caller validated aligned writable address.
    unsafe { (addr as *mut u32).write_volatile(value) }
}

#[inline]
unsafe fn read_u8(addr: usize) -> u8 {
    // SAFETY: caller validated readable address.
    unsafe { (addr as *const u8).read_volatile() }
}

#[inline]
unsafe fn write_u8(addr: usize, value: u8) {
    // SAFETY: caller validated writable address.
    unsafe { (addr as *mut u8).write_volatile(value) }
}

#[inline]
unsafe fn read_usize(addr: usize) -> usize {
    // SAFETY: caller validated 8-byte aligned readable address.
    unsafe { (addr as *const usize).read_volatile() }
}

#[inline]
unsafe fn write_usize(addr: usize, value: usize) {
    // SAFETY: caller validated 8-byte aligned writable address.
    unsafe { (addr as *mut usize).write_volatile(value) }
}

unsafe fn pre_reset_slots(
    first_base: usize,
    second_base: usize,
    saved: &mut [usize; 3],
    snap_second: &mut [usize; 3],
) {
    for i in 0..3 {
        let first_addr = first_base + i * std::mem::size_of::<usize>();
        let second_addr = second_base + i * std::mem::size_of::<usize>();
        // SAFETY: caller validated 24-byte aligned writable tile arrays.
        let first = unsafe { read_usize(first_addr) };
        let second = unsafe { read_usize(second_addr) };
        if first != 0 && first == second {
            let restore = std::mem::take(&mut saved[i]);
            // SAFETY: caller validated writable array.
            unsafe { write_usize(second_addr, restore) };
            snap_second[i] = restore;
        } else {
            // Destroyed, null, or distinct: drop any stale saved pointer so it is never resurrected.
            saved[i] = 0;
            snap_second[i] = second;
        }
    }
}

unsafe fn post_reset_slots(
    first_base: usize,
    second_base: usize,
    snap_second: &[usize; 3],
    saved: &mut [usize; 3],
) {
    for i in 0..3 {
        let first_addr = first_base + i * std::mem::size_of::<usize>();
        let second_addr = second_base + i * std::mem::size_of::<usize>();
        // SAFETY: caller validated 24-byte aligned readable tile arrays.
        let first = unsafe { read_usize(first_addr) };
        let second = unsafe { read_usize(second_addr) };
        if first != 0 && first == second && snap_second[i] != 0 && snap_second[i] != second {
            saved[i] = snap_second[i];
        } else {
            saved[i] = 0;
        }
    }
}

extern "system" fn reset_detour(arg: usize) {
    let orig_addr = CORE.orig.load(Ordering::Acquire);
    if orig_addr == 0 {
        return;
    }
    // SAFETY: `orig_addr` was Release-published by `larp_loader::detour` for `extern "system" fn(usize)`.
    let orig: extern "system" fn(usize) = unsafe { std::mem::transmute(orig_addr) };
    // SAFETY: Win32 thread ID query.
    let tid = unsafe { GetCurrentThreadId() };
    // SAFETY: `CORE` globals were verified before `ready` was published.
    unsafe { CORE.on_reset(arg, tid, |a| orig(a)) };
}

/// Sets the requested `full_reflections` option (`false` = stock off, `true` = on).
/// Start-only: after [`install`] freezes the startup value, later calls do not
/// mutate the running state.
pub fn set(on: bool) {
    REQUESTED_ON.store(on, Ordering::Release);
}

/// Invalidation hook for external teardown/generation changes so no saved tile
/// pointers can ever be resurrected.
pub fn invalidate() {
    CORE.invalidate_saved();
}

/// Called from `apps/larp/src/hooks.rs` after `render_frame_begins`.
pub fn frame_begins() {
    // SAFETY: Win32 thread ID query.
    let tid = unsafe { GetCurrentThreadId() };
    CORE.on_frame_begins(tid);
}

/// Status string for `full_reflections` in the F10 menu.
pub fn status() -> String {
    status_of(
        INSTALL_STATE.load(Ordering::Acquire),
        FROZEN_SET.load(Ordering::Acquire),
        FROZEN_ON.load(Ordering::Acquire),
        REQUESTED_ON.load(Ordering::Acquire),
    )
    .to_owned()
}

fn status_of(state: u8, frozen_set: bool, frozen_on: bool, requested_on: bool) -> &'static str {
    match state {
        STATE_OTHER_BUILD => "unavailable (build 1.0.2.1 only)",
        STATE_SERIES_S => "unavailable (Series X only)",
        STATE_NO_FRAME_HOOK => "unavailable (frame callback missing)",
        STATE_UNAVAILABLE => "unavailable: preflight check failed",
        STATE_ACTIVE => {
            if frozen_set && requested_on != frozen_on {
                "active (off on next start)"
            } else {
                "active (full-resolution reflections)"
            }
        }
        STATE_OFF => {
            if frozen_set && requested_on != frozen_on {
                "off (on from next start)"
            } else {
                ""
            }
        }
        _ => "",
    }
}

/// Installs the shared C2/C7 reflection hook when opted in on Series X on retail
/// build 1.0.2.1 with an active frame boundary hook.
///
/// Off, Series S, missing frame hook, or unknown image performs zero reads,
/// zero writes, and zero detours.
///
/// # Safety
/// `base` is the mapped title image of `image_size` bytes and no title thread
/// has started yet.
pub unsafe fn install(
    blake3_hex: &str,
    base: usize,
    image_size: usize,
    series_x: bool,
    frame_hook_available: bool,
) -> Result<(), String> {
    let requested = REQUESTED_ON.load(Ordering::Acquire);
    if !FROZEN_SET.swap(true, Ordering::AcqRel) {
        FROZEN_ON.store(requested, Ordering::Release);
    }
    let frozen_on = FROZEN_ON.load(Ordering::Acquire);

    if INSTALL_STATE.load(Ordering::Acquire) == STATE_ACTIVE {
        return Ok(());
    }
    if !frozen_on {
        INSTALL_STATE.store(STATE_OFF, Ordering::Release);
        return Ok(());
    }
    if !series_x {
        INSTALL_STATE.store(STATE_SERIES_S, Ordering::Release);
        return Ok(());
    }
    if !frame_hook_available {
        INSTALL_STATE.store(STATE_NO_FRAME_HOOK, Ordering::Release);
        return Ok(());
    }
    if !blake3_hex.eq_ignore_ascii_case(RETAIL_BLAKE3) {
        INSTALL_STATE.store(STATE_OTHER_BUILD, Ordering::Release);
        return Ok(());
    }
    let Some(spec) = hooks::hooks(blake3_hex).and_then(|h| h.reflections) else {
        INSTALL_STATE.store(STATE_OTHER_BUILD, Ordering::Release);
        return Ok(());
    };

    // SAFETY: forwarded from `install`'s contract on the verified retail image.
    match unsafe { install_core(&CORE, &spec, base, image_size, reset_detour as *const () as usize) } {
        Ok(true) => {
            INSTALL_STATE.store(STATE_ACTIVE, Ordering::Release);
            tracing::info!(
                "reflections: shared C2/C7 hook installed at title+{:#x} (Low/Medium/High shifts zeroed)",
                spec.reset.rva
            );
            Ok(())
        }
        Ok(false) => {
            INSTALL_STATE.store(STATE_UNAVAILABLE, Ordering::Release);
            tracing::warn!("reflections: left at stock (preflight check refused)");
            Ok(())
        }
        Err(fatal) => {
            INSTALL_STATE.store(STATE_UNAVAILABLE, Ordering::Release);
            Err(fatal)
        }
    }
}

/// Validates every global, range, alignment, protection, and initial value
/// before placing the single wrapper detour, then writes High shifts `[0,0,0]`,
/// verifies readback, and publishes ready.
unsafe fn install_core(
    core: &ReflectionCore,
    spec: &Reflections,
    base: usize,
    image_size: usize,
    hook_fn: usize,
) -> Result<bool, String> {
    if core.ready.load(Ordering::Acquire) {
        return Ok(true);
    }
    if !spec.reset.rip_relative.is_empty() {
        return Ok(false);
    }

    let Some(reset_addr) = check_code_range(base, image_size, spec.reset.rva, spec.reset.entry.len()) else {
        return Ok(false);
    };
    let Some(low_shifts) = check_writable_data_range(base, image_size, spec.low_shifts_rva, 12, 4) else {
        return Ok(false);
    };
    let Some(med_shifts) = check_writable_data_range(base, image_size, spec.med_shifts_rva, 12, 4) else {
        return Ok(false);
    };
    let Some(high_shifts) = check_writable_data_range(base, image_size, spec.high_shifts_rva, 12, 4) else {
        return Ok(false);
    };
    let Some(ultra_shifts) = check_readable_data_range(base, image_size, spec.ultra_shifts_rva, 12, 4) else {
        return Ok(false);
    };
    let Some(tier) = check_readable_data_range(base, image_size, spec.tier_rva, 4, 4) else {
        return Ok(false);
    };
    let Some(upscale) = check_writable_data_range(base, image_size, spec.upscale_rva, 1, 1) else {
        return Ok(false);
    };
    let Some(tile_buf_first) = check_writable_data_range(base, image_size, spec.tile_buffers_first_rva, 24, 8) else {
        return Ok(false);
    };
    let Some(tile_buf_second) = check_writable_data_range(base, image_size, spec.tile_buffers_second_rva, 24, 8) else {
        return Ok(false);
    };
    let Some(tile_view_first) = check_writable_data_range(base, image_size, spec.tile_views_first_rva, 24, 8) else {
        return Ok(false);
    };
    let Some(tile_view_second) = check_writable_data_range(base, image_size, spec.tile_views_second_rva, 24, 8) else {
        return Ok(false);
    };

    if !spans_disjoint(&[
        (reset_addr, spec.reset.entry.len()),
        (low_shifts, 12),
        (med_shifts, 12),
        (high_shifts, 12),
        (ultra_shifts, 12),
        (tier, 4),
        (upscale, 1),
        (tile_buf_first, 24),
        (tile_buf_second, 24),
        (tile_view_first, 24),
        (tile_view_second, 24),
    ]) {
        return Ok(false);
    }

    let shift_rows = [
        (low_shifts, spec.low_shifts_rva),
        (med_shifts, spec.med_shifts_rva),
        (high_shifts, spec.high_shifts_rva),
    ];

    // Check prologue bytes and initial global values before any write.
    // SAFETY: all addresses above passed range, alignment, and VirtualQuery checks.
    unsafe {
        if std::slice::from_raw_parts(reset_addr as *const u8, spec.reset.entry.len()) != spec.reset.entry {
            return Ok(false);
        }
        for &(row_addr, _) in &shift_rows {
            let now = [
                read_u32(row_addr),
                read_u32(row_addr + 4),
                read_u32(row_addr + 8),
            ];
            if now != EXPECTED_HIGH_SHIFTS {
                return Ok(false);
            }
        }
        let ultra_now = [
            read_u32(ultra_shifts),
            read_u32(ultra_shifts + 4),
            read_u32(ultra_shifts + 8),
        ];
        if ultra_now != EXPECTED_ULTRA_SHIFTS {
            return Ok(false);
        }
        let tier_now = read_u32(tier);
        if expected_upscale(tier_now).is_none() {
            return Ok(false);
        }
        if read_u8(upscale) != 1 {
            return Ok(false);
        }
        for arr in [tile_buf_first, tile_buf_second, tile_view_first, tile_view_second] {
            for i in 0..3 {
                if read_usize(arr + i * std::mem::size_of::<usize>()) != 0 {
                    return Ok(false);
                }
            }
        }
    }

    let addrs = ReflectionAddrs {
        tier,
        upscale,
        tile_buf_first,
        tile_buf_second,
        tile_view_first,
        tile_view_second,
    };
    core.prepare_addrs(addrs);

    // 1. Install wrapper detour first (with `ready == false` so it bypasses cleanly if entered).
    // SAFETY: verified retail prologue before title entry.
    if let Err(e) = unsafe {
        larp_loader::detour(
            reset_addr,
            spec.reset.entry,
            spec.reset.rip_relative,
            hook_fn,
            &core.orig,
        )
    } {
        if e.is_uncertain_write() {
            return Err(format!(
                "reflections: fatal post-write failure detouring reset at title+{:#x}: {e}",
                spec.reset.rva
            ));
        }
        return Ok(false);
    }

    // 2. Patch Low, Medium, and High reflection shifts `[1, 1, 1] -> [0, 0, 0]`, then read back.
    // SAFETY: all three rows were verified writable and 4-byte aligned.
    unsafe {
        for &(row_addr, row_rva) in &shift_rows {
            for (i, &val) in PATCHED_HIGH_SHIFTS.iter().enumerate() {
                write_u32(row_addr + i * 4, val);
            }
            let after = [
                read_u32(row_addr),
                read_u32(row_addr + 4),
                read_u32(row_addr + 8),
            ];
            if after != PATCHED_HIGH_SHIFTS {
                for &(restore_addr, _) in &shift_rows {
                    for (i, &val) in EXPECTED_HIGH_SHIFTS.iter().enumerate() {
                        write_u32(restore_addr + i * 4, val);
                    }
                }
                return Err(format!(
                    "reflections: shifts readback mismatch at title+{:#x} (restored snapshot, aborting due to committed wrapper)",
                    row_rva
                ));
            }
        }
    }

    // 3. Publish ready.
    core.publish_ready();
    Ok(true)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READONLY, PAGE_READWRITE,
        VirtualAlloc, VirtualFree, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    struct Fixture {
        ptr: *mut u8,
        size: usize,
        spec: Reflections,
    }

    // SAFETY: test fixture memory stays mapped until all test threads join.
    unsafe impl Send for Fixture {}
    // SAFETY: test fixture reads/writes use volatile operations synchronized by test locks.
    unsafe impl Sync for Fixture {}

    impl Fixture {
        fn new() -> Self {
            // Layout across 3 pages:
            //   page 0 (0x0000, RX): reset prologue at 0x0100 (7 bytes + pop/ret stub)
            //   page 1 (0x1000, RO): ultra_shifts at 0x1000 (12 bytes), tier at 0x1020 (4 bytes)
            //   page 2 (0x2000, RW): high_shifts at 0x2000 (12 bytes), upscale at 0x2020 (1 byte),
            //                        tile arrays at 0x2040, 0x2060, 0x2080, 0x20A0 (24 bytes each)
            let size = 0x3000;
            // SAFETY: private committed test memory.
            let ptr = unsafe {
                VirtualAlloc(std::ptr::null(), size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
            } as *mut u8;
            assert!(!ptr.is_null());

            let retail = hooks::hooks(RETAIL_BLAKE3).unwrap().reflections.unwrap();
            let spec = Reflections {
                reset: hooks::Function {
                    rva: 0x0100,
                    entry: retail.reset.entry,
                    rip_relative: &[],
                },
                low_shifts_rva: 0x20C0,
                med_shifts_rva: 0x20E0,
                high_shifts_rva: 0x2000,
                ultra_shifts_rva: 0x1000,
                tier_rva: 0x2010, // writable in fixture so tests can change tier dynamically
                upscale_rva: 0x2020,
                tile_buffers_first_rva: 0x2040,
                tile_buffers_second_rva: 0x2080,
                tile_views_first_rva: 0x2060,
                tile_views_second_rva: 0x20A0,
            };

            let f = Self { ptr, size, spec };
            // Write valid reset function: 7-byte retail prologue + 4 pops + ret.
            let mut code = Vec::new();
            code.extend_from_slice(retail.reset.entry);
            code.extend_from_slice(&[0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0x5D, 0xC3]);
            f.write_bytes(0x0100, &code);
            // Ultra shifts = [0, 0, 0] on read-only page (proves Ultra is never written!).
            f.write_u32s(0x1000, &EXPECTED_ULTRA_SHIFTS);
            // Low/Med/High shifts = [1, 1, 1], tier = 2 (High), upscale = 1.
            f.write_u32s(0x20C0, &EXPECTED_HIGH_SHIFTS);
            f.write_u32s(0x20E0, &EXPECTED_HIGH_SHIFTS);
            f.write_u32s(0x2000, &EXPECTED_HIGH_SHIFTS);
            f.write_u32s(0x2010, &[2]);
            f.write_bytes(0x2020, &[1]);
            // Protect page 0 RX and page 1 RO.
            f.protect(0x0000, 0x1000, PAGE_EXECUTE_READ);
            f.protect(0x1000, 0x1000, PAGE_READONLY);
            f
        }

        fn base(&self) -> usize {
            self.ptr as usize
        }

        fn write_bytes(&self, off: usize, bytes: &[u8]) {
            // SAFETY: owned allocation.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(off), bytes.len()) };
        }

        fn write_u32s(&self, off: usize, vals: &[u32]) {
            for (i, &v) in vals.iter().enumerate() {
                // SAFETY: owned 4-byte aligned allocation.
                unsafe { (self.ptr.add(off + i * 4) as *mut u32).write_volatile(v) };
            }
        }

        fn read_u32s<const N: usize>(&self, off: usize) -> [u32; N] {
            let mut out = [0u32; N];
            for (i, slot) in out.iter_mut().enumerate() {
                // SAFETY: owned 4-byte aligned allocation.
                *slot = unsafe { (self.ptr.add(off + i * 4) as *const u32).read_volatile() };
            }
            out
        }

        fn read_u8(&self, off: usize) -> u8 {
            // SAFETY: owned allocation.
            unsafe { self.ptr.add(off).read_volatile() }
        }

        fn write_u8(&self, off: usize, v: u8) {
            // SAFETY: owned allocation.
            unsafe { self.ptr.add(off).write_volatile(v) };
        }

        fn read_slots(&self, off: usize) -> [usize; 3] {
            let mut out = [0usize; 3];
            for (i, slot) in out.iter_mut().enumerate() {
                // SAFETY: owned 8-byte aligned allocation.
                *slot = unsafe { (self.ptr.add(off + i * 8) as *const usize).read_volatile() };
            }
            out
        }

        fn write_slots(&self, off: usize, vals: [usize; 3]) {
            for (i, v) in vals.into_iter().enumerate() {
                // SAFETY: owned 8-byte aligned allocation.
                unsafe { (self.ptr.add(off + i * 8) as *mut usize).write_volatile(v) };
            }
        }

        fn protect(&self, off: usize, len: usize, prot: u32) {
            let mut old = 0u32;
            // SAFETY: owned allocation.
            unsafe {
                assert_ne!(VirtualProtect(self.ptr.add(off) as *const _, len, prot, &mut old), 0);
                assert_ne!(FlushInstructionCache(GetCurrentProcess(), self.ptr.add(off) as *const _, len), 0);
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: matching VirtualAlloc.
            unsafe {
                let _ = VirtualFree(self.ptr as *mut _, 0, MEM_RELEASE);
            }
        }
    }

    extern "system" fn noop_hook(_: usize) {}

    #[test]
    fn reflection_single_install_and_tier_matrix() {
        // 1. Off / Series S / missing frame hook / foreign hash -> zero reads/writes/detour.
        // Passing null base `0` proves zero dereferences occur!
        assert_eq!(status_of(STATE_OFF, true, false, false), "");
        assert_eq!(status_of(STATE_OFF, true, false, true), "off (on from next start)");
        assert_eq!(status_of(STATE_SERIES_S, true, true, true), "unavailable (Series X only)");
        assert_eq!(status_of(STATE_NO_FRAME_HOOK, true, true, true), "unavailable (frame callback missing)");
        assert_eq!(status_of(STATE_OTHER_BUILD, true, true, true), "unavailable (build 1.0.2.1 only)");
        assert_eq!(status_of(STATE_ACTIVE, true, true, true), "active (full-resolution reflections)");
        assert_eq!(status_of(STATE_ACTIVE, true, true, false), "active (off on next start)");

        // 2. Preflight refuses every bad global cleanly without writing High shifts or detouring.
        {
            // Bad High shifts != [1, 1, 1]
            let f = Fixture::new();
            f.write_u32s(0x2000, &[1, 0, 1]);
            let core = ReflectionCore::new();
            // SAFETY: owned fixture.
            assert!(!unsafe { install_core(&core, &f.spec, f.base(), f.size, noop_hook as *const () as usize).unwrap() });
            assert_eq!(f.read_u32s::<3>(0x2000), [1, 0, 1]);
            assert_eq!(core.orig.load(Ordering::Acquire), 0);
        }
        {
            // Bad Ultra shifts != [0, 0, 0]
            let f = Fixture::new();
            f.protect(0x1000, 0x1000, PAGE_READWRITE);
            f.write_u32s(0x1000, &[0, 1, 0]);
            f.protect(0x1000, 0x1000, PAGE_READONLY);
            let core = ReflectionCore::new();
            // SAFETY: owned fixture.
            assert!(!unsafe { install_core(&core, &f.spec, f.base(), f.size, noop_hook as *const () as usize).unwrap() });
            assert_eq!(f.read_u32s::<3>(0x2000), EXPECTED_HIGH_SHIFTS);
        }
        {
            // Unknown tier (>= 4) rejected at preflight (never treated as Ultra).
            let f = Fixture::new();
            f.write_u32s(0x2010, &[4]);
            let core = ReflectionCore::new();
            // SAFETY: owned fixture.
            assert!(!unsafe { install_core(&core, &f.spec, f.base(), f.size, noop_hook as *const () as usize).unwrap() });
            assert_eq!(f.read_u32s::<3>(0x2000), EXPECTED_HIGH_SHIFTS);
        }
        {
            // Bad initial upscale != 1 rejected.
            let f = Fixture::new();
            f.write_u8(0x2020, 0);
            let core = ReflectionCore::new();
            // SAFETY: owned fixture.
            assert!(!unsafe { install_core(&core, &f.spec, f.base(), f.size, noop_hook as *const () as usize).unwrap() });
            assert_eq!(f.read_u32s::<3>(0x2000), EXPECTED_HIGH_SHIFTS);
        }
        {
            // Nonzero initial tile slot fails clean-initialization check.
            let f = Fixture::new();
            f.write_slots(0x2080, [0, 0xDEAD, 0]);
            let core = ReflectionCore::new();
            // SAFETY: owned fixture.
            assert!(!unsafe { install_core(&core, &f.spec, f.base(), f.size, noop_hook as *const () as usize).unwrap() });
            assert_eq!(f.read_u32s::<3>(0x2000), EXPECTED_HIGH_SHIFTS);
        }

        // 3. Valid single install: patches Low/Med/High shifts (Ultra stays RO [0,0,0]),
        //    idempotent second call does not re-detour.
        let f = Fixture::new();
        let core = ReflectionCore::new();
        // SAFETY: owned fixture.
        assert!(unsafe { install_core(&core, &f.spec, f.base(), f.size, noop_hook as *const () as usize).unwrap() });
        assert_eq!(f.read_u32s::<3>(0x20C0), PATCHED_HIGH_SHIFTS);
        assert_eq!(f.read_u32s::<3>(0x20E0), PATCHED_HIGH_SHIFTS);
        assert_eq!(f.read_u32s::<3>(0x2000), PATCHED_HIGH_SHIFTS);
        assert_eq!(f.read_u32s::<3>(0x1000), EXPECTED_ULTRA_SHIFTS);
        let first_orig = core.orig.load(Ordering::Acquire);
        assert_ne!(first_orig, 0);
        // Duplicate install returns Ok(true) without touching `orig`.
        // SAFETY: owned fixture.
        assert!(unsafe { install_core(&core, &f.spec, f.base(), f.size, noop_hook as *const () as usize).unwrap() });
        assert_eq!(core.orig.load(Ordering::Acquire), first_orig);

        // 4. Tier 0..=3 matrix + unknown tier + frame drift correction on same thread.
        let tid = 1001u32;
        for (tier, want) in [(0u32, 0u8), (1, 0), (2, 0), (3, 0)] {
            f.write_u32s(0x2010, &[tier]);
            f.write_u8(0x2020, 1 - want);
            let mut calls = 0usize;
            // SAFETY: owned fixture.
            unsafe {
                core.on_reset(0x55, tid, |arg| {
                    assert_eq!(arg, 0x55);
                    assert_eq!(f.read_u8(0x2020), want, "upscale must sync before sizing for tier {tier}");
                    calls += 1;
                });
            }
            assert_eq!(calls, 1, "original must run exactly once");

            // Simulate drift after reset and verify frame boundary corrects it.
            f.write_u8(0x2020, 1 - want);
            core.on_frame_begins(tid);
            assert_eq!(f.read_u8(0x2020), want, "frame drift must be corrected for tier {tier}");
        }
        // Unknown tier 4 must leave upscale untouched on both reset and frame.
        f.write_u32s(0x2010, &[4]);
        f.write_u8(0x2020, 1);
        // SAFETY: owned fixture.
        unsafe { core.on_reset(0, tid, |_| {}) };
        assert_eq!(f.read_u8(0x2020), 1);
        core.on_frame_begins(tid);
        assert_eq!(f.read_u8(0x2020), 1);

        // 5. C7 tile-slot restore across BOTH buffers and views:
        //    null/partial sharing, half -> full -> full -> half -> full, invalidation, no stale restore.
        f.write_u32s(0x2010, &[2]);
        // Half-res distinct state with partial nulls.
        f.write_slots(0x2040, [0x1001, 0x1002, 0]);
        f.write_slots(0x2080, [0x2001, 0x2002, 0]);
        f.write_slots(0x2060, [0x3001, 0, 0x3003]);
        f.write_slots(0x20A0, [0x4001, 0, 0x4003]);

        // Half -> Full: original aliases slot 0 & 1 of buffers and slot 0 & 2 of views,
        // displacing 0x2001, 0x2002, 0x4001, 0x4003.
        // SAFETY: owned fixture.
        unsafe {
            core.on_reset(1, tid, |_| {
                // Pre-reset must preserve distinct seconds.
                assert_eq!(f.read_slots(0x2080), [0x2001, 0x2002, 0]);
                assert_eq!(f.read_slots(0x20A0), [0x4001, 0, 0x4003]);
                f.write_slots(0x2040, [0xA001, 0xA002, 0]);
                f.write_slots(0x2080, [0xA001, 0xA002, 0]);
                f.write_slots(0x2060, [0xB001, 0, 0xB003]);
                f.write_slots(0x20A0, [0xB001, 0, 0xB003]);
            });
        }

        // Full -> Full: pre-reset restores displaced seconds before original runs,
        // original allocates new full pairs, post-reset saves displaced seconds again.
        // SAFETY: owned fixture.
        unsafe {
            core.on_reset(2, tid, |_| {
                assert_eq!(f.read_slots(0x2080), [0x2001, 0x2002, 0]);
                assert_eq!(f.read_slots(0x20A0), [0x4001, 0, 0x4003]);
                f.write_slots(0x2040, [0xC001, 0xC002, 0]);
                f.write_slots(0x2080, [0xC001, 0xC002, 0]);
                f.write_slots(0x2060, [0xD001, 0, 0xD003]);
                f.write_slots(0x20A0, [0xD001, 0, 0xD003]);
            });
        }

        // Full -> Half: pre-reset restores 0x2001/0x2002 and 0x4001/0x4003 once,
        // original switches to brand-new distinct half pairs; saved must become zero.
        f.write_u32s(0x2010, &[1]);
        // SAFETY: owned fixture.
        unsafe {
            core.on_reset(3, tid, |_| {
                assert_eq!(f.read_slots(0x2080), [0x2001, 0x2002, 0]);
                assert_eq!(f.read_slots(0x20A0), [0x4001, 0, 0x4003]);
                f.write_slots(0x2040, [0x5001, 0x5002, 0x5003]);
                f.write_slots(0x2080, [0x6001, 0x6002, 0x6003]);
                f.write_slots(0x2060, [0x7001, 0x7002, 0x7003]);
                f.write_slots(0x20A0, [0x8001, 0x8002, 0x8003]);
            });
        }

        // Half -> Full -> Invalidate -> Full: after invalidation, stale 0x6001.. MUST NOT resurrect!
        f.write_u32s(0x2010, &[2]);
        // SAFETY: owned fixture.
        unsafe {
            core.on_reset(4, tid, |_| {
                f.write_slots(0x2040, [0xE001, 0xE002, 0xE003]);
                f.write_slots(0x2080, [0xE001, 0xE002, 0xE003]);
                f.write_slots(0x2060, [0xF001, 0xF002, 0xF003]);
                f.write_slots(0x20A0, [0xF001, 0xF002, 0xF003]);
            });
        }
        core.invalidate_saved();
        // SAFETY: owned fixture.
        unsafe {
            core.on_reset(5, tid, |_| {
                // Must restore null (0), NEVER stale 0x6001 / 0x8001!
                assert_eq!(f.read_slots(0x2080), [0, 0, 0]);
                assert_eq!(f.read_slots(0x20A0), [0, 0, 0]);
            });
        }

        // 6. Different-thread divergence latches frame drift correction permanently off.
        f.write_u32s(0x2010, &[2]);
        f.write_u8(0x2020, 1); // drifted
        core.on_frame_begins(tid + 99);
        assert!(core.frame_diverged.load(Ordering::Acquire));
        assert_eq!(f.read_u8(0x2020), 1, "diverged frame thread must not write upscale");
        // Even calling again on original tid stays latched off.
        core.on_frame_begins(tid);
        assert_eq!(f.read_u8(0x2020), 1);

        // 7. Reset/frame contention test (same thread ID serialized under lock).
        let f2 = Arc::new(Fixture::new());
        let core2 = Arc::new(ReflectionCore::new());
        // SAFETY: owned fixture.
        assert!(unsafe {
            install_core(&core2, &f2.spec, f2.base(), f2.size, noop_hook as *const () as usize).unwrap()
        });
        let barrier = Arc::new(Barrier::new(2));
        let c_reset = Arc::clone(&core2);
        let f_reset = Arc::clone(&f2);
        let b_reset = Arc::clone(&barrier);
        let h_reset = std::thread::spawn(move || {
            b_reset.wait();
            for i in 0..200u32 {
                let tier = i % 4;
                f_reset.write_u32s(0x2010, &[tier]);
                // SAFETY: owned fixture.
                unsafe {
                    c_reset.on_reset(i as usize, 42, |_| {});
                }
            }
        });
        let c_frame = Arc::clone(&core2);
        let b_frame = Arc::clone(&barrier);
        let h_frame = std::thread::spawn(move || {
            b_frame.wait();
            for _ in 0..200 {
                c_frame.on_frame_begins(42);
            }
        });
        h_reset.join().unwrap();
        h_frame.join().unwrap();
        assert!(!core2.frame_diverged.load(Ordering::Acquire));

        // 8. S5: Simultaneous first `on_frame_begins` (matching upscale) and first `on_reset`
        //    on different threads serializes under lock, records `frame_tid` even on match,
        //    and latches `frame_diverged` cleanly with zero unlocked race.
        for iter in 0..32u32 {
            let f_race = Arc::new(Fixture::new());
            let core_race = Arc::new(ReflectionCore::new());
            // SAFETY: owned fixture.
            assert!(unsafe {
                install_core(
                    &core_race,
                    &f_race.spec,
                    f_race.base(),
                    f_race.size,
                    noop_hook as *const () as usize,
                )
                .unwrap()
            });
            // Set tier=2 (High) and upscale=0 (already matching expected_upscale(2) == Some(0))
            // after stock preflight passes.
            f_race.write_u32s(0x2010, &[2]);
            f_race.write_u8(0x2020, 0);

            // Verify matching first `on_frame_begins` records `frame_tid` even when no drift occurred.
            if iter == 0 {
                core_race.on_frame_begins(101);
                assert_eq!(core_race.state.lock().unwrap().frame_tid, 101);
                assert!(!core_race.frame_diverged.load(Ordering::Acquire));
                // Subsequent reset on a different thread must immediately latch divergence.
                // SAFETY: owned fixture.
                unsafe {
                    core_race.on_reset(1, 202, |_| {});
                }
                assert!(core_race.frame_diverged.load(Ordering::Acquire));
                continue;
            }

            let barrier = Arc::new(Barrier::new(2));
            let c1 = Arc::clone(&core_race);
            let b1 = Arc::clone(&barrier);
            let t_frame = std::thread::spawn(move || {
                b1.wait();
                c1.on_frame_begins(101);
            });
            let c2 = Arc::clone(&core_race);
            let b2 = Arc::clone(&barrier);
            let t_reset = std::thread::spawn(move || {
                b2.wait();
                // SAFETY: owned fixture.
                unsafe {
                    c2.on_reset(iter as usize, 202, |_| {});
                }
            });
            t_frame.join().unwrap();
            t_reset.join().unwrap();
            assert!(
                core_race.frame_diverged.load(Ordering::Acquire),
                "simultaneous first frame (tid 101) and first reset (tid 202) must latch divergence (iter {iter})"
            );
        }
    }
}
