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
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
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

/// Per-pipeline job terminal state for CAS-exclusive progress accounting.
const JOB_PENDING: u8 = 0;
const JOB_COMPLETED: u8 = 1;
const JOB_TIMED_OUT: u8 = 2;

/// Claims a job's terminal state on behalf of a finishing worker (`0 -> 1`).
/// Returns `false` if the hang watchdog already timed out the job (`2`).
fn claim_job_completion(state: &AtomicU8) -> bool {
    state
        .compare_exchange(JOB_PENDING, JOB_COMPLETED, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Claims a job's terminal state on behalf of the hang watchdog (`0 -> 2`).
/// Returns `false` if the worker already completed it (`1`) or it timed out earlier (`2`).
fn claim_job_timeout(state: &AtomicU8) -> bool {
    state
        .compare_exchange(JOB_PENDING, JOB_TIMED_OUT, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

// Detached offline workers own their context until thread exit. Only the
// driver call publishes a hang timestamp, including on cached-blob retries;
// `WaitingPermit` marks a worker blocked on `IGC_GATE` without starting the
// hang timer so `scan_hung_pipelines` reads driver + permit state atomically
// from the same per-worker slots.
struct InFlightItem {
    job_idx: usize,
    key: String,
    started: Instant,
}

enum WorkerSlot {
    WaitingPermit,
    DriverCall(InFlightItem),
}

type Slots = Vec<Mutex<Option<WorkerSlot>>>;

struct OfflineWorker {
    slots: Arc<Slots>,
    slot_idx: usize,
    job_idx: usize,
    key: String,
    cancel: Arc<AtomicBool>,
}

thread_local! {
    static OFFLINE: std::cell::RefCell<Option<OfflineWorker>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn offline_cancelled() -> bool {
    OFFLINE.with_borrow(|worker| {
        worker
            .as_ref()
            .is_some_and(|w| w.cancel.load(Ordering::Acquire))
    })
}

/// RAII guard marking the current offline worker slot as waiting on an IGC
/// permit (never quarantined; cleared before `IgcPermit::acquire_with` returns).
pub(super) struct PermitWaitGuard {
    slots: Arc<Slots>,
    slot_idx: usize,
}

impl Drop for PermitWaitGuard {
    fn drop(&mut self) {
        let mut slot = self.slots[self.slot_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if matches!(*slot, Some(WorkerSlot::WaitingPermit)) {
            *slot = None;
        }
    }
}

pub(super) fn enter_permit_wait() -> Option<PermitWaitGuard> {
    OFFLINE.with_borrow(|worker| {
        let w = worker.as_ref()?;
        *w.slots[w.slot_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(WorkerSlot::WaitingPermit);
        Some(PermitWaitGuard {
            slots: Arc::clone(&w.slots),
            slot_idx: w.slot_idx,
        })
    })
}

pub(super) fn driver_call<T>(create: impl FnOnce() -> T) -> T {
    OFFLINE.with_borrow(|worker| {
        let _guard = worker.as_ref().map(|w| {
            InFlightGuard::enter(&w.slots[w.slot_idx], w.job_idx, w.key.clone())
        });
        create()
    })
}

#[test]
fn gate_wait_is_never_quarantined() {
    let slots = Arc::new(vec![Mutex::new(None)]);
    let states = vec![AtomicU8::new(JOB_PENDING)];
    OFFLINE.set(Some(OfflineWorker {
        slots: slots.clone(),
        slot_idx: 0,
        job_idx: 0,
        key: "test".into(),
        cancel: Arc::new(AtomicBool::new(false)),
    }));
    let scan = || {
        scan_hung_pipelines(
            &slots,
            &states,
            Instant::now() + PIPELINE_HANG_TIMEOUT,
            PIPELINE_HANG_TIMEOUT,
            1,
            &mut HashSet::new(),
        )
        .newly_quarantined
        .len()
    };
    assert_eq!(scan(), 0);
    {
        let _wait = enter_permit_wait();
        assert_eq!(scan(), 0);
    }
    driver_call(|| assert_eq!(scan(), 1));
    assert_eq!(scan(), 0);
    OFFLINE.set(None);
}

/// RAII guard tracking one worker's active item for stall diagnostics.
struct InFlightGuard<'a> {
    slot: &'a Mutex<Option<WorkerSlot>>,
}

impl<'a> InFlightGuard<'a> {
    fn enter(slot: &'a Mutex<Option<WorkerSlot>>, job_idx: usize, key: String) -> Self {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(WorkerSlot::DriverCall(
            InFlightItem {
                job_idx,
                key,
                started: Instant::now(),
            },
        ));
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
    in_flight: &[Mutex<Option<WorkerSlot>>],
    now: Instant,
) -> Vec<(usize, String, u64)> {
    let mut active = Vec::new();
    for (worker, slot) in in_flight.iter().enumerate() {
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(WorkerSlot::DriverCall(item)) = guard.as_ref() {
            active.push((
                worker,
                item.key.clone(),
                now.saturating_duration_since(item.started).as_secs(),
            ));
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
    in_flight: &[Mutex<Option<WorkerSlot>>],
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
    /// Number of job indices newly transitioned `JOB_PENDING -> JOB_TIMED_OUT`.
    newly_timed_out: usize,
    /// Number of live workers observed waiting on an IGC permit in `in_flight`.
    waiting_permit: usize,
    /// `true` when every remaining live worker (`left > 0`) is stuck inside
    /// the driver past `timeout` or waiting on a permit while all active
    /// driver calls are hung, even while unstarted jobs remain.
    should_escape: bool,
}

fn scan_hung_pipelines(
    in_flight: &[Mutex<Option<WorkerSlot>>],
    job_states: &[AtomicU8],
    now: Instant,
    timeout: Duration,
    left: usize,
    quarantined: &mut HashSet<String>,
) -> HangScan {
    let mut newly_quarantined = Vec::new();
    let mut newly_timed_out = 0usize;
    let mut active_count = 0usize;
    let mut hung_count = 0usize;
    let mut waiting_permit = 0usize;
    for slot in in_flight {
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(WorkerSlot::WaitingPermit) => {
                waiting_permit += 1;
            }
            Some(WorkerSlot::DriverCall(item)) => {
                active_count += 1;
                let elapsed = now.saturating_duration_since(item.started);
                if elapsed >= timeout {
                    if let Some(state) = job_states.get(item.job_idx)
                        && claim_job_timeout(state)
                    {
                        newly_timed_out += 1;
                    }
                    if quarantined.insert(item.key.clone()) {
                        newly_quarantined.push((item.key.clone(), elapsed.as_secs()));
                    }
                    hung_count += 1;
                }
            }
            None => {}
        }
    }
    let should_escape = left > 0
        && hung_count > 0
        && active_count == hung_count
        && hung_count.saturating_add(waiting_permit) >= left;
    HangScan {
        newly_quarantined,
        newly_timed_out,
        waiting_permit,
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
    /// Only warm pipelines recorded in `drawn-pipelines.txt` (falls back to all
    /// pipelines cleanly when no drawn history exists yet).
    pub drawn_only: bool,
}

/// Thresholds for evicting reconstructible DXIL between Stage 1 and Stage 2.
const STAGE2_EVICT_AVAIL_PHYS_MB: u64 = 4096;
const STAGE2_EVICT_COMMIT_HEADROOM_MB: u64 = 6144;

/// Whether Stage 2 should evict reconstructible DXIL before compiling PSO blobs.
/// Zero values mean DXGI/OS memory figures were unavailable (do not falsely evict).
fn should_evict_dxil_before_stage2(avail_phys_mb: u64, commit_headroom_mb: u64) -> bool {
    (avail_phys_mb > 0 && avail_phys_mb < STAGE2_EVICT_AVAIL_PHYS_MB)
        || (commit_headroom_mb > 0 && commit_headroom_mb < STAGE2_EVICT_COMMIT_HEADROOM_MB)
}

/// Filters `items` to keys present in `drawn_keys`; falls back to all items if
/// `drawn_keys` is empty or matches nothing so offline warm never silently no-ops.
fn filter_by_drawn_keys<T>(
    items: Vec<T>,
    drawn_keys: &HashSet<String>,
    key_of: impl Fn(&T) -> &str,
) -> (Vec<T>, bool) {
    if drawn_keys.is_empty() {
        return (items, false);
    }
    let matched = items.iter().filter(|item| drawn_keys.contains(key_of(item))).count();
    if matched == 0 {
        return (items, false);
    }
    let filtered = items
        .into_iter()
        .filter(|item| drawn_keys.contains(key_of(item)))
        .collect();
    (filtered, true)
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
    pub pipelines_unsupported: usize,
    pub pipelines_escaped: bool,
    pub manifest_flushed: bool,
    pub cancelled: bool,
    pub elapsed_ms: u64,
}

/// Cache readiness state reported by [`inspect_preparation`] (VIrage #181 v1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreparationState {
    Ready,
    Partial,
    Empty,
    #[default]
    Unknown,
}

impl PreparationState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Partial => "partial",
            Self::Empty => "empty",
            Self::Unknown => "unknown",
        }
    }
}

/// Read-only shader/pipeline preparation snapshot (VIrage #181 v1).
///
/// Unknown count fields remain `None` and are omitted from JSON output;
/// [`Default`] reports [`PreparationState::Unknown`] and never claims `"ready"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreparationStatus {
    pub state: PreparationState,
    pub shaders_total: Option<usize>,
    pub shaders_ready: Option<usize>,
    pub pipelines_total: Option<usize>,
    pub pipelines_ready: Option<usize>,
    pub pipelines_failed: Option<usize>,
    pub pipelines_unsupported: Option<usize>,
}

impl PreparationStatus {
    pub const fn empty() -> Self {
        Self {
            state: PreparationState::Empty,
            shaders_total: None,
            shaders_ready: None,
            pipelines_total: None,
            pipelines_ready: None,
            pipelines_failed: None,
            pipelines_unsupported: None,
        }
    }

    pub const fn unknown() -> Self {
        Self {
            state: PreparationState::Unknown,
            shaders_total: None,
            shaders_ready: None,
            pipelines_total: None,
            pipelines_ready: None,
            pipelines_failed: None,
            pipelines_unsupported: None,
        }
    }
}

/// Pure classifier for [`PreparationState`]:
/// - `"ready"` ONLY when a valid non-empty catalog exists AND every supported
///   shader and pipeline is cached on disk with `0` failed.
/// - `"partial"` when a catalog exists and some entries are ready or failed.
/// - `"empty"` when catalog is absent/empty or all known ready/failed counts are 0.
/// - `"unknown"` when readiness counts cannot be determined (never defaults to `"ready"`).
pub fn compute_preparation_state(
    catalog_found: bool,
    shaders_total: Option<usize>,
    shaders_ready: Option<usize>,
    pipelines_total: Option<usize>,
    pipelines_ready: Option<usize>,
    pipelines_failed: Option<usize>,
    pipelines_unsupported: Option<usize>,
) -> PreparationState {
    if !catalog_found {
        return PreparationState::Empty;
    }
    if shaders_total == Some(0) && pipelines_total == Some(0) {
        return PreparationState::Empty;
    }

    let failed = pipelines_failed.unwrap_or(0);
    let unsupported = pipelines_unsupported.unwrap_or(0);
    if let (Some(st), Some(sr), Some(pt), Some(pr), Some(pf)) = (
        shaders_total,
        shaders_ready,
        pipelines_total,
        pipelines_ready,
        pipelines_failed,
    ) {
        let supported_pipelines = pt.saturating_sub(unsupported);
        if (st > 0 || supported_pipelines > 0)
            && sr >= st
            && pr >= supported_pipelines
            && pf == 0
        {
            return PreparationState::Ready;
        }
    }

    if failed > 0
        || shaders_ready.is_some_and(|r| r > 0)
        || pipelines_ready.is_some_and(|r| r > 0)
    {
        return PreparationState::Partial;
    }

    let shaders_empty = shaders_total == Some(0) || shaders_ready == Some(0);
    let pipelines_empty = pipelines_total == Some(0) || pipelines_ready == Some(0);
    if shaders_empty && pipelines_empty && failed == 0 {
        return PreparationState::Empty;
    }

    PreparationState::Unknown
}

/// Returns whether the active PR #376 scoped pipeline blob store is persisting
/// compiled PSO blobs on disk (rather than disabled or memory-only).
pub fn blobs_persisted() -> bool {
    super::blobs::entries_dir().is_some()
}

/// Returns whether `pipelines_dir` contains either `created-shaders.bin` or
/// `created-pipelines.bin`.
pub fn has_catalog(pipelines_dir: &Path) -> bool {
    pipelines_dir.join(super::created::SHADERS_FILE).is_file()
        || pipelines_dir.join(super::created::FILE).is_file()
}

/// Read-only cache readiness inspection for `pipelines_dir` (deriving the
/// sibling `shaders` directory from `pipelines_dir.parent()` when present).
///
/// Strictly read-only: never creates directories or files on disk and never
/// triggers shader translation or D3D12 PSO compilation.
pub fn inspect_preparation(pipelines_dir: &Path) -> PreparationStatus {
    let sibling_shaders = pipelines_dir.parent().map(|p| p.join("shaders"));
    inspect_preparation_in(pipelines_dir, sibling_shaders.as_deref())
}

/// Read-only cache readiness inspection with an explicit `shaders_dir`
/// (supports split `LARP_CACHE_DIR` vs `LARP_PIPELINE_CACHE_DIR`).
///
/// Strictly read-only: never creates directories or files on disk.
pub fn inspect_preparation_in(
    pipelines_dir: &Path,
    shaders_dir: Option<&Path>,
) -> PreparationStatus {
    if !has_catalog(pipelines_dir) {
        return PreparationStatus::empty();
    }

    let Ok((shaders, pipelines, _without_shader)) = load_catalog(pipelines_dir, false) else {
        return PreparationStatus::unknown();
    };
    if shaders.is_empty() && pipelines.is_empty() {
        return PreparationStatus {
            state: PreparationState::Empty,
            shaders_total: Some(0),
            shaders_ready: Some(0),
            pipelines_total: Some(0),
            pipelines_ready: Some(0),
            pipelines_failed: Some(0),
            pipelines_unsupported: Some(0),
        };
    }

    let shaders_total = Some(shaders.len());
    let pipelines_total = Some(pipelines.len());

    // Open shader replacements read-only (best effort) before inspecting the
    // warm manifest so `shader_replace::identity()` matches `larp run`/`warm`.
    let _ = crate::shader_replace::open();

    // Ensure `blobs::dir()` is populated (strictly in-memory; never creates dirs).
    if super::blobs::dir().is_none() {
        super::blobs::use_pipeline_cache(pipelines_dir.to_path_buf());
    }

    let bad_keys = super::make::bad_keys_in(pipelines_dir);

    let Some(_host) = crate::host::host() else {
        let mut unsupported = 0usize;
        let mut failed = 0usize;
        for p in &pipelines {
            if super::make::left_out(p.shaders()).is_some() {
                unsupported += 1;
            } else if bad_keys.contains(p.key()) {
                failed += 1;
            }
        }
        let state = compute_preparation_state(
            true,
            shaders_total,
            None,
            pipelines_total,
            None,
            Some(failed),
            Some(unsupported),
        );
        return PreparationStatus {
            state,
            shaders_total,
            shaders_ready: None,
            pipelines_total,
            pipelines_ready: None,
            pipelines_failed: Some(failed),
            pipelines_unsupported: Some(unsupported),
        };
    };
    crate::descriptor::host::probe_view_limit();

    let mut unsupported = 0usize;
    let mut failed = 0usize;
    for p in &pipelines {
        if super::make::left_out(p.shaders()).is_some() {
            unsupported += 1;
        } else if bad_keys.contains(p.key()) {
            failed += 1;
        }
    }

    // Inspect PR #376 scoped pipeline blobs strictly read-only.
    let mut ready_pipeline_ptrs: HashSet<usize> = HashSet::new();
    let pipelines_ready = if !super::blobs::is_enabled() {
        Some(0)
    } else if let Some(base_entries_dir) = super::blobs::entries_dir() {
        let effective_entries_dir = resolve_inspect_entries_dir(pipelines_dir, base_entries_dir);
        let use_store_index = effective_entries_dir == base_entries_dir;
        if !effective_entries_dir.is_dir() {
            Some(0)
        } else if let Some(manifest_entries) =
            super::manifest::inspect_entries_in(&effective_entries_dir)
        {
            let mut ready = 0usize;
            for p in &pipelines {
                if super::make::left_out(p.shaders()).is_some() || bad_keys.contains(p.key()) {
                    continue;
                }
                if !super::blobs::enabled_for(is_compute_pipeline(p)) {
                    continue;
                }
                let Some(key_bytes) = super::manifest::hex16_key(p.key()) else {
                    continue;
                };
                let Some(blob_bytes) = manifest_entries.get(&key_bytes) else {
                    continue;
                };
                let blob_name = super::manifest::to_hex_key(blob_bytes);
                let present = if use_store_index {
                    super::blobs::on_disk(&blob_name)
                } else {
                    blob_file_present(&effective_entries_dir, &blob_name)
                };
                if present {
                    ready += 1;
                    ready_pipeline_ptrs.insert(Arc::as_ptr(p) as usize);
                }
            }
            Some(ready)
        } else if !dir_has_any_blob_file(&effective_entries_dir) {
            Some(0)
        } else {
            None
        }
    } else {
        None
    };

    // Any resolved shader referenced solely by pipelines that are already cached
    // on disk (under this exact verified manifest/host/replacements identity)
    // is effectively prepared (covers `without_translation` replacements and
    // Stage 1 manifest-skipped shaders).
    let covered_by_ready_pipelines: HashSet<usize> = skippable_stage1_shaders(
        &pipelines,
        |p| p.shaders().iter().map(|s| Arc::as_ptr(s) as usize),
        |p| ready_pipeline_ptrs.contains(&(Arc::as_ptr(p) as usize)),
    );

    // Inspect content-addressed shader cache strictly read-only.
    let shaders_ready = match shaders_dir {
        None => None,
        Some(dir) if !dir.is_dir() => {
            if covered_by_ready_pipelines.is_empty() {
                Some(0)
            } else {
                let count = shaders
                    .iter()
                    .filter(|item| match item {
                        WarmShader::Resolved(s) => {
                            covered_by_ready_pipelines.contains(&(Arc::as_ptr(s) as usize))
                        }
                        WarmShader::Unreferenced(_) => false,
                    })
                    .count();
                Some(count)
            }
        }
        Some(dir) => match scan_shader_cache_dir(dir) {
            None => None,
            Some(present) => {
                let build = super::manifest::shader_cache_build_digest();
                let wave32 = larp_shader::emit::host_uses_wave32();
                let mut ready = 0usize;
                for item in &shaders {
                    let hit = match item {
                        WarmShader::Resolved(s) => {
                            covered_by_ready_pipelines.contains(&(Arc::as_ptr(s) as usize))
                                || present.contains(&shader_cache_key(&build, wave32, s.container()))
                        }
                        WarmShader::Unreferenced(bytes) => {
                            present.contains(&shader_cache_key(&build, wave32, bytes))
                        }
                    };
                    if hit {
                        ready += 1;
                    }
                }
                Some(ready)
            }
        },
    };

    let pipelines_failed = Some(failed);
    let pipelines_unsupported = Some(unsupported);
    let state = compute_preparation_state(
        true,
        shaders_total,
        shaders_ready,
        pipelines_total,
        pipelines_ready,
        pipelines_failed,
        pipelines_unsupported,
    );
    PreparationStatus {
        state,
        shaders_total,
        shaders_ready,
        pipelines_total,
        pipelines_ready,
        pipelines_failed,
        pipelines_unsupported,
    }
}

fn resolve_inspect_entries_dir(pipelines_dir: &Path, base_entries_dir: &Path) -> std::path::PathBuf {
    if let Some(root) = super::blobs::dir() {
        if root.as_path() == pipelines_dir {
            return base_entries_dir.to_path_buf();
        }
        if let Ok(rel) = base_entries_dir.strip_prefix(root) {
            return pipelines_dir.join(rel);
        }
    }
    base_entries_dir.to_path_buf()
}

fn blob_file_present(entries_dir: &Path, name: &str) -> bool {
    if name.len() != 32 {
        return false;
    }
    std::fs::metadata(entries_dir.join(&name[..2]).join(&name[2..]))
        .is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn dir_has_any_blob_file(entries_dir: &Path) -> bool {
    let Ok(buckets) = std::fs::read_dir(entries_dir) else {
        return false;
    };
    for bucket in buckets.flatten() {
        let name = bucket.file_name();
        let Some(prefix) = name.to_str() else { continue };
        if prefix.len() != 2 || !prefix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            continue;
        }
        if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(bucket.path()) else {
            continue;
        };
        for file in files.flatten() {
            let fname = file.file_name();
            let Some(rest) = fname.to_str() else { continue };
            if rest.len() == 30
                && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                && file.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
            {
                return true;
            }
        }
    }
    false
}

fn shader_cache_key(build: &[u8; 32], wave32: bool, container: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"shader.dxil");
    h.update(&[0]);
    h.update(&2u32.to_le_bytes());
    h.update(build);
    h.update(&[u8::from(wave32)]);
    h.update(&[u8::from(larp_shader::emit::differs_by_diagnostics(container))]);
    h.update(&larp_shader::emit::rules_for(container));
    h.update(container);
    *h.finalize().as_bytes()
}

fn lower_hex_byte(pair: &[u8]) -> Option<u8> {
    let nib = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    Some((nib(pair[0])? << 4) | nib(pair[1])?)
}

fn parse_shader_cache_key_parts(prefix: &str, rest: &str) -> Option<[u8; 32]> {
    let p = prefix.as_bytes();
    let r = rest.as_bytes();
    if p.len() != 2 || r.len() != 62 {
        return None;
    }
    let mut out = [0u8; 32];
    out[0] = lower_hex_byte(p)?;
    for (slot, chunk) in out[1..].iter_mut().zip(r.chunks_exact(2)) {
        *slot = lower_hex_byte(chunk)?;
    }
    Some(out)
}

fn scan_shader_cache_dir(dir: &Path) -> Option<HashSet<[u8; 32]>> {
    let buckets = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(HashSet::new()),
        Err(_) => return None,
    };
    let mut present = HashSet::new();
    for bucket in buckets {
        let bucket = bucket.ok()?;
        let bname = bucket.file_name();
        let Some(prefix) = bname.to_str() else { continue };
        if prefix.len() != 2 || lower_hex_byte(prefix.as_bytes()).is_none() {
            continue;
        }
        if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let files = match std::fs::read_dir(bucket.path()) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for file in files {
            let file = file.ok()?;
            let fname = file.file_name();
            let Some(rest) = fname.to_str() else { continue };
            let Some(key) = parse_shader_cache_key_parts(prefix, rest) else { continue };
            if file.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
                present.insert(key);
            }
        }
    }
    Some(present)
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
    let (shaders, mut pipelines, without_shader) = load_catalog(pipelines_dir, options.drawn_only)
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
        drawn_only = options.drawn_only,
        "warm: starting offline warmup"
    );

    // Load the warm manifest BEFORE Stage 1 (only when Stage 2 will run) so
    // resolved shaders whose referencing pipelines all `Warm::Skip` avoid
    // unnecessary Stage 1 cache-read/decompression work.
    let skippable_shaders = if !options.shaders_only && !cancel.load(Ordering::Relaxed) {
        super::manifest::load();
        let mode = super::manifest::mode();
        if mode == super::manifest::Mode::On {
            skippable_stage1_shaders(
                &pipelines,
                |p| p.shaders().iter().map(|s| Arc::as_ptr(s) as usize),
                |p| {
                    let is_bad = super::make::is_bad_key(p.key());
                    let is_left_out = super::make::left_out(p.shaders()).is_some();
                    let has_gc7 = p.shaders().iter().any(|s| gc7_suppress_warm_skip(&s.hash, s.stage));
                    let blobs_enabled = super::blobs::enabled_for(is_compute_pipeline(p));
                    let expected_on_disk = (blobs_enabled && !is_bad && !is_left_out && !has_gc7)
                        .then(|| super::manifest::expected(p.key()).map(|name| super::blobs::on_disk(&name)))
                        .flatten();
                    pipeline_warm_skips(mode, blobs_enabled, is_bad, is_left_out, has_gc7, expected_on_disk)
                },
            )
        } else {
            HashSet::new()
        }
    } else {
        HashSet::new()
    };

    // Stage 1: Shader translation into `shader_cache`.
    let shader_stats = warm_shaders(&shaders, &skippable_shaders, jobs, cancel, &on_progress);
    drop(shaders);

    // Memory-gated Stage 1 -> Stage 2 handoff: evict reconstructible DXIL under
    // low RAM/commit headroom and always return idle allocator arenas before PSO compilation.
    let (_, avail_phys_mb, commit_headroom_mb) = memory_status_mb();
    if should_evict_dxil_before_stage2(avail_phys_mb, commit_headroom_mb) {
        let (slots, bytes) = super::evict_dxil();
        tracing::info!(
            avail_phys_mb,
            commit_headroom_mb,
            evicted_slots = slots,
            evicted_mb = bytes >> 20,
            "warm: memory-gated Stage 1->2 split evicted reconstructible DXIL"
        );
    }
    crate::host::allocator_collect();

    // Stage 2: D3D12 PSO blob compilation into PR #376 scoped `pipeline::blobs`.
    let mut manifest_flushed = false;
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
        if stats.escaped {
            tracing::warn!(
                done = stats.done,
                total = stats.total,
                failed = stats.failed,
                "warm: skipping pipeline warm manifest flush after incomplete all-hung escape"
            );
        } else if cancel.load(Ordering::Relaxed) {
            tracing::info!(
                done = stats.done,
                total = stats.total,
                "warm: skipping pipeline warm manifest flush after cancellation"
            );
        } else if options.drawn_only {
            tracing::info!(
                done = stats.done,
                total = stats.total,
                "warm: skipping pipeline warm manifest flush for drawn-only run"
            );
        } else {
            match super::manifest::flush() {
                Some(Ok(n)) => manifest_flushed = n > 0,
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "warm: failed to write pipeline warm manifest");
                }
                None => {}
            }
        }
        stats
    };

    let cancelled = cancel.load(Ordering::Relaxed);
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
        pipelines_unsupported: pipeline_stats.unsupported,
        pipelines_escaped: pipeline_stats.escaped,
        manifest_flushed: manifest_flushed && !cancelled,
        cancelled,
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
    unsupported: usize,
    escaped: bool,
}

