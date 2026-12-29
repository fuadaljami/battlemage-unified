//! OS / D3D12 commit-refusal (`E_OUTOFMEMORY` / `ERROR_NOT_ENOUGH_MEMORY` /
//! `ERROR_COMMITMENT_LIMIT`) emergency reclaim and bounded single retry.
//!
//! Always active by default (zero extra env vars): when D3D12 refuses a heap or
//! resource on a healthy device (`GetDeviceRemovedReason() == S_OK`) due to
//! commit or memory exhaustion, one strictly non-reentrant synchronous reclaim
//! pass runs (guarded by TLS [`GivingGuard`]) and the allocation is retried at
//! most once. Never retries on device removal or non-OOM errors, never touches
//! `keep_command_memory` (`#2246`), and never acquires pool mutexes in a
//! blocking order that can deadlock against allocation callers.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::core::HRESULT;

/// `E_OUTOFMEMORY` (`0x8007000E`).
const HR_E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_NOT_ENOUGH_MEMORY = 8)` (`0x80070008`).
const HR_NOT_ENOUGH_MEMORY: i32 = 0x8007_0008_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_COMMITMENT_LIMIT = 1455)` (`0x800705AF`).
const HR_COMMITMENT_LIMIT: i32 = 0x8007_05AF_u32 as i32;

/// Whether `hr` is an out-of-memory or commit-limit refusal (never
/// `DXGI_ERROR_DEVICE_REMOVED`, `E_INVALIDARG`, etc.).
#[inline]
pub(crate) fn is_oom_hresult(hr: HRESULT) -> bool {
    matches!(hr.0, HR_E_OUTOFMEMORY | HR_NOT_ENOUGH_MEMORY | HR_COMMITMENT_LIMIT)
}

thread_local! {
    static GIVING: Cell<bool> = const { Cell::new(false) };
}

/// Strictly non-reentrant per-thread guard for emergency reclaim and single retry.
pub(crate) struct GivingGuard;

impl GivingGuard {
    pub(crate) fn try_enter() -> Option<Self> {
        GIVING.with(|g| if g.replace(true) { None } else { Some(Self) })
    }
}

impl Drop for GivingGuard {
    fn drop(&mut self) {
        GIVING.with(|g| g.set(false));
    }
}

static COMMIT_REFUSED: AtomicU64 = AtomicU64::new(0);
static COMMIT_RECOVERED: AtomicU64 = AtomicU64::new(0);
static COMMIT_REFUSED_AGAIN: AtomicU64 = AtomicU64::new(0);
static COMMIT_RECLAIMED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Commit-refusal recovery counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommitStats {
    pub(crate) refused: u64,
    pub(crate) recovered: u64,
    pub(crate) refused_again: u64,
    pub(crate) reclaimed_bytes: u64,
}

pub(crate) fn stats() -> CommitStats {
    CommitStats {
        refused: COMMIT_REFUSED.load(Ordering::Relaxed),
        recovered: COMMIT_RECOVERED.load(Ordering::Relaxed),
        refused_again: COMMIT_REFUSED_AGAIN.load(Ordering::Relaxed),
        reclaimed_bytes: COMMIT_RECLAIMED_BYTES.load(Ordering::Relaxed),
    }
}

