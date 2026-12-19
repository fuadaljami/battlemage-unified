//! The title's texture streamer admits only so many sharper levels a frame,
//! a limit made for its console's 30 frames a second. Under 30, the textures
//! sharpen that much slower each second, and roads, buildings and cars stay
//! coarse and then pop. Once a second the layer works out how many times the
//! console's rate the frames fall short by, in quarters (4: as the title
//! does, 8: twice, at most 16: four times), and the eligibility detour
//! (`apps/larp` `hooks.rs` `stream_rate`) scales the title's counts by it,
//! so the levels admitted a second stay about the same as at 30 frames.
//! Adapted from Vodka's adaptive mip limits (#1296), here from the measured
//! frame rate. `LARP_STREAM_RATE=0`: the title's own limit.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

/// The title's own limit, in quarters.
pub const NATIVE: u32 = 4;
/// The most: four times the title's limit.
const MOST: u32 = 16;
/// The frame rate the title's limit is made for.
const CONSOLE_FPS: f64 = 30.0;

static ON: AtomicBool = AtomicBool::new(false);
static QUARTERS: AtomicU32 = AtomicU32::new(NATIVE);

/// The eligibility detour is placed: the rate follows the frames from now.
pub fn enable() {
    ON.store(true, Relaxed);
}

/// `LARP_STREAM_RATE`: on unless `0`/`off`.
pub fn wanted(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// The quarters of the title's limit at `fps` frames a second.
pub fn quarters_for(fps: f64) -> u32 {
    if !(fps >= 1.0) {
        return NATIVE;
    }
    ((4.0 * CONSOLE_FPS / fps).round() as u32).clamp(NATIVE, MOST)
}

/// Once a second, with the second's frame rate in the world.
pub(crate) fn second(fps: f64) {
    if !ON.load(Relaxed) {
        return;
    }
    let q = quarters_for(fps);
    let was = QUARTERS.swap(q, Relaxed);
    if was != q {
        tracing::debug!(
            fps,
            quarters = q,
            "texture streaming: the title's per-frame limit times {:.2}",
            f64::from(q) / 4.0
        );
    }
}

/// The scale for this eligibility decision; `None`: the title's own limit.
pub fn scale() -> Option<u32> {
    let q = QUARTERS.load(Relaxed);
    (ON.load(Relaxed) && q > NATIVE).then_some(q)
}

/// A count the title compares with its limit, so that the comparison holds
/// as if the limit were `q` quarters of itself: `count >= floor(limit * q /
/// 4)` exactly when `floor((4 * count + 3) / q) >= limit`. Counts from 2^16
/// on (loading's unbounded limits) pass as they are.
pub fn count(q: u32, count: u32) -> u32 {
    if count >= 1 << 16 { count } else { (4 * count + 3) / q }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scale_follows_the_frame_rate() {
        assert_eq!(quarters_for(30.0), 4);
        assert_eq!(quarters_for(45.0), 4);
        assert_eq!(quarters_for(15.0), 8);
        assert_eq!(quarters_for(10.0), 12);
        assert_eq!(quarters_for(5.0), 16);
        assert_eq!(quarters_for(0.0), 4);
        assert_eq!(quarters_for(f64::NAN), 4);
    }

    #[test]
    fn scaled_counts_match_scaled_limits() {
        for q in 4..=16 {
            for limit in [0u32, 1, 3, 127, 128, 512, 1536, 16383, 1 << 16, 1 << 20] {
                let expected = if limit >= 1 << 16 { limit } else { limit * q / 4 };
                for n in [0, expected.saturating_sub(1), expected, expected + 1] {
                    assert_eq!(count(q, n) >= limit, n >= expected, "{q} {limit} {n}");
                }
            }
        }
    }

    #[test]
    fn the_switch_is_on_unless_turned_off() {
        assert!(wanted(None));
        assert!(!wanted(Some("0")));
        assert!(!wanted(Some("off")));
        assert!(!wanted(Some("false")));
        assert!(!wanted(Some("no")));
        assert!(wanted(Some("1")));
    }
}