fn load_catalog(
    pipelines_dir: &Path,
    drawn_only: bool,
) -> std::io::Result<(Vec<WarmShader>, Vec<Arc<Pending>>, u64)> {
    let shader_bytes = super::created::read_or_empty(&pipelines_dir.join(super::created::SHADERS_FILE))?;
    let (mut stored, _) = super::created::ListedShaders::new(&shader_bytes);

    let list_bytes = super::created::read_or_empty(&pipelines_dir.join(super::created::FILE))?;
    let with_variant = super::created::quads_in(pipelines_dir);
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

    let drawn_applied = if drawn_only {
        let drawn_keys = super::created::drawn_in(pipelines_dir);
        let total_before = pipelines.len();
        let (filtered, applied) = filter_by_drawn_keys(pipelines, &drawn_keys, |p| p.key());
        if applied {
            tracing::info!(
                kept = filtered.len(),
                total = total_before,
                drawn_keys = drawn_keys.len(),
                "warm: fast warm (drawn only) filtered pipeline catalog"
            );
        } else {
            tracing::info!(
                total = total_before,
                drawn_keys = drawn_keys.len(),
                "warm: fast warm (drawn only) found no matching drawn-pipelines.txt entries; warming full catalog"
            );
        }
        pipelines = filtered;
        applied
    } else {
        false
    };

    let used_shaders: Option<HashSet<*const Shader>> = drawn_applied.then(|| {
        pipelines
            .iter()
            .flat_map(|p| p.shaders().iter().map(Arc::as_ptr))
            .collect()
    });

    let shaders = stored
        .into_warm_entries()
        .into_iter()
        .filter_map(|(resolved, raw)| match (resolved, raw) {
            (Some(shader), _) => {
                if used_shaders
                    .as_ref()
                    .is_some_and(|used| !used.contains(&Arc::as_ptr(&shader)))
                {
                    None
                } else {
                    Some(WarmShader::Resolved(shader))
                }
            }
            (None, Some(_)) if drawn_applied => None,
            (None, Some(bytes)) => Some(WarmShader::Unreferenced(bytes)),
            (None, None) => None,
        })
        .collect();

    Ok((shaders, pipelines, without_shader))
}

