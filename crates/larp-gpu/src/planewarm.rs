//! `LARP_DEPTH_PLANE_WARM` (on unless `=0` / `=off`): the pipelines of the pass
//! that draws a depth plane from its twin (`crate::host::record_plane_pass`)
//! are made on a thread of their own when the host device is made, instead
//! of on the recording thread at their first use. A recording thread that
//! asks for one still being made waits for it; one never started is made
//! where it is asked for, as without the switch.
//!
//! Each kind of twin and depth format has one slot. Every first use is
//! counted as ready, waited for, or made on the asking thread, with the
//! milliseconds, and logged once per slot (switch on or off), so a run
//! without the switch shows what the lazy creations cost.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Whether `LARP_DEPTH_PLANE_WARM` leaves ahead-of-time compilation on:
/// unset or anything other than `0` / `off` (trimmed, case-insensitive).
fn enabled_value(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// Whether the pipelines are made ahead.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| enabled_value(std::env::var_os("LARP_DEPTH_PLANE_WARM").as_deref()))
}

/// The pairs (16-bit steps twin, depth-stencil view format) the pass can
/// meet: a plane twin exists only for depth with stencil, whose view
/// format is D24_UNORM_S8_UINT (45) or D32_FLOAT_S8X24_UINT (20).
pub(crate) const KEYS: [(bool, i32); 4] = [(false, 20), (false, 45), (true, 45), (true, 20)];

/// The slot of a pair, `None` for one outside [`KEYS`].
pub(crate) fn slot_of(steps: bool, format: i32) -> Option<usize> {
    KEYS.iter().position(|&k| k == (steps, format))
}

/// How a first use found its pipeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Found {
    /// Already made.
    Ready,
    /// Another thread was making it; this one waited that long.
    Waited(Duration),
    /// Made on this thread, taking that long.
    MadeHere(Duration),
}

/// The value of `slot`, made with `make` on this thread if no thread has
/// started it, and how it was found.
pub(crate) fn take<T>(slot: &OnceLock<T>, make: impl FnOnce() -> T) -> (&T, Found) {
    if let Some(v) = slot.get() {
        return (v, Found::Ready);
    }
    let start = Instant::now();
    let mut here = false;
    let v = slot.get_or_init(|| {
        here = true;
        make()
    });
    let took = start.elapsed();
    (v, if here { Found::MadeHere(took) } else { Found::Waited(took) })
}

/// Made ahead, ready at first use, waited for, made on the recording
/// thread; then microseconds ahead, waited, made on the recording thread.
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Counts one pipeline made by the warm thread.
pub(crate) fn made_ahead(took: Duration) {
    COUNTS[0].fetch_add(1, Relaxed);
    COUNTS[4].fetch_add(took.as_micros() as u64, Relaxed);
}

/// Counts and logs the first use of the pipeline for `(steps, format)`.
pub(crate) fn first_use(steps: bool, format: i32, found: Found) {
    match found {
        Found::Ready => {
            COUNTS[1].fetch_add(1, Relaxed);
        }
        Found::Waited(d) => {
            COUNTS[2].fetch_add(1, Relaxed);
            COUNTS[5].fetch_add(d.as_micros() as u64, Relaxed);
        }
        Found::MadeHere(d) => {
            COUNTS[3].fetch_add(1, Relaxed);
            COUNTS[6].fetch_add(d.as_micros() as u64, Relaxed);
        }
    }
    let ms = match found {
        Found::Ready => 0.0,
        Found::Waited(d) | Found::MadeHere(d) => d.as_secs_f64() * 1e3,
    };
    tracing::info!(
        steps,
        format,
        "depth plane pipeline first use: {}, {ms:.1} ms on the recording thread; {}",
        match found {
            Found::Ready => "ready",
            Found::Waited(_) => "waited for the warm thread",
            Found::MadeHere(_) => "made here",
        },
        line()
    );
}

/// The proof line: counts and milliseconds so far.
pub(crate) fn line() -> String {
    let c = |i: usize| COUNTS[i].load(Relaxed);
    let ms = |i: usize| c(i) as f64 / 1e3;
    format!(
        "depth plane pipelines (LARP_DEPTH_PLANE_WARM={}): made ahead {} ({:.1} ms on the warm thread), \
         first uses ready {}, waited {} ({:.1} ms), made on the recording thread {} ({:.1} ms)",
        u8::from(on()),
        c(0),
        ms(4),
        c(1),
        c(2),
        ms(5),
        c(3),
        ms(6),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::sync::{Arc, Barrier};

    #[test]
    fn enabled_value_defaults_on_and_honors_zero_or_off() {
        assert!(enabled_value(None));
        assert!(enabled_value(Some(OsStr::new("1"))));
        assert!(enabled_value(Some(OsStr::new("on"))));
        assert!(!enabled_value(Some(OsStr::new("0"))));
        assert!(!enabled_value(Some(OsStr::new("off"))));
        assert!(!enabled_value(Some(OsStr::new(" OFF "))));
    }

    #[test]
    fn keys_have_distinct_slots() {
        for (i, &(steps, format)) in KEYS.iter().enumerate() {
            assert_eq!(slot_of(steps, format), Some(i));
        }
        assert_eq!(slot_of(false, 40), None);
    }

    #[test]
    fn ready_made_here_and_waited() {
        let slot = OnceLock::new();
        let (v, found) = take(&slot, || 7);
        assert_eq!(*v, 7);
        assert!(matches!(found, Found::MadeHere(_)));
        let (v, found) = take(&slot, || unreachable!());
        assert_eq!(*v, 7);
        assert_eq!(found, Found::Ready);

        // A slot another thread is making: the second caller waits, its
        // own maker never runs.
        let slot = Arc::new(OnceLock::new());
        let started = Arc::new(Barrier::new(2));
        let maker = {
            let (slot, started) = (slot.clone(), started.clone());
            std::thread::spawn(move || {
                take(&slot, || {
                    started.wait();
                    std::thread::sleep(Duration::from_millis(50));
                    1
                })
                .1
            })
        };
        started.wait();
        let (v, found) = take(&slot, || 2);
        assert_eq!(*v, 1);
        assert!(
            matches!(found, Found::Waited(d) if d >= Duration::from_millis(20)),
            "{found:?}"
        );
        assert!(matches!(maker.join().unwrap(), Found::MadeHere(_)));
    }
}
