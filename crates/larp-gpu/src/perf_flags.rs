//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set LARP_OPT_COPY_BATCH=0 ` in a
/// `.cmd` keeps the space, and the switch must still turn the path off.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// Bitmask constants for `LARP_COPY_ENGINE`.
const COPY_ENGINE_MIPS: u8 = 1;
const COPY_ENGINE_BACK: u8 = 2;
const COPY_ENGINE_EARLY: u8 = 4;

/// Tests: 1 off, 2 all (`mips | back`), 3 early (`mips | early`), 4 mips, 5 back, 0 env.
#[cfg(test)]
pub(crate) static COPY_ENGINE_TEST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Parses `LARP_COPY_ENGINE` for a host that is (or is not) native Windows Intel:
/// - `0` / `off`: disabled (0)
/// - `mips` / `1` / `on`: mip handles' unused textures on the copy queue (bit 1)
/// - `back`: copies back behind the lists on a dedicated copy queue (bit 2)
/// - `all`: `mips | back` (bits 1 | 2)
/// - `early`: `mips | early` (bits 1 | 4)
/// - unset / empty / unknown: `early` (bits 1 | 4) only on confirmed discrete
///   native Windows Intel (`is_intel() && !on_wine() && uma == Some(false)`),
///   disabled (0) on Intel UMA, pre-init (`None`), NVIDIA/AMD, and Wine.
fn copy_engine_bits_for(
    value: Option<&std::ffi::OsStr>,
    is_native_intel: bool,
    uma: Option<bool>,
) -> u8 {
    match value.and_then(|v| v.to_str()).map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("0") | Some("off") => 0,
        Some("back") => COPY_ENGINE_BACK,
        Some("all") => COPY_ENGINE_MIPS | COPY_ENGINE_BACK,
        Some("early") => COPY_ENGINE_MIPS | COPY_ENGINE_EARLY,
        Some("mips") | Some("1") | Some("on") => COPY_ENGINE_MIPS,
        _ if is_native_intel && matches!(uma, Some(false)) => COPY_ENGINE_MIPS | COPY_ENGINE_EARLY,
        _ => 0,
    }
}

/// `LARP_COPY_ENGINE`: parses the env var once, falling back to the host's
/// native Windows Intel default when unset/empty so querying before adapter
/// discovery cannot freeze the default to 0.
fn copy_engine_bits() -> u8 {
    #[cfg(test)]
    match COPY_ENGINE_TEST.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return 0,
        2 => return COPY_ENGINE_MIPS | COPY_ENGINE_BACK,
        3 => return COPY_ENGINE_MIPS | COPY_ENGINE_EARLY,
        4 => return COPY_ENGINE_MIPS,
        5 => return COPY_ENGINE_BACK,
        _ => {}
    }
    static EXPLICIT: OnceLock<Option<u8>> = OnceLock::new();
    let explicit = *EXPLICIT.get_or_init(|| {
        let raw = std::env::var_os("LARP_COPY_ENGINE")?;
        let text = raw.to_str()?.trim();
        if text.is_empty() {
            return None;
        }
        let bits = copy_engine_bits_for(Some(raw.as_os_str()), false, None);
        tracing::info!(
            value = text,
            mips = bits & COPY_ENGINE_MIPS != 0,
            back = bits & COPY_ENGINE_BACK != 0,
            early = bits & COPY_ENGINE_EARLY != 0,
            "perf: copy engine override (LARP_COPY_ENGINE)"
        );
        Some(bits)
    });
    if let Some(bits) = explicit {
        return bits;
    }
    let intel = crate::host::is_intel();
    let uma = if intel { crate::host::uma_known() } else { None };
    let bits = copy_engine_bits_for(None, intel, uma);
    static LOGGED_DEFAULT: OnceLock<u8> = OnceLock::new();
    if intel {
        if let Some(is_uma) = uma {
            let _ = LOGGED_DEFAULT.get_or_init(|| {
                if is_uma {
                    tracing::info!(
                        mips = false,
                        back = false,
                        early = false,
                        "perf: copy_engine=off (intel uma; LARP_COPY_ENGINE overrides)"
                    );
                } else {
                    tracing::info!(
                        mips = bits & COPY_ENGINE_MIPS != 0,
                        back = bits & COPY_ENGINE_BACK != 0,
                        early = bits & COPY_ENGINE_EARLY != 0,
                        "perf: copy_engine=early (default on discrete Windows Intel; LARP_COPY_ENGINE=0/off disables)"
                    );
                }
                bits
            });
        }
    }
    bits
}

/// Any work on the copy engine ([`copy_engine_bits`]).
#[inline]
pub(crate) fn copy_engine() -> bool {
    copy_engine_bits() != 0
}

