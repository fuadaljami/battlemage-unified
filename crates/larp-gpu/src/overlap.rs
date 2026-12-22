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

use std::sync::LazyLock;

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

/// Records a dispatch of `groups` into `list`, which has everything set, as
/// an indirect one. False if it is not one to record so, or cannot be: then
/// nothing was recorded.
pub(crate) fn dispatch(list: &HostList, groups: [u32; 3]) -> bool {
    if !wanted(groups, mode()) || !crate::barriers::direct_list(list) {
        return false;
    }
    const DISPATCH: u32 = windows::Win32::Graphics::Direct3D12::D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH.0 as u32;
    let Some(signature) = crate::draw::host_signature(DISPATCH, size_of::<[u32; 3]>() as u32) else {
        return false;
    };
    let Some((buffer, at, _, to)) = list.scratch_view(size_of::<[u32; 3]>() as u64) else {
        return false;
    };
    // SAFETY: 12 bytes of the list's scratch memory, on 256 bytes, which it
    // holds until its reset; an open list with everything set, and a
    // signature that changes no root argument.
    unsafe {
        to.cast::<[u32; 3]>().write(groups);
        list.list().ExecuteIndirect(&signature, 1, &*buffer, at, None, 0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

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
