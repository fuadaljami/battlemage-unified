//! Offline shader translation and D3D12 PSO blob warming (`larp warm`).
//!
//! Reuses the exact host D3D12 device initialization (`crate::host::host`),
//! view-limit probing (`crate::descriptor::host::probe_view_limit`), shader
//! cache (`crate::shader_cache`), PR #376 scoped blob store (`super::blobs`),
//! warm manifest (`super::manifest`), and catalog readers (`super::created`)
//! used by `larp run`, so every cached shader and PSO blob matches `larp run`
//! byte-for-byte.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::Shader;
use super::make::Pending;

/// Interval between progress callback notifications while workers run.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
/// Elapsed time without forward progress before the warm watchdog logs a stall warning.
const STALL_WARN_AFTER: Duration = Duration::from_secs(30);
/// Maximum number of slowest active workers included in a stall snapshot.
const STALL_SNAPSHOT_LIMIT: usize = 8;
/// Elapsed time a single pipeline compile may stay in flight before the warm
/// watchdog quarantines it into `warm-bad.txt` as a driver hang.
const PIPELINE_HANG_TIMEOUT: Duration = Duration::from_secs(120);

/// Returns `(total_phys_mb, avail_phys_mb, commit_headroom_mb)` via `GlobalMemoryStatusEx`.
fn memory_status_mb() -> (u64, u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: zeroed `MEMORYSTATUSEX` with `dwLength` initialized to its exact size.
    let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `mem` lives through the call.
    if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
        (mem.ullTotalPhys >> 20, mem.ullAvailPhys >> 20, mem.ullAvailPageFile >> 20)
    } else {
        (0, 0, 0)
    }
}

/// Computes the RAM-safe default worker count matching the launcher's curve.
fn recommended_warm_jobs(total_ram_mb: u64, logical_cores: usize) -> usize {
    let ram_cap = if total_ram_mb <= 12_288 {
        2
    } else if total_ram_mb <= 18_432 {
        4
    } else if total_ram_mb <= 26_624 {
        6
    } else if total_ram_mb <= 36_864 {
        8
    } else {
        12
    };
    let core_cap = if logical_cores >= 4 {
        logical_cores - 1
    } else {
        logical_cores.max(1)
    };
    ram_cap.clamp(1, core_cap)
}

// Detached offline workers own their context until thread exit. Only the
// driver call publishes a timestamp, including on cached-blob retries.
type Slots = Vec<Mutex<Option<(String, Instant)>>>;
thread_local! {
    static OFFLINE: std::cell::RefCell<Option<(Arc<Slots>, usize, String)>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn driver_call<T>(create: impl FnOnce() -> T) -> T {
    OFFLINE.with_borrow(|worker| {
        let _guard = worker.as_ref().map(|(slots, i, key)| {
            InFlightGuard::enter(&slots[*i], key.clone())
        });
        create()
    })
}

#[test]
fn gate_wait_is_never_quarantined() {
    let slots = Arc::new(vec![Mutex::new(None)]);
    OFFLINE.set(Some((slots.clone(), 0, "test".into())));
    let scan = || scan_hung_pipelines(&slots, Instant::now() + PIPELINE_HANG_TIMEOUT,
        PIPELINE_HANG_TIMEOUT, true, 1, &mut HashSet::new()).newly_quarantined.len();
    assert_eq!(scan(), 0);
    driver_call(|| assert_eq!(scan(), 1));
    assert_eq!(scan(), 0);
    OFFLINE.set(None);
}

/// RAII guard tracking one worker's active item for stall diagnostics.
struct InFlightGuard<'a> {
    slot: &'a Mutex<Option<(String, Instant)>>,
}

