//! Live in-game benchmark HUD pill (`LARP_BENCH_ROUTE`).
//!
//! Zero overhead when inactive: [`current`] and [`is_active`] check a single
//! `AtomicBool` and never touch [`SNAPSHOT`] while no route is running. When a
//! route is active, the runner pushes lightweight snapshots at ~4–10 Hz (or on
//! phase changes) to a below-normal background worker thread that paints an
//! obsidian/cobalt pill into the dedicated [`super::Place::Bench`] slot
//! (bottom-center, clear of F10 menu, F9 HUD, and pipeline warm banner).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

use super::PaintedStrip;

/// Displayed phase of an active benchmark route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BenchHudPhase {
    WaitFadeIn,
    Settle,
    Warmup,
    Sampling,
    Done,
}

impl BenchHudPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::WaitFadeIn => "WAIT",
            Self::Settle => "SETTLE",
            Self::Warmup => "WARMUP",
            Self::Sampling => "SAMPLING",
            Self::Done => "DONE",
        }
    }
}

/// Lightweight status snapshot rendered into the in-game benchmark pill.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchHudSnapshot {
    pub route_name: String,
    /// 1-based current zone index (`0` before the first zone starts).
    pub zone_index: usize,
    pub zone_count: usize,
    pub zone_name: String,
    pub phase: BenchHudPhase,
    /// Progress within the active phase (`0.0..=100.0`).
    pub progress_pct: f32,
    /// Running zone average FPS while sampling (or `None` before samples exist).
    pub running_fps: Option<f64>,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static SNAPSHOT: Mutex<Option<BenchHudSnapshot>> = Mutex::new(None);
static WORKER: Mutex<Option<SyncSender<(BenchHudSnapshot, (u32, u32))>>> = Mutex::new(None);

/// Returns whether a benchmark HUD pill is currently active.
#[inline]
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Returns the latest benchmark HUD snapshot, or `None` immediately when inactive
/// (never locking [`SNAPSHOT`] when `LARP_BENCH_ROUTE` is unset).
#[inline]
pub fn current() -> Option<BenchHudSnapshot> {
    if !ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Formats the route/zone label (e.g. `3/6 coast`, or the route name when no zone is active).
pub fn format_zone_label(snap: &BenchHudSnapshot) -> String {
    if snap.zone_count > 0 && snap.zone_index > 0 {
        format!("{}/{} {}", snap.zone_index, snap.zone_count, snap.zone_name)
    } else if !snap.route_name.is_empty() {
        snap.route_name.clone()
    } else {
        "route".to_owned()
    }
}

/// Formats the phase label with integer progress percentage (e.g. `SAMPLING 62%`).
pub fn format_phase_label(snap: &BenchHudSnapshot) -> String {
    match snap.phase {
        BenchHudPhase::WaitFadeIn => "WAIT".to_owned(),
        BenchHudPhase::Done => "DONE 100%".to_owned(),
        BenchHudPhase::Settle | BenchHudPhase::Warmup | BenchHudPhase::Sampling => {
            let pct = if snap.progress_pct.is_finite() {
                snap.progress_pct.clamp(0.0, 100.0).round() as u32
            } else {
                0
            };
            format!("{} {pct}%", snap.phase.label())
        }
    }
}

/// Formats running FPS with one decimal place using tabular numerals (`--.-` when unavailable).
pub fn format_fps_label(running_fps: Option<f64>) -> String {
    running_fps
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or_else(|| "--.-".to_owned(), |v| format!("{v:.1}"))
}

/// Publishes a fresh benchmark HUD snapshot and submits it non-blockingly to the
/// background painting worker so the title's script thread is never stalled.
pub fn update(snapshot: BenchHudSnapshot) {
    *SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot.clone());
    ACTIVE.store(true, Ordering::Release);
    let output = super::painted::output();
    let mut held = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_none() {
        *held = spawn_worker();
    }
    if let Some(tx) = held.as_ref() {
        match tx.try_send((snapshot, output)) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => *held = None,
        }
    }
}

