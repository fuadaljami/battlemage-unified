//! When an upscaler's history must restart although the title did not ask:
//! after a pause between dispatches (a loading screen, a menu that stopped
//! the scene) the history shows a scene that is gone, and a dispatch whose
//! jitter equals the last one's means the title's jitter sequence stalled,
//! so the history would accumulate the same samples.
//!
//! Each DLSS, FSR, and XeSS context embeds its own [`HistoryRules`] instance
//! so contexts never leak, alias, or contend on a global map. Adaptive gap
//! thresholds (1000 ms floor, 3x median pace, 3000 ms hard ceiling, 16-sample
//! pace ring) are always on with no env-var switches.

use std::time::{Duration, Instant};

/// The gap by default: a stutter frame keeps its scene, a menu or a
/// loading screen pauses for seconds.
const DEFAULT_GAP: Duration = Duration::from_millis(1000);
/// A gap longer than this always restarts, and is never pushed into the pace
/// ring so a long pause cannot distort subsequent median calculations.
const LONGEST: Duration = Duration::from_millis(3000);
/// How many of a context's last intervals the median is taken of.
const KEPT: usize = 16;
/// A gap under this many medians is the pace of a slow stretch, no pause.
const MEDIANS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    Gap,
    FrozenJitter,
}

#[derive(Clone, Copy)]
struct Last {
    jitter: [f32; 2],
    at: Instant,
    /// The last intervals between dispatches, a ring of `count` at most.
    intervals: [Duration; KEPT],
    count: usize,
}

impl Last {
    fn first(jitter: [f32; 2], at: Instant) -> Self {
        Self {
            jitter,
            at,
            intervals: [Duration::ZERO; KEPT],
            count: 0,
        }
    }

    /// Updates state after a dispatch with `jitter` at `now`.
    /// Multi-second pause gaps (`since > LONGEST`) are excluded from the pace
    /// ring so a menu or loading screen cannot raise the median.
    fn then(mut self, jitter: [f32; 2], now: Instant) -> Self {
        let since = now.saturating_duration_since(self.at);
        if since <= LONGEST {
            self.intervals[self.count % KEPT] = since;
            self.count += 1;
        }
        self.jitter = jitter;
        self.at = now;
        self
    }

    fn median(&self) -> Option<Duration> {
        let n = self.count.min(KEPT);
        let mut kept = self.intervals;
        let kept = &mut kept[..n];
        kept.sort_unstable();
        kept.get(n / 2).copied()
    }
}

/// Whether a pause of `since` after `last` restarts. A pause over [`LONGEST`]
/// always does; otherwise it must exceed [`DEFAULT_GAP`] and be at least
/// [`MEDIANS`] times the recent median interval.
fn paused(last: &Last, since: Duration) -> bool {
    if since > LONGEST {
        return true;
    }
    since > DEFAULT_GAP && last.median().is_none_or(|median| since >= median * MEDIANS)
}

/// The rule for a dispatch after `last`, if one applies.
fn rule(last: Option<Last>, jitter: [f32; 2], now: Instant) -> Option<Why> {
    let last = last?;
    if paused(&last, now.saturating_duration_since(last.at)) {
        return Some(Why::Gap);
    }
    (jitter != [0.0, 0.0] && jitter == last.jitter).then_some(Why::FrozenJitter)
}

/// Previewed history decision for an upscaler dispatch, committed only once
/// the dispatch succeeds (`HistoryRules::commit`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingDispatch {
    jitter: [f32; 2],
    now: Instant,
    why: Option<Why>,
}

impl PendingDispatch {
    pub(crate) fn why(&self) -> Option<Why> {
        self.why
    }
}

/// Per-context upscaler history restart tracker.
#[derive(Default)]
pub(crate) struct HistoryRules {
    last: Option<Last>,
}

impl HistoryRules {
    /// Previews whether history must restart for this dispatch without
    /// mutating state. Call [`Self::commit`] only after the dispatch succeeds
    /// so a failed or skipped dispatch preserves a pending restart.
    pub(crate) fn preview(&self, jitter: [f32; 2], title_reset: bool) -> PendingDispatch {
        self.preview_at(jitter, title_reset, Instant::now())
    }

    fn preview_at(&self, jitter: [f32; 2], title_reset: bool, now: Instant) -> PendingDispatch {
        let why = if title_reset {
            None
        } else {
            rule(self.last, jitter, now)
        };
        PendingDispatch { jitter, now, why }
    }