/// The mip handles' uploads into unused textures on the copy queue ([`copy_engine_bits`]).
#[inline]
pub(crate) fn copy_engine_mips() -> bool {
    copy_engine_bits() & COPY_ENGINE_MIPS != 0
}

/// The mip uploads sent at the end of the submission before the one that
/// takes them (`LARP_COPY_ENGINE=early`, [`copy_engine_bits`]).
#[inline]
pub(crate) fn copy_engine_early() -> bool {
    copy_engine_bits() & COPY_ENGINE_EARLY != 0
}

/// The copies back's texture copies through a copy queue ([`copy_engine_bits`]).
#[inline]
pub(crate) fn copy_engine_back() -> bool {
    copy_engine_bits() & COPY_ENGINE_BACK != 0
}

#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_FAST_HEAP_TABLES", "fast heap table cache")
}

#[inline]
pub(crate) fn opt_copy_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

#[inline]
pub(crate) fn opt_view_mirror() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

#[inline]
pub(crate) fn opt_list_reuse() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}

#[inline]
pub(crate) fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}

/// Whether to install the title's native fence wait detour on supported builds.
pub fn opt_fence_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_FENCE_WAIT", "title fence wait")
}

#[inline]
pub(crate) fn opt_skip_untouched_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_SKIP_UNTOUCHED_LISTS",
        "skip submitting untouched title command lists",
    )
}

#[cfg(test)]
mod tests {
    use super::flag_on;
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(
                !flag_on(Some(OsStr::new(v))),
                "{v:?} should turn the flag off"
            );
        }
    }

    #[test]
    fn copy_engine_defaults_early_on_discrete_intel_and_off_elsewhere() {
        use super::{COPY_ENGINE_BACK, COPY_ENGINE_EARLY, COPY_ENGINE_MIPS, copy_engine_bits_for};
        // Discrete native Windows Intel (e.g. Arc B580 / A750 / A770): early on by default.
        assert_eq!(copy_engine_bits_for(None, true, Some(false)), COPY_ENGINE_MIPS | COPY_ENGINE_EARLY);
        assert_eq!(
            copy_engine_bits_for(Some(OsStr::new("")), true, Some(false)),
            COPY_ENGINE_MIPS | COPY_ENGINE_EARLY
        );
        // Intel UMA (e.g. Lunar Lake Arc 130V) and pre-init None: off by default.
        assert_eq!(copy_engine_bits_for(None, true, Some(true)), 0);
        assert_eq!(copy_engine_bits_for(Some(OsStr::new("")), true, Some(true)), 0);
        assert_eq!(copy_engine_bits_for(None, true, None), 0);
        assert_eq!(copy_engine_bits_for(Some(OsStr::new("")), true, None), 0);
        // Non-Intel (NVIDIA / AMD / Wine): off by default regardless of UMA.
        for uma in [None, Some(false), Some(true)] {
            assert_eq!(copy_engine_bits_for(None, false, uma), 0);
            assert_eq!(copy_engine_bits_for(Some(OsStr::new("")), false, uma), 0);
        }
        // Explicit overrides always win over vendor/UMA defaults.
        for off in ["0", "off", "OFF", " 0 "] {
            for uma in [None, Some(false), Some(true)] {
                assert_eq!(copy_engine_bits_for(Some(OsStr::new(off)), true, uma), 0, "{off:?} {uma:?}");
                assert_eq!(copy_engine_bits_for(Some(OsStr::new(off)), false, uma), 0, "{off:?} {uma:?}");
            }
        }
        for (intel, uma) in [(true, Some(true)), (true, Some(false)), (true, None), (false, Some(false))] {
            assert_eq!(copy_engine_bits_for(Some(OsStr::new("mips")), intel, uma), COPY_ENGINE_MIPS);
            assert_eq!(copy_engine_bits_for(Some(OsStr::new("1")), intel, uma), COPY_ENGINE_MIPS);
            assert_eq!(copy_engine_bits_for(Some(OsStr::new("on")), intel, uma), COPY_ENGINE_MIPS);
            assert_eq!(copy_engine_bits_for(Some(OsStr::new("back")), intel, uma), COPY_ENGINE_BACK);
            assert_eq!(
                copy_engine_bits_for(Some(OsStr::new("all")), intel, uma),
                COPY_ENGINE_MIPS | COPY_ENGINE_BACK
            );
            assert_eq!(
                copy_engine_bits_for(Some(OsStr::new("early")), intel, uma),
                COPY_ENGINE_MIPS | COPY_ENGINE_EARLY
            );
        }
    }
}