/// Hides the benchmark HUD pill, drops the background worker, and resets the
/// fast-path atomic flag so steady play pays zero cost afterwards.
pub fn clear() {
    ACTIVE.store(false, Ordering::Release);
    *SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let mut held = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    *held = None;
    super::hide_bench();
}

/// Renders one benchmark pill directly into a straight-alpha [`PaintedStrip`].
pub fn render_pill_strip(snap: &BenchHudSnapshot, output: (u32, u32)) -> Option<Arc<PaintedStrip>> {
    super::painted::render_bench_strip(snap, output)
}

fn spawn_worker() -> Option<SyncSender<(BenchHudSnapshot, (u32, u32))>> {
    let (to, from) = std::sync::mpsc::sync_channel::<(BenchHudSnapshot, (u32, u32))>(1);
    std::thread::Builder::new()
        .name("larp-bench-hud".into())
        .spawn(move || paint_loop(from))
        .ok()
        .map(|_| to)
}

fn paint_loop(from: Receiver<(BenchHudSnapshot, (u32, u32))>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: lowering our own worker thread priority so HUD rasterization
        // never preempts title/render threads during benchmarking.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
    while let Ok(mut item) = from.recv() {
        while let Ok(newer) = from.try_recv() {
            item = newer;
        }
        if !ACTIVE.load(Ordering::Acquire) {
            continue;
        }
        let Some(strip) = render_pill_strip(&item.0, item.1) else {
            continue;
        };
        let held = WORKER.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_some() && ACTIVE.load(Ordering::Acquire) {
            let painter: super::Painter = Arc::new(move |w, h| {
                (strip.width > 0 && strip.height > 0 && strip.width <= w && strip.height <= h)
                    .then(|| Arc::clone(&strip))
            });
            super::show_painted_bench(painter);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_fast_path_returns_none() {
        clear();
        assert!(!is_active());
        assert_eq!(current(), None);
    }

    #[test]
    fn phase_and_zone_formatting_matches_pill_spec() {
        let mut snap = BenchHudSnapshot {
            route_name: "virage-reference".to_owned(),
            zone_index: 3,
            zone_count: 6,
            zone_name: "coast".to_owned(),
            phase: BenchHudPhase::Settle,
            progress_pct: 42.4,
            running_fps: None,
        };
        assert_eq!(format_zone_label(&snap), "3/6 coast");
        assert_eq!(format_phase_label(&snap), "SETTLE 42%");
        assert_eq!(format_fps_label(snap.running_fps), "--.-");

        snap.phase = BenchHudPhase::Warmup;
        snap.progress_pct = 80.0;
        assert_eq!(format_phase_label(&snap), "WARMUP 80%");

        snap.phase = BenchHudPhase::Sampling;
        snap.progress_pct = 66.6;
        snap.running_fps = Some(61.42);
        assert_eq!(format_phase_label(&snap), "SAMPLING 67%");
        assert_eq!(format_fps_label(snap.running_fps), "61.4");

        snap.phase = BenchHudPhase::Done;
        snap.progress_pct = 100.0;
        assert_eq!(format_phase_label(&snap), "DONE 100%");

        snap.zone_index = 0;
        assert_eq!(format_zone_label(&snap), "virage-reference");
    }

    #[test]
    fn render_pill_strip_produces_valid_rgba_centered_strip() {
        let snap = BenchHudSnapshot {
            route_name: "virage-reference".to_owned(),
            zone_index: 3,
            zone_count: 6,
            zone_name: "coast".to_owned(),
            phase: BenchHudPhase::Sampling,
            progress_pct: 55.0,
            running_fps: Some(62.8),
        };
        for output in [(1920, 1080), (2560, 1440), (1280, 720)] {
            let strip = render_pill_strip(&snap, output).expect("bench pill strip");
            assert!(strip.width > 0 && strip.width <= output.0);
            assert!(strip.height > 0 && strip.height <= output.1);
            assert!(strip.centered_x);
            assert_eq!(strip.pixels.len(), (strip.width * strip.height) as usize);
            assert!(strip.pixels.iter().any(|p| p[3] > 150));
        }
    }
}