/// Whether `p` is a compute pipeline (no graphics state and not a quad variant).
fn is_compute_pipeline(p: &Pending) -> bool {
    p.base().is_none() && p.graphics.is_none()
}

/// Returns whether a pipeline will take the `Warm::Skip` fast path in Stage 2.
/// Filters by pipeline kind (`blobs_enabled`, e.g. `LARP_PIPELINE_BLOBS=compute`)
/// so preexisting graphics blobs never skew compute-only offline warm skips (P2).
fn pipeline_warm_skips(
    mode: super::manifest::Mode,
    blobs_enabled: bool,
    is_bad: bool,
    is_left_out: bool,
    has_gc7: bool,
    expected_on_disk: Option<bool>,
) -> bool {
    if !blobs_enabled || is_bad || is_left_out || has_gc7 {
        return false;
    }
    let (listed, on_disk) = match expected_on_disk {
        Some(on_disk) => (true, on_disk),
        None => (false, false),
    };
    super::manifest::warm_decision(mode, true, listed, on_disk)
        == super::manifest::Warm::Skip
}

/// Computes the Stage 2 manifest decision for a pipeline under the active
/// `blobs_enabled` kind policy.
fn stage2_warm_decision(
    mode: super::manifest::Mode,
    blobs_enabled: bool,
    listed: bool,
    on_disk: bool,
) -> super::manifest::Warm {
    super::manifest::warm_decision(mode, blobs_enabled, listed && blobs_enabled, on_disk && blobs_enabled)
}

