//! Compute dispatches that may run beside each other on an Intel card
//! (`LARP_DISPATCH_OVERLAP`).
//!
//! On an Arc B570 (driver 32.0.101.9261, Windows) the direct queue runs
//! `Dispatch` calls one after the other whether or not a barrier stands
//! between them: 1,500 dispatches of 5 groups took 59 us each, as long as
//! with a barrier ahead of each, and as long as dispatches of 100 groups.
//! The same work as `ExecuteIndirect` of one dispatch each took 1.3 us. The
//! title's skinning (render phase 58) records 2,000 to 3,700 small dispatches
//! a frame with about 14 barriers among them, and cost 14.6 us a dispatch
//! whatever its size.
//!
//! So a dispatch is recorded as an indirect one, its group counts in the
//! list's scratch memory. What the title orders stays ordered: on that card
//! legacy UAV barriers and global barriers of compute, non-pixel and all
//! work each kept a chain of indirect dispatches in order (none did without).
//! Dispatches the title records with no barrier between them may now overlap,
//! as they may on the console; one that relied on the driver's order would
//! show as wrong output, which is why this is a switch.

use std::sync::{LazyLock, OnceLock};
use windows::core::{Interface, InterfaceRef};
use windows::Win32::Graphics::Direct3D12::{ID3D12CommandSignature, ID3D12Resource};

use crate::host::HostList;

/// The title's render phase that skins characters, as `crate::cardzones` names it.
const SKINNING: &str = "phase 58";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Off,
    /// The dispatches of [`SKINNING`] alone.
    Skinning,
    All,
}

fn mode_for(asked: Option<&str>, intel: bool) -> Mode {
    match asked.map(str::trim) {
        _ if !intel => Mode::Off,
        Some("skinning") => Mode::Skinning,
        Some("1" | "all") => Mode::All,
        _ => Mode::Off,
    }
}

fn asked() -> Option<&'static str> {
    static ASKED: LazyLock<Option<String>> = LazyLock::new(|| std::env::var("LARP_DISPATCH_OVERLAP").ok());
    ASKED.as_deref()
}

fn mode() -> Mode {
    static MODE: LazyLock<Mode> = LazyLock::new(|| {
        let mode = mode_for(asked(), crate::host::is_intel());
        if mode != Mode::Off {
            tracing::info!(?mode, "compute dispatches are recorded as indirect ones, so they may overlap (LARP_DISPATCH_OVERLAP)");
        }
        mode
    });
    *MODE
}

/// Whether the title's render phases must be named for this
/// (`crate::cardzones::title_records`). Asked before there is a host.
pub fn wants_phases() -> bool {
    mode_for(asked(), true) == Mode::Skinning
}

fn is_skinning(phase: &str) -> bool {
    phase.strip_prefix(SKINNING).is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

fn wanted(groups: [u32; 3], mode: Mode) -> bool {
    if groups.contains(&0) {
        return false;
    }
    match mode {
        Mode::Off => false,
        Mode::Skinning => is_skinning(crate::cardzones::phase()),
        Mode::All => true,
    }
}

const PAGE: u64 = 64 << 10;
const SLOT: u64 = 16;

// Recording is single-writer, just like the underlying command list.
// The scratch pool owns every page through retirement, including full pages.
#[derive(Default)]
pub(crate) struct Arena {
    next: std::sync::atomic::AtomicU64,
    base: std::sync::atomic::AtomicU64,
    buffer: std::sync::atomic::AtomicPtr<std::ffi::c_void>,
    data: std::sync::atomic::AtomicPtr<u8>,
}

impl Arena {
    pub(crate) fn reset(&self) {
        self.next.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    fn reserve(&self, refill: impl FnOnce() -> Option<()>) -> Option<u64> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut at = self.next.load(Relaxed);
        if at == 0 || at == PAGE {
            refill()?;
            at = 0;
        }
        self.next.store(at + SLOT, Relaxed);
        Some(at)
    }
}

/// Records a dispatch of `groups` into `list`, which has everything set, as
/// an indirect one. False if it is not one to record so, or cannot be: then
/// nothing was recorded.
pub(crate) fn dispatch(list: &HostList, groups: [u32; 3]) -> bool {
    if !wanted(groups, mode()) || !crate::barriers::direct_list(list) {
        return false;
    }
    const DISPATCH: u32 = windows::Win32::Graphics::Direct3D12::D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH.0 as u32;
    use std::sync::atomic::Ordering::Relaxed;
    static SIGNATURE: OnceLock<Option<ID3D12CommandSignature>> = OnceLock::new();
    let Some(signature) = SIGNATURE.get_or_init(|| crate::draw::host_signature(DISPATCH, 12)) else {
        return false;
    };
    let arena = &list.dispatch_args;
    let Some(at) = arena.reserve(|| {
        let (buffer, base, _, data) = list.scratch_view(PAGE)?;
        arena.buffer.store(buffer.as_raw(), Relaxed);
        arena.base.store(base, Relaxed);
        arena.data.store(data, Relaxed);
        Some(())
    }) else {
        return false;
    };
    // SAFETY: scratch_view lends these pointers until clear or landed handoff,
    // both of which invalidate the cursor. One 12-byte record per aligned slot.
    unsafe {
        let raw = std::ptr::NonNull::new_unchecked(arena.buffer.load(Relaxed));
        let buffer = InterfaceRef::<ID3D12Resource>::from_raw(raw);
        arena.data.load(Relaxed).add(at as usize).cast::<[u32; 3]>().write(groups);
        list.list().ExecuteIndirect(signature, 1, &*buffer, arena.base.load(Relaxed) + at, None, 0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_refills_only_at_page_boundaries_and_reset() {
        let arena = Arena::default();
        for at in (0..PAGE).step_by(SLOT as usize) {
            assert_eq!(arena.reserve(|| (at == 0).then_some(())), Some(at));
        }
        assert_eq!(arena.reserve(|| None), None);
        assert_eq!(arena.reserve(|| Some(())), Some(0));
        arena.reset();
        assert_eq!(arena.reserve(|| None), None);
        assert!(!wanted([1; 3], mode_for(Some("all"), false)));
    }

    #[test]
    fn zero_groups_skip_indirect_dispatch() {
        assert!(wanted([1, 1, 1], Mode::All));
        for groups in [[0, 1, 1], [1, 0, 1], [1, 1, 0]] {
            assert!(!wanted(groups, Mode::All));
        }
    }

    #[test]
    fn dispatches_overlap_only_when_asked_and_on_intel() {
        assert_eq!(mode_for(None, true), Mode::Off);
        assert_eq!(mode_for(Some("0"), true), Mode::Off);
        assert_eq!(mode_for(Some("other"), true), Mode::Off);
        assert_eq!(mode_for(Some(" skinning "), true), Mode::Skinning);
        assert_eq!(mode_for(Some("1"), true), Mode::All);
        assert_eq!(mode_for(Some("all"), true), Mode::All);
        for asked in [None, Some("skinning"), Some("1"), Some("all")] {
            assert_eq!(mode_for(asked, false), Mode::Off);
        }
    }

    #[test]
    fn skinning_is_phase_58_alone() {
        assert!(is_skinning("phase 58"));
        assert!(is_skinning("phase 58: skinning"));
        assert!(!is_skinning("phase 5"));
        assert!(!is_skinning("phase 580"));
        assert!(!is_skinning("outside render phases"));
    }
}