    /// Commits a previously previewed dispatch after it succeeds.
    pub(crate) fn commit(&mut self, pending: PendingDispatch) {
        self.commit_raw(pending);
        if let Some(why) = pending.why {
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
                tracing::info!(?why, "upscaler: history restarted (said 5 times at most)");
            }
        }
    }

    fn commit_raw(&mut self, pending: PendingDispatch) {
        self.last = Some(match self.last {
            Some(last) => last.then(pending.jitter, pending.now),
            None => Last::first(pending.jitter, pending.now),
        });
    }

    /// Checks whether history must restart for this dispatch and records it.
    /// Does not log a synthetic restart when `title_reset` is already true.
    pub(crate) fn check(&mut self, jitter: [f32; 2], title_reset: bool) -> Option<Why> {
        let pending = self.preview(jitter, title_reset);
        self.commit(pending);
        pending.why
    }

    #[cfg(test)]
    fn check_at(&mut self, jitter: [f32; 2], title_reset: bool, now: Instant) -> Option<Why> {
        let pending = self.preview_at(jitter, title_reset, now);
        self.commit_raw(pending);
        pending.why
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// A context after dispatches at these intervals, and when the last was.
    fn after(intervals: &[u64]) -> (Last, Instant) {
        let mut at = Instant::now();
        let mut last = Last::first([0.25, -0.25], at);
        for &ms in intervals {
            at += MS(ms);
            last = last.then([0.25, -0.25], at);
        }
        (last, at)
    }

    #[test]
    fn rules_and_zero_jitter() {
        let (last, t) = after(&[]);
        let last = Some(last);
        assert_eq!(rule(None, [0.1, 0.1], t), None);
        assert_eq!(rule(last, [0.1, 0.2], t + MS(16)), None);
        assert_eq!(rule(last, [0.25, -0.25], t + MS(16)), Some(Why::FrozenJitter));
        // Zero jitter is a mode (e.g. loading/still frames), not a stall.
        let still = Some(Last::first([0.0, 0.0], t));
        assert_eq!(rule(still, [0.0, 0.0], t + MS(16)), None);
    }

    #[test]
    fn a_single_stutter_keeps_the_history() {
        let (last, t) = after(&[40; 20]);
        assert_eq!(rule(Some(last), [0.1, 0.2], t + MS(300)), None);
        assert_eq!(rule(Some(last), [0.1, 0.2], t + MS(900)), None);
        assert_eq!(rule(Some(last), [0.1, 0.2], t + MS(1100)), Some(Why::Gap));
    }

    #[test]
    fn a_steady_slow_stretch_never_restarts() {
        let (mut last, mut t) = after(&[40; 20]);
        for i in 0..40 {
            t += MS(300);
            let jitter = [0.1, i as f32];
            assert_eq!(rule(Some(last), jitter, t), None);
            last = last.then(jitter, t);
        }
        // Slower than DEFAULT_GAP itself: the pace, under three medians.
        let (last, t) = after(&[1200; 20]);
        assert_eq!(rule(Some(last), [0.1, 0.2], t + MS(1300)), None);
        assert_eq!(rule(Some(last), [0.1, 0.2], t + MS(3100)), Some(Why::Gap));
    }

    #[test]
    fn a_pause_restarts_and_does_not_poison_pace_ring() {
        let (mut last, mut t) = after(&[16; 16]);
        let median_before = last.median();
        assert_eq!(median_before, Some(MS(16)));
        t += MS(5000);
        assert_eq!(rule(Some(last), [0.1, 0.2], t), Some(Why::Gap));
        last = last.then([0.1, 0.2], t);
        assert_eq!(last.median(), median_before, "pause gap must not enter pace ring");
        assert_eq!(last.count, 16);

        // No interval known yet: DEFAULT_GAP alone.
        let (last, t) = after(&[]);
        assert_eq!(rule(Some(last), [0.1, 0.2], t + MS(1100)), Some(Why::Gap));
    }

    #[test]
    fn title_reset_suppresses_synthetic_restart_and_records_state() {
        let mut rules = HistoryRules::default();
        let t = Instant::now();
        assert_eq!(rules.check_at([0.2, 0.3], false, t), None);
        assert_eq!(rules.check_at([0.2, 0.3], true, t + MS(5000)), None);
        assert_eq!(rules.check_at([0.2, 0.3], false, t + MS(5016)), Some(Why::FrozenJitter));
        assert_eq!(rules.check_at([0.4, 0.5], false, t + MS(5032)), None);
    }

    #[test]
    fn failed_dispatch_preserves_pending_restart_until_commit() {
        let mut rules = HistoryRules::default();
        let t = Instant::now();
        let first = rules.preview_at([0.1, 0.2], false, t);
        assert_eq!(first.why(), None);
        rules.commit_raw(first);

        // After a long pause, a failed dispatch must NOT commit state.
        let failed_gap = rules.preview_at([0.3, 0.4], false, t + MS(5000));
        assert_eq!(failed_gap.why(), Some(Why::Gap));
        // Not committed: retry 16 ms later must STILL see the pending Gap.
        let retried = rules.preview_at([0.5, 0.6], false, t + MS(5016));
        assert_eq!(retried.why(), Some(Why::Gap));
        // Also verify a failed title-reset does not consume the pending Gap.
        let failed_title_reset = rules.preview_at([0.7, 0.8], true, t + MS(5032));
        assert_eq!(failed_title_reset.why(), None);
        let retried_after_title = rules.preview_at([0.9, 1.0], false, t + MS(5048));
        assert_eq!(retried_after_title.why(), Some(Why::Gap));

        // Once committed on OK, subsequent normal dispatch does not restart.
        rules.commit_raw(retried_after_title);
        let steady = rules.preview_at([0.11, 0.12], false, t + MS(5064));
        assert_eq!(steady.why(), None);
    }
}