impl<'a> InFlightGuard<'a> {
    fn enter(slot: &'a Mutex<Option<(String, Instant)>>, key: String) -> Self {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, Instant::now()));
        Self { slot }
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchdogEvent {
    None,
    Stalled { stalled_secs: u64 },
    Resumed { stalled_secs: u64 },
}

/// Pure stall-detection state machine ticked from the existing 200 ms progress loop.
struct StallWatchdog {
    last_done: usize,
    last_progress: Instant,
    last_warn_bucket: u64,
}

impl StallWatchdog {
    fn new(now: Instant) -> Self {
        Self {
            last_done: 0,
            last_progress: now,
            last_warn_bucket: 0,
        }
    }

    fn observe(&mut self, done: usize, total: usize, now: Instant) -> WatchdogEvent {
        if done != self.last_done {
            let event = if self.last_warn_bucket > 0 {
                WatchdogEvent::Resumed {
                    stalled_secs: now.saturating_duration_since(self.last_progress).as_secs(),
                }
            } else {
                WatchdogEvent::None
            };
            self.last_done = done;
            self.last_progress = now;
            self.last_warn_bucket = 0;
            return event;
        }
        if done >= total {
            return WatchdogEvent::None;
        }
        let stalled_secs = now.saturating_duration_since(self.last_progress).as_secs();
        let bucket = stalled_secs / STALL_WARN_AFTER.as_secs();
        if bucket > 0 && bucket > self.last_warn_bucket {
            self.last_warn_bucket = bucket;
            return WatchdogEvent::Stalled { stalled_secs };
        }
        WatchdogEvent::None
    }
}

fn snapshot_in_flight(
    in_flight: &[Mutex<Option<(String, Instant)>>],
    now: Instant,
) -> Vec<(usize, String, u64)> {
    let mut active = Vec::new();
    for (worker, slot) in in_flight.iter().enumerate() {
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((key, started)) = guard.as_ref() {
            active.push((worker, key.clone(), now.saturating_duration_since(*started).as_secs()));
        }
    }
    active.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    active.truncate(STALL_SNAPSHOT_LIMIT);
    active
}

fn report_watchdog(
    stage: &'static str,
    watchdog: &mut StallWatchdog,
    done: usize,
    total: usize,
    in_flight: &[Mutex<Option<(String, Instant)>>],
) {
    let now = Instant::now();
    match watchdog.observe(done, total, now) {
        WatchdogEvent::None => {}
        WatchdogEvent::Stalled { stalled_secs } => {
            let snapshot = snapshot_in_flight(in_flight, now);
            let queued_writes = super::blobs::queued_writes();
            let queued_mb = super::blobs::queued_bytes() >> 20;
            let (_, avail_phys_mb, commit_headroom_mb) = memory_status_mb();
            tracing::warn!(
                stage,
                stalled_secs,
                done,
                total,
                queued_writes,
                queued_mb,
                avail_phys_mb,
                commit_headroom_mb,
                active = ?snapshot,
                "warm: no progress for >=30s"
            );
        }
        WatchdogEvent::Resumed { stalled_secs } => {
            tracing::info!(stage, stalled_secs, done, total, "warm: progress resumed");
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct HangScan {
    /// Pipeline keys newly quarantined on this tick (`(key, elapsed_secs)`).
    newly_quarantined: Vec<(String, u64)>,
    /// `true` when no unstarted work remains and every remaining live worker is
    /// stuck inside the driver on a quarantined pipeline past `timeout`.
    should_escape: bool,
}

fn scan_hung_pipelines(
    in_flight: &[Mutex<Option<(String, Instant)>>],
    now: Instant,
    timeout: Duration,
    no_unstarted: bool,
    left: usize,
    quarantined: &mut HashSet<String>,
) -> HangScan {
    let mut newly_quarantined = Vec::new();
    let mut active_count = 0usize;
    let mut hung_count = 0usize;
    for slot in in_flight {
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((key, started)) = guard.as_ref() {
            active_count += 1;
            let elapsed = now.saturating_duration_since(*started);
            if elapsed >= timeout {
                if quarantined.insert(key.clone()) {
                    newly_quarantined.push((key.clone(), elapsed.as_secs()));
                }
                hung_count += 1;
            }
        }
    }
    let should_escape = no_unstarted && left > 0 && active_count == left && hung_count == left;
    HangScan {
        newly_quarantined,
        should_escape,
    }
}

/// Temporarily raises the blob writer thread to normal priority during Stage 2
/// and restores below-normal priority on drop.
struct WriterPriorityGuard;

impl WriterPriorityGuard {
    fn normal() -> Self {
        super::blobs::set_writer_normal_priority(true);
        Self
    }
}

impl Drop for WriterPriorityGuard {
    fn drop(&mut self) {
        super::blobs::set_writer_normal_priority(false);
    }
}

/// Options controlling offline warming.
#[derive(Clone, Copy, Debug, Default)]
pub struct WarmOptions {
    /// Explicit worker thread count (`--jobs`), or `None` for the default
    /// matching `pipeline::make::worker_count`.
    pub jobs: Option<usize>,
    /// Skip D3D12 PSO blob compilation and only warm translated shaders.
    pub shaders_only: bool,
}

/// Which stage of offline warming a progress update describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarmStage {
    Shaders,
    Pipelines,
}

/// A progress snapshot emitted during [`warm_offline`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmProgress {
    pub stage: WarmStage,
    pub done: usize,
    pub total: usize,
    pub cached: usize,
    /// Freshly translated shaders (when `stage == WarmStage::Shaders`) or
    /// freshly compiled PSO blobs (when `stage == WarmStage::Pipelines`).
    pub built: usize,
    pub failed: usize,
}

/// Summary returned by [`warm_offline`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WarmSummary {
    /// Whether either `created-shaders.bin` or `created-pipelines.bin` existed.
    pub catalog_found: bool,
    pub shaders_done: usize,
    pub shaders_total: usize,
    pub shaders_cached: usize,
    pub shaders_translated: usize,
    pub shaders_failed: usize,
    pub pipelines_done: usize,
    pub pipelines_total: usize,
    pub pipelines_cached: usize,
    pub pipelines_compiled: usize,
    pub pipelines_failed: usize,
    pub cancelled: bool,
    pub elapsed_ms: u64,
}

/// Returns whether `pipelines_dir` contains either `created-shaders.bin` or
/// `created-pipelines.bin`.
pub fn has_catalog(pipelines_dir: &Path) -> bool {
    pipelines_dir.join(super::created::SHADERS_FILE).is_file()
        || pipelines_dir.join(super::created::FILE).is_file()
}

/// Offline warm entry point: translates missing shaders into `shader_cache` and
/// compiles missing D3D12 PSO blobs into the PR #376 scoped `pipeline::blobs`
/// store.
///
/// If neither catalog file exists in `pipelines_dir`, returns immediately with
/// `catalog_found = false` without initializing D3D12.
pub fn warm_offline(
    pipelines_dir: &Path,
    options: WarmOptions,
    cancel: &AtomicBool,
    on_progress: impl Fn(WarmProgress) + Sync,
) -> Result<WarmSummary, String> {
    let began = Instant::now();
    if !has_catalog(pipelines_dir) {
        return Ok(WarmSummary {
            catalog_found: false,
            elapsed_ms: began.elapsed().as_millis() as u64,
            ..WarmSummary::default()
        });
    }

    // Read the catalog files first, resolving every pipeline's shaders to their
    // real stages so Stage 1 populates `Shader::translated` in place for Stage 2.
    let (shaders, mut pipelines, without_shader) = load_catalog(pipelines_dir)
        .map_err(|e| format!("reading pipeline catalog in {}: {e}", pipelines_dir.display()))?;
    if without_shader > 0 {
        tracing::warn!(
            without_shader,
            "warm: some listed pipelines reference shader containers missing from created-shaders.bin"
        );
    }

    // Initialize the exact host D3D12 device and translator host flags used by
    // `larp run` (wave lanes, vendor flags, no_live_quads, static sampler order,
    // PR #376 Windows adapter/driver/PIX identity, vkd3d-proton app cache).
    let Some(_host) = crate::host::host() else {
        return Err("could not initialize host D3D12 device".to_owned());
    };
    // Probe the host view heap limit identically to `larp run`.
    crate::descriptor::host::probe_view_limit();

    let jobs = options
        .jobs
        .unwrap_or_else(|| {
            let (total_ram_mb, _, _) = memory_status_mb();
            let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
            recommended_warm_jobs(total_ram_mb, cores)
        })
        .max(1);
    tracing::info!(
        jobs,
        shaders = shaders.len(),
        pipelines = pipelines.len(),
        shaders_only = options.shaders_only,
        "warm: starting offline warmup"
    );

    // Stage 1: Shader translation into `shader_cache`.
    let shader_stats = warm_shaders(&shaders, jobs, cancel, &on_progress);

    // Stage 2: D3D12 PSO blob compilation into PR #376 scoped `pipeline::blobs`.
    let pipeline_stats = if options.shaders_only || cancel.load(Ordering::Relaxed) {
        StageStats::default()
    } else {
        super::manifest::load();
        if super::blobs::entries_dir().is_none() {
            tracing::warn!(
                "warm: pipeline blobs are not persisted on disk (LARP_PIPELINE_BLOBS=0 or native adapter/driver identity unavailable)"
            );
        }
        // Group pipelines by their primary shader hash so state variants sharing
        // a heavy shader compile back-to-back with warm driver ISA caches.
        let _writer_priority = WriterPriorityGuard::normal();
        pipelines.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        let stats = warm_pipelines(&pipelines, jobs, cancel, &on_progress);
        // Drain every queued blob write to disk BEFORE flushing the warm
        // manifest so the manifest never names an unwritten blob.
        super::blobs::flush_writes();
        if let Some(Err(e)) = super::manifest::flush() {
            tracing::warn!(error = %e, "warm: failed to write pipeline warm manifest");
        }
        stats
    };

    Ok(WarmSummary {
        catalog_found: true,
        shaders_done: shader_stats.done,
        shaders_total: shader_stats.total,
        shaders_cached: shader_stats.cached,
        shaders_translated: shader_stats.built,
        shaders_failed: shader_stats.failed,
        pipelines_done: pipeline_stats.done,
        pipelines_total: pipeline_stats.total,
        pipelines_cached: pipeline_stats.cached,
        pipelines_compiled: pipeline_stats.built,
        pipelines_failed: pipeline_stats.failed,
        cancelled: cancel.load(Ordering::Relaxed),
        elapsed_ms: began.elapsed().as_millis() as u64,
    })
}

enum WarmShader {
    /// Referenced by at least one pipeline in `created-pipelines.bin` (carries
    /// its real stage and caches `Translated` in memory for Stage 2).
    Resolved(Arc<Shader>),
    /// Present in `created-shaders.bin` but not referenced by any pipeline.
    Unreferenced(Arc<[u8]>),
}

#[derive(Default)]
struct StageStats {
    done: usize,
    total: usize,
    cached: usize,
    built: usize,
    failed: usize,
}

fn load_catalog(pipelines_dir: &Path) -> std::io::Result<(Vec<WarmShader>, Vec<Arc<Pending>>, u64)> {
    let shader_bytes = super::created::read_or_empty(&pipelines_dir.join(super::created::SHADERS_FILE))?;
    let (mut stored, _) = super::created::ListedShaders::new(&shader_bytes);

    let list_bytes = super::created::read_or_empty(&pipelines_dir.join(super::created::FILE))?;
    let with_variant = super::created::quads();
    let quad_all = super::make::quad_prewarm();

    let mut states = super::created::GraphicsStates::default();
    let mut seen_keys = HashSet::new();
    let mut pipelines = Vec::new();
    let mut without_shader = 0u64;

    super::created::visit_listed(&list_bytes, |listed| {
        let shaders: Option<Vec<Arc<Shader>>> = listed
            .shaders()
            .iter()
            .map(|&(stage, hash)| stored.resolve(stage, hash))
            .collect();
        let (graphics, described) = listed.graphics_cached(&mut states);
        let Some(shaders) = shaders else {
            without_shader += 1;
            return;
        };
        let base = Arc::new(Pending::new_described(shaders, graphics, described));
        if seen_keys.insert(base.key().to_owned()) {
            let add_quad = base.graphics.as_deref().is_some_and(|g| {
                with_variant.contains(base.key()) || (quad_all && g.takes_quad_mask())
            });
            if add_quad {
                let variant = Arc::new(Pending::quad_of(&base));
                if seen_keys.insert(variant.key().to_owned()) {
                    pipelines.push(variant);
                }
            }
            pipelines.push(base);
        }
    });

    let shaders = stored
        .into_warm_entries()
        .into_iter()
        .filter_map(|(resolved, raw)| match (resolved, raw) {
            (Some(shader), _) => Some(WarmShader::Resolved(shader)),
            (None, Some(bytes)) => Some(WarmShader::Unreferenced(bytes)),
            (None, None) => None,
        })
        .collect();

    Ok((shaders, pipelines, without_shader))
}

fn warm_shaders(
    shaders: &[WarmShader],
    jobs: usize,
    cancel: &AtomicBool,
    on_progress: &(impl Fn(WarmProgress) + Sync),
) -> StageStats {
    let total = shaders.len();
    let (hits_start, _misses_start) = crate::shader_cache::counts();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);

    let snapshot = || -> WarmProgress {
        let d = done.load(Ordering::Relaxed);
        let f = failed.load(Ordering::Relaxed);
        let (hits_now, _) = crate::shader_cache::counts();
        let ok = d.saturating_sub(f);
        let cached = (hits_now.saturating_sub(hits_start) as usize).min(ok);
        let translated = ok.saturating_sub(cached);
        WarmProgress {
            stage: WarmStage::Shaders,
            done: d,
            total,
            cached,
            built: translated,
            failed: f,
        }
    };

    on_progress(snapshot());
    if total == 0 {
        return StageStats::default();
    }

    let worker_count = jobs.min(total);
    let in_flight: Vec<Mutex<Option<(String, Instant)>>> =
        (0..worker_count).map(|_| Mutex::new(None)).collect();
    let remaining = Mutex::new(worker_count);
    let finished = Condvar::new();

    std::thread::scope(|scope| {
        for i in 0..worker_count {
            let next = &next;
            let done = &done;
            let failed = &failed;
            let in_flight = &in_flight;
            let remaining = &remaining;
            let finished = &finished;
            let mut builder = std::thread::Builder::new().name(format!("larp-warm-sh-{i}"));
            if let Some(stack) = super::make::worker_stack() {
                builder = builder.stack_size(stack);
            }
            let spawned = builder.spawn_scoped(scope, move || {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = shaders.get(idx) else { break };
                    let key = match item {
                        WarmShader::Resolved(shader) => format!("{}:{}", shader.stage, shader.hash),
                        WarmShader::Unreferenced(_) => format!("unreferenced:{idx}"),
                    };
                    let _guard = InFlightGuard::enter(&in_flight[i], key);
                    let ok = match item {
                        WarmShader::Resolved(shader) => shader.translated().is_some(),
                        WarmShader::Unreferenced(bytes) => crate::shader_cache::host_shader(bytes).is_ok(),
                    };
                    if !ok {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    done.fetch_add(1, Ordering::Relaxed);
                }
                let mut left = remaining.lock().unwrap_or_else(|e| e.into_inner());
                *left -= 1;
                if *left == 0 {
                    finished.notify_all();
                }
            });
            if spawned.is_err() {
                let mut left = remaining.lock().unwrap_or_else(|e| e.into_inner());
                *left -= 1;
                if *left == 0 {
                    finished.notify_all();
                }
            }
        }

        let mut last_done = 0usize;
        let mut watchdog = StallWatchdog::new(Instant::now());
        let mut left = remaining.lock().unwrap_or_else(|e| e.into_inner());
        while *left > 0 {
            let (guard, _) = finished
                .wait_timeout(left, PROGRESS_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
            left = guard;
            let snap = snapshot();
            report_watchdog("shaders", &mut watchdog, snap.done, snap.total, &in_flight);
            if snap.done != last_done {
                last_done = snap.done;
                on_progress(snap);
            }
        }
    });

    let final_snap = snapshot();
    on_progress(final_snap);
    StageStats {
        done: final_snap.done,
        total: final_snap.total,
        cached: final_snap.cached,
        built: final_snap.built,
        failed: final_snap.failed,
    }
}

enum PipelineOutcome {
    Cached,
    Compiled,
    Failed,
}

fn warm_one_pipeline(p: &Pending) -> PipelineOutcome {
    if super::make::is_bad_key(p.key()) || super::make::left_out(p.shaders()).is_some() {
        return PipelineOutcome::Failed;
    }

    let expected = super::manifest::expected(p.key());
    let decision = super::manifest::warm_decision(
        super::manifest::mode(),
        true,
        expected.is_some(),
        expected.as_deref().is_some_and(super::blobs::on_disk),
    );
    if decision == super::manifest::Warm::Skip {
        return PipelineOutcome::Cached;
    }

    let (graphics, quad) = match p.base() {
        None => (p.graphics.as_deref(), false),
        Some(base) => (base.graphics.as_deref(), true),
    };

    super::make::forget_described();
    let (made, passed) = super::blobs::unless_on_disk_any(|| {
        super::host::HostPipeline::new(p.shaders(), graphics, quad)
    });
    let name = super::blobs::take_last_name();
    let checked = match (decision, expected.as_deref()) {
        (super::manifest::Warm::Verify, Some(expected)) => {
            super::manifest::verified(p.key(), expected, name.as_deref())
        }
        _ => true,
    };

    if passed {
        super::manifest::note(p.key(), name, super::samplers::take_run_own());
        return PipelineOutcome::Cached;
    }
    if let Some(pso) = made {
        super::manifest::note(p.key(), name, super::samplers::take_run_own());
        drop(pso);
        return PipelineOutcome::Compiled;
    }
    if !checked {
        super::manifest::forget(p.key());
    }
    PipelineOutcome::Failed
}

fn warm_pipelines(
    pipelines: &[Arc<Pending>],
    jobs: usize,
    cancel: &AtomicBool,
    on_progress: &(impl Fn(WarmProgress) + Sync),
) -> StageStats {
    let total = pipelines.len();
    let pipelines = Arc::new(pipelines.to_vec());
    let next = Arc::new(AtomicUsize::new(0));
    let cached = Arc::new(AtomicUsize::new(0));
    let compiled = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let worker_cancel = Arc::new(AtomicBool::new(cancel.load(Ordering::Relaxed)));

    let snapshot = || -> WarmProgress {
        let c = cached.load(Ordering::Relaxed);
        let m = compiled.load(Ordering::Relaxed);
        let f = failed.load(Ordering::Relaxed);
        let d = (c + m + f).min(total);
        WarmProgress {
            stage: WarmStage::Pipelines,
            done: d,
            total,
            cached: c,
            built: m,
            failed: f,
        }
    };

    on_progress(snapshot());
    if total == 0 {
        return StageStats::default();
    }

    let worker_count = jobs.min(total);
    let in_flight: Arc<Vec<Mutex<Option<(String, Instant)>>>> = Arc::new(
        (0..worker_count).map(|_| Mutex::new(None)).collect(),
    );
    let done_state = Arc::new((Mutex::new(worker_count), Condvar::new()));

    // Spawn detached worker threads instead of `std::thread::scope` so a thread
    // permanently stuck inside a driver `CreatePipelineState` call cannot block
    // `warm_pipelines` forever on join.
    for i in 0..worker_count {
        let pipelines = Arc::clone(&pipelines);
        let next = Arc::clone(&next);
        let cached = Arc::clone(&cached);
        let compiled = Arc::clone(&compiled);
        let failed = Arc::clone(&failed);
        let worker_cancel = Arc::clone(&worker_cancel);
        let in_flight = Arc::clone(&in_flight);
        let worker_done = Arc::clone(&done_state);
        let mut builder = std::thread::Builder::new().name(format!("larp-warm-pso-{i}"));
        if let Some(stack) = super::make::worker_stack() {
            builder = builder.stack_size(stack);
        }
        let spawned = builder.spawn(move || {
            loop {
                if worker_cancel.load(Ordering::Relaxed) {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(p) = pipelines.get(idx) else { break };
                OFFLINE.set(Some((in_flight.clone(), i, p.key().to_owned())));
                match warm_one_pipeline(p) {
                    PipelineOutcome::Cached => {
                        cached.fetch_add(1, Ordering::Relaxed);
                    }
                    PipelineOutcome::Compiled => {
                        compiled.fetch_add(1, Ordering::Relaxed);
                    }
                    PipelineOutcome::Failed => {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            let (remaining, finished) = &*worker_done;
            let mut left = remaining.lock().unwrap_or_else(|e| e.into_inner());
            *left -= 1;
            if *left == 0 {
                finished.notify_all();
            }
        });
        if spawned.is_err() {
            let (remaining, finished) = &*done_state;
            let mut left = remaining.lock().unwrap_or_else(|e| e.into_inner());
            *left -= 1;
            if *left == 0 {
                finished.notify_all();
            }
        }
    }

    let mut last_done = 0usize;
    let mut watchdog = StallWatchdog::new(Instant::now());
    let mut quarantined = HashSet::new();
    let (remaining, finished) = &*done_state;
    loop {
        let left = remaining.lock().unwrap_or_else(|e| e.into_inner());
        if *left == 0 {
            break;
        }
        let (guard, _) = finished
            .wait_timeout(left, PROGRESS_INTERVAL)
            .unwrap_or_else(|e| e.into_inner());
        let left_count = *guard;
        drop(guard);

        if cancel.load(Ordering::Relaxed) {
            worker_cancel.store(true, Ordering::Relaxed);
        }

        let now = Instant::now();
        let no_unstarted =
            next.load(Ordering::Relaxed) >= total || worker_cancel.load(Ordering::Relaxed);
        let scan = scan_hung_pipelines(
            &in_flight,
            now,
            PIPELINE_HANG_TIMEOUT,
            no_unstarted,
            left_count,
            &mut quarantined,
        );
        for (key, elapsed_secs) in scan.newly_quarantined {
            let recorded = super::make::record_warm_bad_timeout(&key);
            failed.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                pipeline = %key,
                elapsed_secs,
                recorded,
                "warm: driver-hung pipeline exceeded timeout; quarantined in warm-bad.txt"
            );
        }

        let snap = snapshot();
        report_watchdog("pipelines", &mut watchdog, snap.done, snap.total, &in_flight);
        if snap.done != last_done {
            last_done = snap.done;
            on_progress(snap);
        }

        if scan.should_escape {
            worker_cancel.store(true, Ordering::Relaxed);
            tracing::warn!(
                quarantined = quarantined.len(),
                stuck_workers = left_count,
                "warm: all remaining pipeline workers are hung inside the driver; exiting cleanly after quarantining into warm-bad.txt"
            );
            break;
        }
    }

    let final_snap = snapshot();
    on_progress(final_snap);
    StageStats {
        done: final_snap.done,
        total: final_snap.total,
        cached: final_snap.cached,
        built: final_snap.built,
        failed: final_snap.failed,
    }
}

/// Groups pipelines by primary shader (`pixel` > `compute` > `mesh` > `vertex`)
/// so state variants sharing one heavy shader compile consecutively.
fn sort_key(p: &Pending) -> (&str, &str) {
    let primary = ["pixel", "compute", "mesh", "vertex"]
        .into_iter()
        .find_map(|stage| p.shaders().iter().find(|s| s.stage == stage))
        .or_else(|| p.shaders().first())
        .map_or("", |s| s.hash.as_str());
    (primary, p.key())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_empty_catalog_dir_return_clean_zero_work_summary() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("larp-warm-empty-test-{}-{nonce}", std::process::id()));

        let cancel = AtomicBool::new(false);
        let updates = AtomicUsize::new(0);

        // Non-existent directory
        assert!(!has_catalog(&root));
        let summary = warm_offline(&root, WarmOptions::default(), &cancel, |_| {
            updates.fetch_add(1, Ordering::Relaxed);
        })
        .expect("missing catalog dir should succeed cleanly");
        assert!(!summary.catalog_found);
        assert_eq!(summary.shaders_done, 0);
        assert_eq!(summary.shaders_total, 0);
        assert_eq!(summary.pipelines_done, 0);
        assert_eq!(summary.pipelines_total, 0);
        assert_eq!(updates.load(Ordering::Relaxed), 0);

        // Existing empty directory
        std::fs::create_dir_all(&root).unwrap();
        assert!(!has_catalog(&root));
        let summary = warm_offline(&root, WarmOptions::default(), &cancel, |_| {
            updates.fetch_add(1, Ordering::Relaxed);
        })
        .expect("empty catalog dir should succeed cleanly");
        let _ = std::fs::remove_dir_all(&root);
        assert!(!summary.catalog_found);
        assert_eq!(summary.shaders_done, 0);
        assert_eq!(summary.pipelines_done, 0);
        assert_eq!(updates.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn warm_watchdog_fires_at_30s_repeats_at_60s_and_resets_on_progress() {
        let t0 = Instant::now();
        let mut wd = StallWatchdog::new(t0);

        // No warning before 30 s.
        assert_eq!(wd.observe(0, 10, t0 + Duration::from_secs(29)), WatchdogEvent::None);
        // Fires at 30 s, silent until 60 s.
        assert_eq!(
            wd.observe(0, 10, t0 + Duration::from_secs(30)),
            WatchdogEvent::Stalled { stalled_secs: 30 }
        );
        assert_eq!(wd.observe(0, 10, t0 + Duration::from_secs(45)), WatchdogEvent::None);
        // Repeats at 60 s.
        assert_eq!(
            wd.observe(0, 10, t0 + Duration::from_secs(60)),
            WatchdogEvent::Stalled { stalled_secs: 60 }
        );
        // Progress emits Resumed and resets the timer & warning bucket.
        assert_eq!(
            wd.observe(1, 10, t0 + Duration::from_secs(65)),
            WatchdogEvent::Resumed { stalled_secs: 65 }
        );
        assert_eq!(wd.observe(1, 10, t0 + Duration::from_secs(94)), WatchdogEvent::None);
        assert_eq!(
            wd.observe(1, 10, t0 + Duration::from_secs(95)),
            WatchdogEvent::Stalled { stalled_secs: 30 }
        );
        // Completed stage never warns even after long elapsed time.
        assert_eq!(
            wd.observe(10, 10, t0 + Duration::from_secs(100)),
            WatchdogEvent::Resumed { stalled_secs: 35 }
        );
        assert_eq!(wd.observe(10, 10, t0 + Duration::from_secs(200)), WatchdogEvent::None);

        // CLI default worker count matches launcher RAM curve and core reserve.
        assert_eq!(recommended_warm_jobs(0, 16), 2);
        assert_eq!(recommended_warm_jobs(12_288, 16), 2);
        assert_eq!(recommended_warm_jobs(16_384, 16), 4);
        assert_eq!(recommended_warm_jobs(24_576, 16), 6);
        assert_eq!(recommended_warm_jobs(32_768, 16), 8);
        assert_eq!(recommended_warm_jobs(65_536, 16), 12);
        assert_eq!(recommended_warm_jobs(65_536, 8), 7);
        assert_eq!(recommended_warm_jobs(65_536, 4), 3);
        assert_eq!(recommended_warm_jobs(65_536, 2), 2);
        assert_eq!(recommended_warm_jobs(65_536, 0), 1);
    }

    #[test]
    fn hang_watchdog_quarantines_once_and_escapes_when_all_workers_hung() {
        let t0 = Instant::now();
        let timeout = PIPELINE_HANG_TIMEOUT;
        let in_flight = vec![
            Mutex::new(Some(("key-a".to_owned(), t0))),
            Mutex::new(Some(("key-b".to_owned(), t0 + Duration::from_secs(110)))),
        ];
        let mut quarantined = HashSet::new();

        // Below timeout: nothing quarantined, no escape.
        let s = scan_hung_pipelines(
            &in_flight,
            t0 + Duration::from_secs(119),
            timeout,
            true,
            2,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert!(!s.should_escape);

        // Worker 0 crosses timeout while worker 1 is still active and healthy.
        let s = scan_hung_pipelines(
            &in_flight,
            t0 + Duration::from_secs(120),
            timeout,
            true,
            2,
            &mut quarantined,
        );
        assert_eq!(s.newly_quarantined, vec![("key-a".to_owned(), 120)]);
        assert!(!s.should_escape);

        // Repeated scan does not re-quarantine key-a.
        let s = scan_hung_pipelines(
            &in_flight,
            t0 + Duration::from_secs(125),
            timeout,
            true,
            2,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert!(!s.should_escape);

        // Worker 1 clears its slot before decrementing `left`: wait for `left == active_count`.
        *in_flight[1].lock().unwrap() = None;
        let s = scan_hung_pipelines(
            &in_flight,
            t0 + Duration::from_secs(126),
            timeout,
            true,
            2,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert!(!s.should_escape);

        // Unstarted items remain: do not escape yet.
        let s = scan_hung_pipelines(
            &in_flight,
            t0 + Duration::from_secs(126),
            timeout,
            false,
            1,
            &mut quarantined,
        );
        assert!(!s.should_escape);

        // No unstarted items remain and every remaining worker is hung: escape cleanly.
        let s = scan_hung_pipelines(
            &in_flight,
            t0 + Duration::from_secs(126),
            timeout,
            true,
            1,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert!(s.should_escape);

        // Zero remaining workers never triggers escape.
        let s = scan_hung_pipelines(
            &in_flight,
            t0 + Duration::from_secs(126),
            timeout,
            true,
            0,
            &mut quarantined,
        );
        assert!(!s.should_escape);

        // Two workers hung on the same key: quarantined once, escapes cleanly.
        let dup_flight = vec![
            Mutex::new(Some(("key-dup".to_owned(), t0))),
            Mutex::new(Some(("key-dup".to_owned(), t0))),
        ];
        let mut dup_q = HashSet::new();
        let s = scan_hung_pipelines(
            &dup_flight,
            t0 + Duration::from_secs(130),
            timeout,
            true,
            2,
            &mut dup_q,
        );
        assert_eq!(s.newly_quarantined, vec![("key-dup".to_owned(), 130)]);
        assert!(s.should_escape);
    }
}