/// Whether post-create manifest/blob notes should be recorded for this kind.
fn should_note_warm_manifest(blobs_enabled: bool) -> bool {
    blobs_enabled
}

/// Computes the set of shader identities that can be skipped in Stage 1 because
/// EVERY referencing pipeline in `pipelines` will `Warm::Skip` in Stage 2.
/// Shaders not referenced by any pipeline (including unreferenced containers)
/// are never returned.
fn skippable_stage1_shaders<'a, S, P, Id>(
    pipelines: &'a [P],
    mut shaders_of: impl FnMut(&'a P) -> S,
    mut will_skip: impl FnMut(&'a P) -> bool,
) -> HashSet<Id>
where
    S: IntoIterator<Item = Id>,
    Id: Eq + std::hash::Hash + Copy,
{
    let mut referenced = HashSet::new();
    let mut needed = HashSet::new();
    for p in pipelines {
        let skip = will_skip(p);
        for id in shaders_of(p) {
            referenced.insert(id);
            if !skip {
                needed.insert(id);
            }
        }
    }
    referenced.retain(|id| !needed.contains(id));
    referenced
}

fn shader_stage_progress(
    total: usize,
    skipped_count: usize,
    done_work: usize,
    failed: usize,
    cache_hits_delta: usize,
) -> WarmProgress {
    let ok_work = done_work.saturating_sub(failed);
    let cache_hits = cache_hits_delta.min(ok_work);
    let translated = ok_work.saturating_sub(cache_hits);
    WarmProgress {
        stage: WarmStage::Shaders,
        done: skipped_count + done_work,
        total,
        cached: skipped_count + cache_hits,
        built: translated,
        failed,
    }
}

fn warm_shaders(
    shaders: &[WarmShader],
    skippable_shaders: &HashSet<usize>,
    jobs: usize,
    cancel: &AtomicBool,
    on_progress: &(impl Fn(WarmProgress) + Sync),
) -> StageStats {
    let total = shaders.len();
    let work: Vec<&WarmShader> = shaders
        .iter()
        .filter(|item| match item {
            WarmShader::Resolved(shader) => !skippable_shaders.contains(&(Arc::as_ptr(shader) as usize)),
            WarmShader::Unreferenced(_) => true,
        })
        .collect();
    let skipped_count = total - work.len();
    if skipped_count > 0 {
        tracing::info!(
            skipped = skipped_count,
            remaining = work.len(),
            total,
            "warm: skipping Stage 1 shader work for resolved shaders whose pipelines all Warm::Skip"
        );
    }

    let (hits_start, _misses_start) = crate::shader_cache::counts();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);

    let snapshot = || -> WarmProgress {
        let d_work = done.load(Ordering::Relaxed);
        let f = failed.load(Ordering::Relaxed);
        let (hits_now, _) = crate::shader_cache::counts();
        shader_stage_progress(
            total,
            skipped_count,
            d_work,
            f,
            hits_now.saturating_sub(hits_start) as usize,
        )
    };

    let initial = snapshot();
    on_progress(initial);
    if work.is_empty() {
        return StageStats {
            done: initial.done,
            total: initial.total,
            cached: initial.cached,
            built: initial.built,
            failed: initial.failed,
            unsupported: 0,
            escaped: false,
        };
    }

    let worker_count = jobs.min(work.len());
    let in_flight: Slots = (0..worker_count).map(|_| Mutex::new(None)).collect();
    let remaining = Mutex::new(worker_count);
    let finished = Condvar::new();

    std::thread::scope(|scope| {
        for i in 0..worker_count {
            let next = &next;
            let done = &done;
            let failed = &failed;
            let work = &work;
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
                    let Some(&item) = work.get(idx) else { break };
                    let key = match item {
                        WarmShader::Resolved(shader) => format!("{}:{}", shader.stage, shader.hash),
                        WarmShader::Unreferenced(_) => format!("unreferenced:{idx}"),
                    };
                    let _guard = InFlightGuard::enter(&in_flight[i], idx, key);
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

        let mut last_done = initial.done;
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
        unsupported: 0,
        escaped: false,
    }
}

enum PipelineOutcome {
    Cached,
    Compiled,
    Failed,
    Unsupported,
    Cancelled,
}

/// Suppresses the `Warm::Skip` manifest shortcut for pipelines containing `GC_7`
/// (`90f66a7ce8cd6085`) so warm always verifies the exact active binary when
/// host capability / replacement eligibility changes.
pub(crate) fn gc7_suppress_warm_skip(hash: &str, stage: &str) -> bool {
    crate::shader_replace::is_gc7_compute(hash, stage)
}

enum WarmCreate<T> {
    Made(T),
    PassedOver,
    Cancelled,
    Failed,
}

fn finish_warm_pipeline<T>(
    outcome: WarmCreate<T>,
    blobs_enabled: bool,
    is_cancelled: impl FnOnce() -> bool,
    verify: impl FnOnce() -> bool,
    note: impl FnOnce(),
    forget: impl FnOnce(),
) -> PipelineOutcome {
    match outcome {
        WarmCreate::Cancelled => PipelineOutcome::Cancelled,
        WarmCreate::Made(pso) => {
            let _ = verify();
            if should_note_warm_manifest(blobs_enabled) {
                note();
            }
            drop(pso);
            PipelineOutcome::Compiled
        }
        WarmCreate::PassedOver => {
            if is_cancelled() {
                return PipelineOutcome::Cancelled;
            }
            let _ = verify();
            if should_note_warm_manifest(blobs_enabled) {
                note();
            }
            PipelineOutcome::Cached
        }
        WarmCreate::Failed => {
            if is_cancelled() {
                return PipelineOutcome::Cancelled;
            }
            let checked = verify();
            if !checked && blobs_enabled {
                forget();
            }
            PipelineOutcome::Failed
        }
    }
}

fn warm_one_pipeline(p: &Pending) -> PipelineOutcome {
    if super::make::left_out(p.shaders()).is_some() {
        return PipelineOutcome::Unsupported;
    }
    if super::make::is_bad_key(p.key()) {
        return PipelineOutcome::Failed;
    }

    let (graphics, quad) = match p.base() {
        None => (p.graphics.as_deref(), false),
        Some(base) => (base.graphics.as_deref(), true),
    };
    let blobs_enabled = super::blobs::enabled_for(graphics.is_none());

    let expected = blobs_enabled
        .then(|| super::manifest::expected(p.key()))
        .flatten();
    let has_gc7 = p.shaders().iter().any(|s| gc7_suppress_warm_skip(&s.hash, s.stage));
    let decision = stage2_warm_decision(
        super::manifest::mode(),
        blobs_enabled,
        expected.is_some(),
        expected.as_deref().is_some_and(super::blobs::on_disk),
    );
    if decision == super::manifest::Warm::Skip && !has_gc7 {
        return PipelineOutcome::Cached;
    }

    super::make::forget_described();
    let (outcome, passed) = if blobs_enabled {
        super::blobs::unless_on_disk_any(|| {
            super::host::HostPipeline::create(p.shaders(), graphics, quad)
        })
    } else {
        (super::host::HostPipeline::create(p.shaders(), graphics, quad), false)
    };
    let warm_create = match outcome {
        super::host::HostCreateOutcome::Made(pso) => WarmCreate::Made(pso),
        super::host::HostCreateOutcome::Cancelled => WarmCreate::Cancelled,
        _ if super::blobs::create_cancelled() => WarmCreate::Cancelled,
        super::host::HostCreateOutcome::PassedOver => WarmCreate::PassedOver,
        _ if passed => WarmCreate::PassedOver,
        super::host::HostCreateOutcome::TransientReload(_)
        | super::host::HostCreateOutcome::DeviceRemoved(_)
        | super::host::HostCreateOutcome::OutOfMemory(_)
        | super::host::HostCreateOutcome::OtherError => WarmCreate::Failed,
    };
    let name = super::blobs::take_last_name().filter(|_| blobs_enabled);
    let run_own = super::samplers::take_run_own();
    finish_warm_pipeline(
        warm_create,
        blobs_enabled,
        super::blobs::create_cancelled,
        || match (decision, expected.as_deref()) {
            (super::manifest::Warm::Verify, Some(expected)) => {
                super::manifest::verified(p.key(), expected, name.as_deref())
            }
            _ => true,
        },
        || super::manifest::note(p.key(), name.clone(), run_own),
        || super::manifest::forget(p.key()),
    )
}

fn warm_pipelines(
    pipelines: &[Arc<Pending>],
    jobs: usize,
    cancel: &AtomicBool,
    on_progress: &(impl Fn(WarmProgress) + Sync),
) -> StageStats {
    warm_pipelines_with(
        pipelines,
        |p| p.key().to_owned(),
        |p| warm_one_pipeline(p),
        |key| super::make::record_warm_bad_timeout(key),
        super::blobs::igc_gate_seq,
        super::blobs::wake_igc_waiters,
        jobs,
        PIPELINE_HANG_TIMEOUT,
        PROGRESS_INTERVAL,
        cancel,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn warm_pipelines_with<T: Send + Sync + 'static>(
    pipelines: &[T],
    key_of: impl Fn(&T) -> String + Send + Sync + 'static,
    run_one: impl Fn(&T) -> PipelineOutcome + Send + Sync + 'static,
    mut record_timeout: impl FnMut(&str) -> bool,
    igc_gate_seq: impl Fn() -> u64,
    wake_igc_waiters: impl Fn(),
    jobs: usize,
    timeout: Duration,
    poll_interval: Duration,
    cancel: &AtomicBool,
    on_progress: &(impl Fn(WarmProgress) + Sync),
) -> StageStats
where
    T: Clone,
{
    let total = pipelines.len();
    let pipelines = Arc::new(pipelines.to_vec());
    let key_of = Arc::new(key_of);
    let run_one = Arc::new(run_one);
    let next = Arc::new(AtomicUsize::new(0));
    let cached = Arc::new(AtomicUsize::new(0));
    let compiled = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let unsupported = Arc::new(AtomicUsize::new(0));
    let job_states: Arc<Vec<AtomicU8>> = Arc::new(
        (0..total).map(|_| AtomicU8::new(JOB_PENDING)).collect(),
    );
    let worker_cancel = Arc::new(AtomicBool::new(cancel.load(Ordering::Relaxed)));

    let snapshot = || -> (WarmProgress, usize) {
        let c = cached.load(Ordering::Relaxed);
        let m = compiled.load(Ordering::Relaxed);
        let f = failed.load(Ordering::Relaxed);
        let u = unsupported.load(Ordering::Relaxed);
        let d = (c + m + f + u).min(total);
        (
            WarmProgress {
                stage: WarmStage::Pipelines,
                done: d,
                total,
                cached: c,
                built: m,
                failed: f,
            },
            u,
        )
    };

    let (initial_snap, _) = snapshot();
    on_progress(initial_snap);
    if total == 0 {
        return StageStats::default();
    }

    let worker_count = jobs.max(1).min(total);
    let in_flight: Arc<Slots> = Arc::new(
        (0..worker_count).map(|_| Mutex::new(None)).collect(),
    );
    let done_state = Arc::new((Mutex::new(worker_count), Condvar::new()));

    // Spawn detached worker threads instead of `std::thread::scope` so a thread
    // permanently stuck inside a driver `CreatePipelineState` call cannot block
    // `warm_pipelines` forever on join.
    for i in 0..worker_count {
        let pipelines = Arc::clone(&pipelines);
        let key_of = Arc::clone(&key_of);
        let run_one = Arc::clone(&run_one);
        let next = Arc::clone(&next);
        let cached = Arc::clone(&cached);
        let compiled = Arc::clone(&compiled);
        let failed = Arc::clone(&failed);
        let unsupported = Arc::clone(&unsupported);
        let job_states = Arc::clone(&job_states);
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
                OFFLINE.set(Some(OfflineWorker {
                    slots: in_flight.clone(),
                    slot_idx: i,
                    job_idx: idx,
                    key: key_of(p),
                    cancel: worker_cancel.clone(),
                }));
                let outcome = run_one(p);
                OFFLINE.set(None);
                if !matches!(outcome, PipelineOutcome::Cancelled)
                    && claim_job_completion(&job_states[idx])
                {
                    match outcome {
                        PipelineOutcome::Cached => {
                            cached.fetch_add(1, Ordering::Relaxed);
                        }
                        PipelineOutcome::Compiled => {
                            compiled.fetch_add(1, Ordering::Relaxed);
                        }
                        PipelineOutcome::Failed => {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                        PipelineOutcome::Unsupported => {
                            unsupported.fetch_add(1, Ordering::Relaxed);
                        }
                        PipelineOutcome::Cancelled => unreachable!(),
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
    let mut escaped = false;
    let mut pending_waiter_escape: Option<(usize, usize, u64)> = None;
    let (remaining, finished) = &*done_state;
    loop {
        let left = remaining.lock().unwrap_or_else(|e| e.into_inner());
        if *left == 0 {
            break;
        }
        let (guard, _) = finished
            .wait_timeout(left, poll_interval)
            .unwrap_or_else(|e| e.into_inner());
        let left_count = *guard;
        drop(guard);

        if cancel.load(Ordering::Relaxed) && !worker_cancel.swap(true, Ordering::Release) {
            wake_igc_waiters();
        }

        let now = Instant::now();
        let gate_seq = igc_gate_seq();
        let scan = scan_hung_pipelines(
            &in_flight,
            &job_states,
            now,
            timeout,
            left_count,
            &mut quarantined,
        );
        if scan.newly_timed_out > 0 {
            failed.fetch_add(scan.newly_timed_out, Ordering::Relaxed);
        }
        for (key, elapsed_secs) in scan.newly_quarantined {
            let recorded = record_timeout(&key);
            tracing::warn!(
                pipeline = %key,
                elapsed_secs,
                recorded,
                "warm: driver-hung pipeline exceeded timeout; quarantined in warm-bad.txt"
            );
        }

        let (snap, _) = snapshot();
        report_watchdog("pipelines", &mut watchdog, snap.done, snap.total, &in_flight);
        if snap.done != last_done {
            last_done = snap.done;
            on_progress(snap);
        }

        let confirmed_escape = if !scan.should_escape {
            pending_waiter_escape = None;
            false
        } else if scan.waiting_permit == 0 {
            true
        } else {
            // When escape relies on permit-waiting workers, require 2 consecutive
            // polls with unchanged progress, live worker count, and IGC permit
            // sequence so a permit handoff waking a waiter cannot false-escape.
            let state = (snap.done, left_count, gate_seq);
            if pending_waiter_escape == Some(state) && igc_gate_seq() == gate_seq {
                true
            } else {
                pending_waiter_escape = Some(state);
                false
            }
        };

        if confirmed_escape {
            worker_cancel.store(true, Ordering::Release);
            wake_igc_waiters();
            escaped = true;
            let started = next.load(Ordering::Relaxed).min(total);
            let unstarted = total.saturating_sub(started);
            tracing::warn!(
                quarantined = quarantined.len(),
                stuck_workers = left_count,
                permit_waiters = scan.waiting_permit,
                unstarted,
                done = snap.done,
                total,
                "warm: all remaining pipeline workers are hung inside the driver or blocked on hung permits; exiting cleanly after quarantining into warm-bad.txt"
            );
            break;
        }
    }

    let (final_snap, final_unsupported) = snapshot();
    on_progress(final_snap);
    StageStats {
        done: final_snap.done,
        total: final_snap.total,
        cached: final_snap.cached,
        built: final_snap.built,
        failed: final_snap.failed,
        unsupported: final_unsupported,
        escaped,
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
            Mutex::new(Some(WorkerSlot::DriverCall(InFlightItem {
                job_idx: 0,
                key: "key-a".to_owned(),
                started: t0,
            }))),
            Mutex::new(Some(WorkerSlot::DriverCall(InFlightItem {
                job_idx: 1,
                key: "key-b".to_owned(),
                started: t0 + Duration::from_secs(110),
            }))),
        ];
        let states = vec![AtomicU8::new(JOB_PENDING), AtomicU8::new(JOB_PENDING)];
        let mut quarantined = HashSet::new();

        // Below timeout: nothing quarantined, no escape.
        let s = scan_hung_pipelines(
            &in_flight,
            &states,
            t0 + Duration::from_secs(119),
            timeout,
            2,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert_eq!(s.newly_timed_out, 0);
        assert!(!s.should_escape);

        // Worker 0 crosses timeout while worker 1 is still active and healthy.
        let s = scan_hung_pipelines(
            &in_flight,
            &states,
            t0 + Duration::from_secs(120),
            timeout,
            2,
            &mut quarantined,
        );
        assert_eq!(s.newly_quarantined, vec![("key-a".to_owned(), 120)]);
        assert_eq!(s.newly_timed_out, 1);
        assert!(!s.should_escape);

        // Repeated scan does not re-quarantine key-a or double-count timeout.
        let s = scan_hung_pipelines(
            &in_flight,
            &states,
            t0 + Duration::from_secs(125),
            timeout,
            2,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert_eq!(s.newly_timed_out, 0);
        assert!(!s.should_escape);

        // Worker 1 clears its slot before decrementing `left` (or transitioning into driver_call):
        // must NOT trigger false escape.
        *in_flight[1].lock().unwrap() = None;
        let s = scan_hung_pipelines(
            &in_flight,
            &states,
            t0 + Duration::from_secs(126),
            timeout,
            2,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert_eq!(s.waiting_permit, 0);
        assert!(!s.should_escape);

        // With 1 hung holder + 1 permit waiter (left = 2), escape triggers without quarantining waiter.
        *in_flight[1].lock().unwrap() = Some(WorkerSlot::WaitingPermit);
        let s = scan_hung_pipelines(
            &in_flight,
            &states,
            t0 + Duration::from_secs(126),
            timeout,
            2,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert_eq!(s.waiting_permit, 1);
        assert!(s.should_escape);

        // Every remaining live worker is hung: escape cleanly even if unstarted jobs remain.
        *in_flight[1].lock().unwrap() = None;
        let s = scan_hung_pipelines(
            &in_flight,
            &states,
            t0 + Duration::from_secs(126),
            timeout,
            1,
            &mut quarantined,
        );
        assert!(s.newly_quarantined.is_empty());
        assert_eq!(s.waiting_permit, 0);
        assert!(s.should_escape);

        // Zero remaining workers never triggers escape.
        let s = scan_hung_pipelines(
            &in_flight,
            &states,
            t0 + Duration::from_secs(126),
            timeout,
            0,
            &mut quarantined,
        );
        assert!(!s.should_escape);

        // Two workers hung on the same key: quarantined once, both jobs timed out once, escapes cleanly.
        let dup_flight = vec![
            Mutex::new(Some(WorkerSlot::DriverCall(InFlightItem {
                job_idx: 0,
                key: "key-dup".to_owned(),
                started: t0,
            }))),
            Mutex::new(Some(WorkerSlot::DriverCall(InFlightItem {
                job_idx: 1,
                key: "key-dup".to_owned(),
                started: t0,
            }))),
        ];
        let dup_states = vec![AtomicU8::new(JOB_PENDING), AtomicU8::new(JOB_PENDING)];
        let mut dup_q = HashSet::new();
        let s = scan_hung_pipelines(
            &dup_flight,
            &dup_states,
            t0 + Duration::from_secs(130),
            timeout,
            2,
            &mut dup_q,
        );
        assert_eq!(s.newly_quarantined, vec![("key-dup".to_owned(), 130)]);
        assert_eq!(s.newly_timed_out, 2);
        assert!(s.should_escape);
    }

    #[test]
    fn timeout_then_late_completion_counts_once_and_conserves_progress() {
        let state = AtomicU8::new(JOB_PENDING);
        // Watchdog claims timeout (0 -> 2).
        assert!(claim_job_timeout(&state));
        assert!(!claim_job_timeout(&state));
        // Late worker completion (0 -> 1) must be rejected so cached/built/failed never double-counts.
        assert!(!claim_job_completion(&state));

        let completed_state = AtomicU8::new(JOB_PENDING);
        assert!(claim_job_completion(&completed_state));
        assert!(!claim_job_timeout(&completed_state));

        // End-to-end 2-worker run where job 0 times out then completes late while job 1 succeeds.
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_worker = Arc::clone(&release);
        let worker_done = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_done_signal = Arc::clone(&worker_done);
        let timed_out_keys = Arc::new(Mutex::new(Vec::new()));
        let timed_out_rec = Arc::clone(&timed_out_keys);
        let cancel = AtomicBool::new(false);

        let stats = warm_pipelines_with(
            &["job-slow", "job-fast"],
            |k| (*k).to_owned(),
            move |k| {
                driver_call(|| {
                    if *k == "job-slow" {
                        let (lock, cv) = &*release_worker;
                        let mut go = lock.lock().unwrap();
                        while !*go {
                            let (g, _) = cv.wait_timeout(go, Duration::from_millis(5)).unwrap();
                            go = g;
                        }
                        let (dl, dcv) = &*worker_done_signal;
                        *dl.lock().unwrap() = true;
                        dcv.notify_all();
                        PipelineOutcome::Compiled
                    } else {
                        PipelineOutcome::Cached
                    }
                })
            },
            move |key| {
                timed_out_rec.lock().unwrap().push(key.to_owned());
                // Release the slow worker immediately AFTER timeout so it races back with Compiled.
                let (lock, cv) = &*release;
                *lock.lock().unwrap() = true;
                cv.notify_all();
                true
            },
            || 0,
            || {},
            2,
            Duration::from_millis(40),
            Duration::from_millis(10),
            &cancel,
            &|_| {},
        );

        // Wait for the late worker to finish its post-timeout path.
        let (dl, dcv) = &*worker_done;
        let mut done_flag = dl.lock().unwrap();
        while !*done_flag {
            let (g, _) = dcv.wait_timeout(done_flag, Duration::from_millis(50)).unwrap();
            done_flag = g;
        }

        assert_eq!(stats.total, 2);
        assert_eq!(stats.cached, 1);
        assert_eq!(stats.built, 0, "late completion after timeout must not increment built");
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.done, stats.cached + stats.built + stats.failed);
        assert_eq!(*timed_out_keys.lock().unwrap(), vec!["job-slow".to_owned()]);
    }

    #[test]
    fn single_worker_hang_with_unstarted_jobs_escapes_cleanly() {
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_worker = Arc::clone(&release);
        let job2_ran = Arc::new(AtomicBool::new(false));
        let job2_ran_worker = Arc::clone(&job2_ran);
        let cancel = AtomicBool::new(false);

        let started = Instant::now();
        let stats = warm_pipelines_with(
            &["job-1-hung", "job-2-unstarted"],
            |k| (*k).to_owned(),
            move |k| {
                driver_call(|| {
                    if *k == "job-1-hung" {
                        let (lock, cv) = &*release_worker;
                        let mut go = lock.lock().unwrap();
                        while !*go {
                            let (g, _) = cv.wait_timeout(go, Duration::from_millis(10)).unwrap();
                            go = g;
                        }
                        PipelineOutcome::Compiled
                    } else {
                        job2_ran_worker.store(true, Ordering::Relaxed);
                        PipelineOutcome::Compiled
                    }
                })
            },
            |_| true,
            || 0,
            || {},
            1,
            Duration::from_millis(40),
            Duration::from_millis(10),
            &cancel,
            &|_| {},
        );
        let elapsed = started.elapsed();

        // Release detached worker cleanly so the test process leaks no sleeping thread.
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();

        assert!(elapsed < Duration::from_secs(2), "single-worker hang must escape instead of deadlocking ({elapsed:?})");
        assert!(stats.escaped, "all-hung escape must mark stage incomplete so manifest is not flushed");
        assert_eq!(stats.total, 2);
        assert_eq!(stats.done, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.built, 0);
        assert_eq!(stats.cached, 0);
        assert!(!job2_ran.load(Ordering::Relaxed), "worker_cancel must prevent unstarted jobs from running after escape");
    }

    #[test]
    fn single_job_hang_marks_escaped_even_when_done_equals_total() {
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_worker = Arc::clone(&release);
        let cancel = AtomicBool::new(false);

        let stats = warm_pipelines_with(
            &["job-only-hung"],
            |k| (*k).to_owned(),
            move |_| {
                driver_call(|| {
                    let (lock, cv) = &*release_worker;
                    let mut go = lock.lock().unwrap();
                    while !*go {
                        let (g, _) = cv.wait_timeout(go, Duration::from_millis(10)).unwrap();
                        go = g;
                    }
                    PipelineOutcome::Compiled
                })
            },
            |_| true,
            || 0,
            || {},
            1,
            Duration::from_millis(40),
            Duration::from_millis(10),
            &cancel,
            &|_| {},
        );

        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();

        assert!(stats.escaped, "1/1 timed-out job must still report escaped=true");
        assert_eq!(stats.done, 1);
        assert_eq!(stats.total, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.built, 0);
        assert_eq!(stats.cached, 0);
    }

    #[test]
    fn permit_waiter_under_memory_pressure_escapes_and_only_holder_is_quarantined() {
        let holder_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let holder_entered_w = Arc::clone(&holder_entered);
        let release_holder = Arc::new((Mutex::new(false), Condvar::new()));
        let release_holder_w = Arc::clone(&release_holder);
        let holder_exited = Arc::new((Mutex::new(false), Condvar::new()));
        let holder_exited_w = Arc::clone(&holder_exited);
        let waiter_woke = Arc::new((Mutex::new(false), Condvar::new()));
        let waiter_woke_w = Arc::clone(&waiter_woke);
        let waiter_entered_driver = Arc::new(AtomicBool::new(false));
        let waiter_entered_driver_w = Arc::clone(&waiter_entered_driver);
        let quarantined_keys = Arc::new(Mutex::new(Vec::<String>::new()));
        let quarantined_rec = Arc::clone(&quarantined_keys);
        let cancel = AtomicBool::new(false);

        let started = Instant::now();
        let stats = warm_pipelines_with(
            &["job-holder", "job-waiter"],
            |k| (*k).to_owned(),
            move |k| {
                if *k == "job-holder" {
                    let Some(_permit) =
                        super::super::blobs::IgcPermit::acquire_for_test(usize::MAX, false, || true)
                    else {
                        return PipelineOutcome::Cancelled;
                    };
                    {
                        let (l, cv) = &*holder_entered_w;
                        *l.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    let out = driver_call(|| {
                        let (l, cv) = &*release_holder_w;
                        let mut go = l.lock().unwrap();
                        while !*go {
                            let (g, _) = cv.wait_timeout(go, Duration::from_millis(10)).unwrap();
                            go = g;
                        }
                        PipelineOutcome::Compiled
                    });
                    drop(_permit);
                    {
                        let (l, cv) = &*holder_exited_w;
                        *l.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    out
                } else {
                    // Ensure Worker 1 holds the IGC permit first so Worker 2 blocks under memory pressure.
                    {
                        let (l, cv) = &*holder_entered_w;
                        let mut entered = l.lock().unwrap();
                        while !*entered {
                            let (g, _) = cv.wait_timeout(entered, Duration::from_millis(10)).unwrap();
                            entered = g;
                        }
                    }
                    let permit =
                        super::super::blobs::IgcPermit::acquire_for_test(usize::MAX, false, || true);
                    if permit.is_none() {
                        let (l, cv) = &*waiter_woke_w;
                        *l.lock().unwrap() = true;
                        cv.notify_all();
                        return PipelineOutcome::Cancelled;
                    }
                    waiter_entered_driver_w.store(true, Ordering::Relaxed);
                    driver_call(|| PipelineOutcome::Compiled)
                }
            },
            move |key| {
                quarantined_rec.lock().unwrap().push(key.to_owned());
                true
            },
            super::super::blobs::igc_gate_seq,
            super::super::blobs::wake_igc_waiters,
            2,
            Duration::from_millis(60),
            Duration::from_millis(10),
            &cancel,
            &|_| {},
        );
        let elapsed = started.elapsed();

        // Worker 2 must have woken cleanly on cancel BEFORE Worker 1 is released.
        let woke_deadline = Instant::now() + Duration::from_secs(2);
        {
            let (l, cv) = &*waiter_woke;
            let mut woke = l.lock().unwrap();
            while !*woke && Instant::now() < woke_deadline {
                let (g, _) = cv.wait_timeout(woke, Duration::from_millis(10)).unwrap();
                woke = g;
            }
            assert!(*woke, "permit waiter must wake cleanly when escape triggers");
        }
        assert!(
            !waiter_entered_driver.load(Ordering::Relaxed),
            "cancelled permit waiter must skip driver_call cleanly"
        );

        // Release Worker 1 so its permit drops cleanly and IGC_GATE returns to 0.
        {
            let (l, cv) = &*release_holder;
            *l.lock().unwrap() = true;
            cv.notify_all();
        }
        {
            let (l, cv) = &*holder_exited;
            let mut exited = l.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !*exited && Instant::now() < deadline {
                let (g, _) = cv.wait_timeout(exited, Duration::from_millis(10)).unwrap();
                exited = g;
            }
            assert!(*exited, "holder worker must exit cleanly after release");
        }

        assert!(elapsed < Duration::from_secs(2), "permit-starved warm must escape ({elapsed:?})");
        assert!(stats.escaped);
        assert_eq!(stats.total, 2);
        assert_eq!(stats.done, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.built, 0);
        assert_eq!(stats.cached, 0);
        assert_eq!(
            *quarantined_keys.lock().unwrap(),
            vec!["job-holder".to_owned()],
            "only the hung permit holder may be quarantined, never the blocked permit waiter"
        );
        assert_eq!(super::super::blobs::igc_waiters(), 0);
    }

    #[test]
    fn woken_permit_waiter_transitioning_to_driver_call_does_not_false_escape() {
        let permits_held = Arc::new((Mutex::new(0usize), Condvar::new()));
        let permits_held_w = Arc::clone(&permits_held);
        let hung_in_driver = Arc::new((Mutex::new(false), Condvar::new()));
        let hung_in_driver_w = Arc::clone(&hung_in_driver);
        let release_helper = Arc::new((Mutex::new(false), Condvar::new()));
        let release_helper_w = Arc::clone(&release_helper);
        let release_hung = Arc::new((Mutex::new(false), Condvar::new()));
        let release_hung_w = Arc::clone(&release_hung);
        let hung_exited = Arc::new((Mutex::new(false), Condvar::new()));
        let hung_exited_w = Arc::clone(&hung_exited);
        let woken_completed = Arc::new(AtomicBool::new(false));
        let woken_completed_w = Arc::clone(&woken_completed);
        let cancel = AtomicBool::new(false);

        let stats = warm_pipelines_with(
            &["job-hung", "job-helper", "job-woken"],
            |k| (*k).to_owned(),
            move |k| {
                if *k == "job-hung" {
                    let Some(_permit) =
                        super::super::blobs::IgcPermit::acquire_for_test(2, true, || false)
                    else {
                        return PipelineOutcome::Cancelled;
                    };
                    {
                        let (l, cv) = &*permits_held_w;
                        *l.lock().unwrap() += 1;
                        cv.notify_all();
                    }
                    let out = driver_call(|| {
                        {
                            let (l, cv) = &*hung_in_driver_w;
                            *l.lock().unwrap() = true;
                            cv.notify_all();
                        }
                        let (l, cv) = &*release_hung_w;
                        let mut go = l.lock().unwrap();
                        while !*go {
                            let (g, _) = cv.wait_timeout(go, Duration::from_millis(5)).unwrap();
                            go = g;
                        }
                        PipelineOutcome::Compiled
                    });
                    drop(_permit);
                    {
                        let (l, cv) = &*hung_exited_w;
                        *l.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    out
                } else if *k == "job-helper" {
                    let Some(_permit) =
                        super::super::blobs::IgcPermit::acquire_for_test(2, true, || false)
                    else {
                        return PipelineOutcome::Cancelled;
                    };
                    {
                        let (l, cv) = &*permits_held_w;
                        *l.lock().unwrap() += 1;
                        cv.notify_all();
                    }
                    // Stagger `job-helper`'s entry into `driver_call` well after `job-hung` so
                    // `job-hung` always times out first without `job-helper` racing the same tick.
                    {
                        let (l, cv) = &*hung_in_driver_w;
                        let mut started = l.lock().unwrap();
                        while !*started {
                            let (g, _) = cv.wait_timeout(started, Duration::from_millis(5)).unwrap();
                            started = g;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(75));
                    driver_call(|| {
                        let (l, cv) = &*release_helper_w;
                        let mut go = l.lock().unwrap();
                        while !*go {
                            let (g, _) = cv.wait_timeout(go, Duration::from_millis(5)).unwrap();
                            go = g;
                        }
                        PipelineOutcome::Compiled
                    })
                } else {
                    // Wait until both permits are held so this worker genuinely parks in WaitingPermit.
                    {
                        let (l, cv) = &*permits_held_w;
                        let mut held = l.lock().unwrap();
                        while *held < 2 {
                            let (g, _) = cv.wait_timeout(held, Duration::from_millis(5)).unwrap();
                            held = g;
                        }
                    }
                    let Some(_permit) =
                        super::super::blobs::IgcPermit::acquire_for_test(2, true, || false)
                    else {
                        return PipelineOutcome::Cancelled;
                    };
                    // Hold in the post-acquire -> pre-driver_call gap across multiple
                    // watchdog polls: the old igc_waiters() TOCTOU falsely escaped here.
                    std::thread::sleep(Duration::from_millis(35));
                    let out = driver_call(|| {
                        std::thread::sleep(Duration::from_millis(15));
                        woken_completed_w.store(true, Ordering::Release);
                        // Release the hung holder now that job-woken proved no false escape occurred.
                        let (l, cv) = &*release_hung_w;
                        *l.lock().unwrap() = true;
                        cv.notify_all();
                        PipelineOutcome::Compiled
                    });
                    out
                }
            },
            move |key| {
                if key == "job-hung" {
                    // Wait briefly so job-woken is parked in WaitingPermit, then let job-helper
                    // finish and hand its permit to job-woken while left drops 3 -> 2.
                    let deadline = Instant::now() + Duration::from_millis(200);
                    while super::super::blobs::igc_waiters() == 0 && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    let (l, cv) = &*release_helper;
                    *l.lock().unwrap() = true;
                    cv.notify_all();
                }
                true
            },
            super::super::blobs::igc_gate_seq,
            super::super::blobs::wake_igc_waiters,
            3,
            Duration::from_millis(150),
            Duration::from_millis(10),
            &cancel,
            &|_| {},
        );

        // Ensure hung worker exited cleanly so IGC_GATE returns to 0.
        {
            let (l, cv) = &*release_hung;
            *l.lock().unwrap() = true;
            cv.notify_all();
        }
        {
            let (l, cv) = &*hung_exited;
            let mut exited = l.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !*exited && Instant::now() < deadline {
                let (g, _) = cv.wait_timeout(exited, Duration::from_millis(10)).unwrap();
                exited = g;
            }
            assert!(*exited, "hung worker must exit cleanly after release");
        }

        assert!(
            woken_completed.load(Ordering::Acquire),
            "permit-woken worker must complete driver_call without being aborted by false escape"
        );
        assert!(!stats.escaped, "healthy run with woken permit waiter must not false-escape");
        assert_eq!(stats.total, 3);
        assert_eq!(stats.built, 2);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.done, 3);
        assert_eq!(super::super::blobs::igc_waiters(), 0);
    }

    #[test]
    fn stage2_memory_gate_and_drawn_only_filter_handle_boundaries() {
        assert!(!should_evict_dxil_before_stage2(0, 0));
        assert!(!should_evict_dxil_before_stage2(4096, 6144));
        assert!(should_evict_dxil_before_stage2(4095, 8192));
        assert!(should_evict_dxil_before_stage2(8192, 6143));

        let items = vec!["aaa", "bbb", "ccc"];
        let empty = HashSet::new();
        assert_eq!(filter_by_drawn_keys(items.clone(), &empty, |s| s), (items.clone(), false));

        let unmatched = HashSet::from(["zzz".to_owned()]);
        assert_eq!(filter_by_drawn_keys(items.clone(), &unmatched, |s| s), (items.clone(), false));

        let drawn = HashSet::from(["aaa".to_owned(), "ccc".to_owned()]);
        assert_eq!(filter_by_drawn_keys(items, &drawn, |s| s), (vec!["aaa", "ccc"], true));
    }

    #[test]
    fn gc7_warm_skip_suppressed() {
        assert!(gc7_suppress_warm_skip("90f66a7ce8cd6085", "compute"));
        assert!(!gc7_suppress_warm_skip("8bbcbda6008eaa37", "compute"));
        assert!(!gc7_suppress_warm_skip("df3aef23e6df0b24", "compute"));
        assert!(!gc7_suppress_warm_skip("90f66a7ce8cd6085", "pixel"));
    }

    #[test]
    fn warm_stage1_skips_shaders_only_when_all_referencing_pipelines_warm_skip_and_respects_verify_and_gc7() {
        use super::super::manifest::Mode;

        struct MockPipeline {
            shaders: &'static [usize],
            is_bad: bool,
            is_left_out: bool,
            has_gc7: bool,
            expected_on_disk: Option<bool>,
        }

        // Shader 1: only referenced by p_skip1 + p_skip2 (both Warm::Skip) -> SKIP.
        // Shader 2: shared between p_skip2 (Warm::Skip) and p_uncached (not on disk) -> KEEP.
        // Shader 3: referenced by p_gc7 (on disk, but GC_7 suppresses Warm::Skip) -> KEEP.
        // Shader 4: referenced by p_bad (on disk, but is_bad_key) -> KEEP.
        // Shader 5: unreferenced / not in any pipeline -> KEEP (never in returned skip set).
        let pipelines = [
            MockPipeline { shaders: &[1], is_bad: false, is_left_out: false, has_gc7: false, expected_on_disk: Some(true) },
            MockPipeline { shaders: &[1, 2], is_bad: false, is_left_out: false, has_gc7: false, expected_on_disk: Some(true) },
            MockPipeline { shaders: &[2], is_bad: false, is_left_out: false, has_gc7: false, expected_on_disk: Some(false) },
            MockPipeline { shaders: &[3], is_bad: false, is_left_out: false, has_gc7: true, expected_on_disk: Some(true) },
            MockPipeline { shaders: &[4], is_bad: true, is_left_out: false, has_gc7: false, expected_on_disk: Some(true) },
        ];

        let skippable_on = skippable_stage1_shaders(
            &pipelines,
            |p| p.shaders.iter().copied(),
            |p| pipeline_warm_skips(Mode::On, true, p.is_bad, p.is_left_out, p.has_gc7, p.expected_on_disk),
        );
        assert_eq!(skippable_on, HashSet::from([1usize]));
        assert!(!skippable_on.contains(&2), "shared shader needed by uncached pipeline must not skip");
        assert!(!skippable_on.contains(&3), "GC_7 pipeline shader must not skip");
        assert!(!skippable_on.contains(&4), "bad-key pipeline shader must not skip");
        assert!(!skippable_on.contains(&5), "unreferenced shader must never skip");

        // Under Mode::Verify or Mode::Off, NO shader is skipped.
        for mode in [Mode::Verify, Mode::Off] {
            let skippable = skippable_stage1_shaders(
                &pipelines,
                |p| p.shaders.iter().copied(),
                |p| pipeline_warm_skips(mode, true, p.is_bad, p.is_left_out, p.has_gc7, p.expected_on_disk),
            );
            assert!(skippable.is_empty(), "mode {mode:?} must never skip Stage 1 shaders");
        }

        // Verify WarmProgress/WarmSummary accounting: skipped shaders count as `cached` and `done`.
        let p_all_skipped = shader_stage_progress(10, 10, 0, 0, 0);
        assert_eq!((p_all_skipped.done, p_all_skipped.total, p_all_skipped.cached, p_all_skipped.built, p_all_skipped.failed), (10, 10, 10, 0, 0));

        let p_mixed = shader_stage_progress(10, 6, 4, 1, 2);
        assert_eq!((p_mixed.done, p_mixed.total, p_mixed.cached, p_mixed.built, p_mixed.failed), (10, 10, 8, 1, 1));
    }

    #[test]
    fn compute_only_blob_mode_ignores_preexisting_graphics_hits_in_stage1_stage2_and_manifest_notes() {
        use super::super::blobs::BlobMode;
        use super::super::manifest::{Mode, Warm};

        struct KindPipeline {
            shaders: &'static [usize],
            is_compute: bool,
            expected_on_disk: Option<bool>,
        }

        // Preexisting `all` cache has BOTH a graphics blob (shader 10) and a compute blob (shader 20) on disk.
        let pipelines = [
            KindPipeline { shaders: &[10], is_compute: false, expected_on_disk: Some(true) },
            KindPipeline { shaders: &[20], is_compute: true, expected_on_disk: Some(true) },
        ];

        // Under `all`, both graphics and compute pipelines skip Stage 1 and Stage 2 and note manifest entries.
        let all_skips = skippable_stage1_shaders(
            &pipelines,
            |p| p.shaders.iter().copied(),
            |p| {
                let enabled = BlobMode::All.enabled_for(p.is_compute);
                pipeline_warm_skips(Mode::On, enabled, false, false, false, p.expected_on_disk)
            },
        );
        assert_eq!(all_skips, HashSet::from([10usize, 20usize]));

        // Switching `all -> compute`: preexisting graphics blob on disk MUST NOT skip Stage 1,
        // MUST NOT take Warm::Skip in Stage 2, and MUST NOT update manifest notes.
        let compute_only_skips = skippable_stage1_shaders(
            &pipelines,
            |p| p.shaders.iter().copied(),
            |p| {
                let enabled = BlobMode::ComputeOnly.enabled_for(p.is_compute);
                pipeline_warm_skips(Mode::On, enabled, false, false, false, p.expected_on_disk)
            },
        );
        assert_eq!(compute_only_skips, HashSet::from([20usize]));
        assert!(!compute_only_skips.contains(&10), "graphics shader must not skip under compute-only mode");

        let gfx_enabled = BlobMode::ComputeOnly.enabled_for(false);
        let cmp_enabled = BlobMode::ComputeOnly.enabled_for(true);
        assert_eq!(stage2_warm_decision(Mode::On, gfx_enabled, true, true), Warm::Normal);
        assert_eq!(stage2_warm_decision(Mode::On, cmp_enabled, true, true), Warm::Skip);
        assert!(!should_note_warm_manifest(gfx_enabled));
        assert!(should_note_warm_manifest(cmp_enabled));
    }

    #[test]
    fn warm_live_cancel_skips_manifest_verify_note_and_forget() {
        // Live shutdown/ending cancel while `offline_cancelled()` is false.
        assert!(!offline_cancelled());

        let verified = AtomicUsize::new(0);
        let noted = AtomicUsize::new(0);
        let forgotten = AtomicUsize::new(0);
        let outcome = finish_warm_pipeline::<u32>(
            WarmCreate::Cancelled,
            true,
            || true,
            || {
                verified.fetch_add(1, Ordering::Relaxed);
                false
            },
            || {
                noted.fetch_add(1, Ordering::Relaxed);
            },
            || {
                forgotten.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert!(matches!(outcome, PipelineOutcome::Cancelled));
        assert_eq!(verified.load(Ordering::Relaxed), 0);
        assert_eq!(noted.load(Ordering::Relaxed), 0);
        assert_eq!(forgotten.load(Ordering::Relaxed), 0);

        // Non-Made failure arriving as `create_cancelled() == true` (still with
        // `offline_cancelled() == false`) also skips verify/note/forget.
        let outcome_failed_cancelled = finish_warm_pipeline::<u32>(
            WarmCreate::Failed,
            true,
            || true,
            || {
                verified.fetch_add(1, Ordering::Relaxed);
                false
            },
            || {
                noted.fetch_add(1, Ordering::Relaxed);
            },
            || {
                forgotten.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert!(matches!(outcome_failed_cancelled, PipelineOutcome::Cancelled));
        assert_eq!(verified.load(Ordering::Relaxed), 0);
        assert_eq!(noted.load(Ordering::Relaxed), 0);
        assert_eq!(forgotten.load(Ordering::Relaxed), 0);

        // Control: non-cancelled unverified failure forgets manifest entry once.
        let outcome_failed = finish_warm_pipeline::<u32>(
            WarmCreate::Failed,
            true,
            || false,
            || {
                verified.fetch_add(1, Ordering::Relaxed);
                false
            },
            || {
                noted.fetch_add(1, Ordering::Relaxed);
            },
            || {
                forgotten.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert!(matches!(outcome_failed, PipelineOutcome::Failed));
        assert_eq!(verified.load(Ordering::Relaxed), 1);
        assert_eq!(noted.load(Ordering::Relaxed), 0);
        assert_eq!(forgotten.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn compute_preparation_state_enforces_strict_ready_rules() {
        // Default must never claim Ready.
        assert_eq!(PreparationStatus::default().state, PreparationState::Unknown);
        assert_eq!(PreparationStatus::empty().state, PreparationState::Empty);

        // Missing or empty catalog -> Empty.
        assert_eq!(
            compute_preparation_state(false, None, None, None, None, None, None),
            PreparationState::Empty
        );
        assert_eq!(
            compute_preparation_state(true, Some(0), Some(0), Some(0), Some(0), Some(0), Some(0)),
            PreparationState::Empty
        );

        // Ready ONLY when all supported shaders & pipelines are ready and 0 failed.
        assert_eq!(
            compute_preparation_state(
                true,
                Some(100),
                Some(100),
                Some(500),
                Some(498),
                Some(0),
                Some(2)
            ),
            PreparationState::Ready
        );

        // Any failure -> Partial (never Ready).
        assert_eq!(
            compute_preparation_state(
                true,
                Some(100),
                Some(100),
                Some(500),
                Some(499),
                Some(1),
                Some(0)
            ),
            PreparationState::Partial
        );

        // Incomplete ready counts -> Partial.
        assert_eq!(
            compute_preparation_state(
                true,
                Some(100),
                Some(50),
                Some(500),
                Some(0),
                Some(0),
                Some(0)
            ),
            PreparationState::Partial
        );

        // Zero ready with valid catalog -> Empty.
        assert_eq!(
            compute_preparation_state(
                true,
                Some(100),
                Some(0),
                Some(500),
                Some(0),
                Some(0),
                Some(0)
            ),
            PreparationState::Empty
        );

        // Indeterminate counts -> Unknown (never Ready).
        assert_eq!(
            compute_preparation_state(true, Some(100), None, Some(500), None, Some(0), Some(0)),
            PreparationState::Unknown
        );
        // Partial shaders ready + unknown pipelines ready -> Partial (never Ready).
        assert_eq!(
            compute_preparation_state(
                true,
                Some(100),
                Some(100),
                Some(500),
                None,
                Some(0),
                Some(0)
            ),
            PreparationState::Partial
        );
    }

    #[test]
    fn inspect_preparation_nonexistent_dir_is_read_only_and_empty() {
        let root = std::env::temp_dir().join(format!(
            "larp-warm-inspect-empty-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let pipelines = root.join("pipelines");
        assert!(!root.exists());
        let status = inspect_preparation(&pipelines);
        assert_eq!(status.state, PreparationState::Empty);
        assert_eq!(status.shaders_total, None);
        assert_eq!(status.pipelines_total, None);
        assert!(
            !root.exists(),
            "inspect_preparation must not create any directories or files"
        );
    }

    #[test]
    fn shader_cache_key_matches_pipeline_cache_key_encoding() {
        struct DummyConverter;
        impl larp_pipeline::Converter for DummyConverter {
            fn id(&self) -> &'static str {
                "shader.dxil"
            }
            fn version(&self) -> u32 {
                2
            }
            fn convert(&self, _input: &[u8]) -> anyhow::Result<Vec<u8>> {
                Ok(Vec::new())
            }
        }

        let build = [0xABu8; 32];
        let wave32 = true;
        let container = b"DXBC-test-container-bytes";
        let rules = larp_shader::emit::rules_for(container);
        let diag = larp_shader::emit::differs_by_diagnostics(container);
        let input = [
            &build[..],
            &[u8::from(wave32)],
            &[u8::from(diag)],
            &rules[..],
            container,
        ]
        .concat();
        let expected_hex = larp_pipeline::CacheKey::new(&DummyConverter, &input).to_hex();
        let got_bytes = shader_cache_key(&build, wave32, container);
        let parsed = parse_shader_cache_key_parts(&expected_hex[..2], &expected_hex[2..]).unwrap();
        assert_eq!(got_bytes, parsed);
    }

    #[test]
    fn warm_pipelines_counts_unsupported_in_done_not_failed() {
        let cancel = AtomicBool::new(false);
        let stats = warm_pipelines_with(
            &["ok-cached", "ok-compiled", "left-out"],
            |k| (*k).to_owned(),
            |k| match *k {
                "ok-cached" => PipelineOutcome::Cached,
                "ok-compiled" => PipelineOutcome::Compiled,
                _ => PipelineOutcome::Unsupported,
            },
            |_| false,
            || 0,
            || {},
            2,
            Duration::from_secs(5),
            Duration::from_millis(10),
            &cancel,
            &|_| {},
        );
        assert_eq!(stats.total, 3);
        assert_eq!(stats.done, 3);
        assert_eq!(stats.cached, 1);
        assert_eq!(stats.built, 1);
        assert_eq!(stats.unsupported, 1);
        assert_eq!(stats.failed, 0);
        assert!(!stats.escaped);
    }
}