fn log_allowed() -> bool {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

/// Inner emergency reclaim pass executed with [`GivingGuard`] already held.
///
/// Every pool trim uses non-blocking `try_lock` or leaf locks and drops freed
/// resources outside pool mutexes, so this never deadlocks against allocation
/// callers and never touches `keep_command_memory` (`#2246`).
fn reclaim_emergency_inner() -> u64 {
    let before_tex = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    crate::mips::trim_kept_nonblocking(crate::commit_pressure::CommitPressure::Critical);
    crate::host::drain_retired();
    crate::resource::reap_evicted_held();
    let tex_freed = crate::texheap::trim_empty(0);
    crate::detile_gpu::trim_idle_nonblocking();
    let buf_freed = crate::heaps::trim_empty_all();
    let finished = crate::host::finished();
    let now_ms = crate::host::now_ms();
    crate::shadow::trim_uploads_aggressive(finished, now_ms);
    crate::heapfeed::trim_uploads_aggressive(finished, now_ms);
    crate::scatter::trim_uploads_aggressive(finished, now_ms);
    let snap_freed = crate::shadow::trim_snapshots();
    let after_tex = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    before_tex
        .saturating_sub(after_tex)
        .max(tex_freed)
        .saturating_add(buf_freed)
        .saturating_add(snap_freed)
}

/// One synchronous non-reentrant emergency reclaim pass.
/// Re-entrant calls on the same thread immediately return `0`.
///
/// Callers must not hold pool mutexes (`cardmem::LOOK`, `heaps::POOLS`,
/// `texheap`, or `shadow` locks) across this call.
#[allow(dead_code)]
pub(crate) fn reclaim_emergency() -> u64 {
    let Some(_guard) = GivingGuard::try_enter() else {
        return 0;
    };
    reclaim_emergency_inner()
}

/// Runs `attempt` and, on an OOM/commit refusal on a healthy device outside
/// an active [`GivingGuard`], runs `reclaim` once and retries `attempt`
/// exactly once. Pure seam for unit testing without a D3D12 device.
pub(crate) fn retry_once_with<T, E>(
    what: &str,
    bytes: u64,
    is_oom: impl Fn(&E) -> bool,
    device_healthy: impl FnOnce() -> bool,
    reclaim: impl FnOnce() -> u64,
    mut attempt: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let err = match attempt() {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    if !is_oom(&err) {
        return Err(err);
    }
    COMMIT_REFUSED.fetch_add(1, Ordering::Relaxed);
    let Some(_guard) = GivingGuard::try_enter() else {
        return Err(err);
    };
    if !device_healthy() {
        return Err(err);
    }
    let reclaimed = reclaim();
    match attempt() {
        Ok(v) => {
            COMMIT_RECOVERED.fetch_add(1, Ordering::Relaxed);
            COMMIT_RECLAIMED_BYTES.fetch_add(reclaimed, Ordering::Relaxed);
            if log_allowed() {
                tracing::warn!(
                    what,
                    requested_mb = bytes >> 20,
                    reclaimed_mb = reclaimed >> 20,
                    recovered_total = COMMIT_RECOVERED.load(Ordering::Relaxed),
                    "card memory: D3D12 allocation recovered on single retry after emergency reclaim"
                );
            }
            Ok(v)
        }
        Err(again) => {
            COMMIT_REFUSED_AGAIN.fetch_add(1, Ordering::Relaxed);
            if log_allowed() {
                tracing::warn!(
                    what,
                    requested_mb = bytes >> 20,
                    reclaimed_mb = reclaimed >> 20,
                    refused_again_total = COMMIT_REFUSED_AGAIN.load(Ordering::Relaxed),
                    "card memory: D3D12 allocation still refused after emergency reclaim and single retry"
                );
            }
            Err(again)
        }
    }
}

#[inline]
fn device_is_healthy(device: &ID3D12Device) -> bool {
    // SAFETY: plain read-only query on a live D3D12 device.
    unsafe { device.GetDeviceRemovedReason() }.is_ok()
}

/// [`retry_once_with`] for a D3D12 allocation returning `windows::core::Result`.
pub(crate) fn retry_d3d12_oom<T>(
    device: &ID3D12Device,
    what: &str,
    bytes: u64,
    attempt: impl FnMut() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    retry_once_with(
        what,
        bytes,
        |e: &windows::core::Error| is_oom_hresult(e.code()),
        || device_is_healthy(device),
        reclaim_emergency_inner,
        attempt,
    )
}

/// [`retry_once_with`] for FFI D3D12MA calls returning `Result<T, HRESULT>`.
pub(crate) fn retry_hresult_oom<T>(
    device: &ID3D12Device,
    what: &str,
    bytes: u64,
    attempt: impl FnMut() -> Result<T, HRESULT>,
) -> Result<T, HRESULT> {
    retry_once_with(
        what,
        bytes,
        |hr: &HRESULT| is_oom_hresult(*hr),
        || device_is_healthy(device),
        reclaim_emergency_inner,
        attempt,
    )
}

/// Compact telemetry fragment appended to `cardmem::line`.
pub(crate) fn summary_line() -> String {
    let s = stats();
    format!(
        "; commit give-back: {} refused, {} recovered ({} MB reclaimed), {} refused again",
        s.refused,
        s.recovered,
        s.reclaimed_bytes >> 20,
        s.refused_again,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const OOM: HRESULT = HRESULT(HR_E_OUTOFMEMORY);
    const NOT_ENOUGH: HRESULT = HRESULT(HR_NOT_ENOUGH_MEMORY);
    const COMMIT_LIMIT: HRESULT = HRESULT(HR_COMMITMENT_LIMIT);
    const INVALID: HRESULT = HRESULT(0x8007_0057_u32 as i32);
    const DEVICE_REMOVED: HRESULT = HRESULT(0x887A_0005_u32 as i32);

    #[test]
    fn matches_only_oom_and_commit_hresults() {
        assert!(is_oom_hresult(OOM));
        assert!(is_oom_hresult(NOT_ENOUGH));
        assert!(is_oom_hresult(COMMIT_LIMIT));
        assert!(!is_oom_hresult(INVALID));
        assert!(!is_oom_hresult(DEVICE_REMOVED));
        assert!(!is_oom_hresult(HRESULT(0x887A_0006_u32 as i32)));
    }

    #[test]
    fn transient_oom_succeeds_on_single_retry_with_exact_call_count_two() {
        for err in [OOM, NOT_ENOUGH, COMMIT_LIMIT] {
            let before = stats();
            let (mut calls, mut reclaims) = (0, 0);
            let got: Result<u32, HRESULT> = retry_once_with(
                "transient",
                1 << 20,
                |e| is_oom_hresult(*e),
                || true,
                || {
                    reclaims += 1;
                    4 << 20
                },
                || {
                    calls += 1;
                    if calls == 1 { Err(err) } else { Ok(42) }
                },
            );
            assert_eq!((got, calls, reclaims), (Ok(42), 2, 1), "hr={err:?}");
            assert!(stats().recovered > before.recovered);
        }
    }

    #[test]
    fn permanent_oom_stops_after_one_retry() {
        let before = stats();
        let (mut calls, mut reclaims) = (0, 0);
        let got: Result<u32, HRESULT> = retry_once_with(
            "permanent",
            1 << 20,
            |e| is_oom_hresult(*e),
            || true,
            || {
                reclaims += 1;
                0
            },
            || {
                calls += 1;
                Err(COMMIT_LIMIT)
            },
        );
        assert_eq!((got, calls, reclaims), (Err(COMMIT_LIMIT), 2, 1));
        assert!(stats().refused_again > before.refused_again);
    }

    #[test]
    fn non_oom_and_device_removed_do_zero_retries() {
        for err in [INVALID, DEVICE_REMOVED] {
            let mut calls = 0;
            let got: Result<u32, HRESULT> = retry_once_with(
                "non-oom",
                0,
                |e| is_oom_hresult(*e),
                || true,
                || panic!("non-OOM must never reclaim"),
                || {
                    calls += 1;
                    Err(err)
                },
            );
            assert_eq!((got, calls), (Err(err), 1));
        }

        // OOM on a removed device must never reclaim or retry.
        let mut calls = 0;
        let got: Result<u32, HRESULT> = retry_once_with(
            "device-removed",
            0,
            |e| is_oom_hresult(*e),
            || false,
            || panic!("removed device must never reclaim"),
            || {
                calls += 1;
                Err(OOM)
            },
        );
        assert_eq!((got, calls), (Err(OOM), 1));
    }

    #[test]
    fn nested_call_inside_giving_guard_does_not_recurse() {
        let (mut outer_calls, mut inner_calls, mut inner_reclaims) = (0, 0, 0);
        let got: Result<u32, HRESULT> = retry_once_with(
            "outer",
            1 << 20,
            |e| is_oom_hresult(*e),
            || true,
            || {
                // Direct nested reclaim returns 0 immediately.
                assert_eq!(reclaim_emergency(), 0);
                // Nested allocation retry must not reclaim or retry again.
                let nested: Result<u32, HRESULT> = retry_once_with(
                    "inner",
                    1 << 20,
                    |e| is_oom_hresult(*e),
                    || true,
                    || {
                        inner_reclaims += 1;
                        1
                    },
                    || {
                        inner_calls += 1;
                        Err(OOM)
                    },
                );
                assert_eq!(nested, Err(OOM));
                2 << 20
            },
            || {
                outer_calls += 1;
                if outer_calls == 1 { Err(OOM) } else { Ok(7) }
            },
        );
        assert_eq!((got, outer_calls, inner_calls, inner_reclaims), (Ok(7), 2, 1, 0));

        // Guard resets cleanly after exit (even if entered standalone).
        let guard = GivingGuard::try_enter().expect("guard free after retry");
        assert!(GivingGuard::try_enter().is_none());
        drop(guard);
        assert!(GivingGuard::try_enter().is_some());
    }
}
