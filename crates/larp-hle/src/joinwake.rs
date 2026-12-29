//! `LARP_JOIN_WAKE=0|off|report|1|on|all` (opt-in, default off): when the
//! title's main thread enters a task-graph join (`TaskGraph_WaitAndReset`,
//! title+0x5098940) with the graph not done, job workers sleeping while work
//! sits queued in pools 0 and 1 are woken by the title's own wake loop
//! (`Job_PoolWakeWorkers`, title+0x4da4240), instead of waiting for whatever
//! next signals them.
//!
//! Safety contract:
//! - When `LARP_JOIN_WAKE` is unset, `0`, `off`, `false`, `no`, or invalid,
//!   no detour is installed and zero runtime overhead is added.
//! - On non-retail builds (`blake3 != RETAIL_BLAKE3`), truncated images, or
//!   any single-byte prologue mismatch across `TaskGraph_WaitAndReset`,
//!   `Job_PoolWakeWorkers`, pool creation, or the queue-empty test, install
//!   fails closed with a warning and patches nothing.
//! - Pool descriptors (`workers`, `queues`, `index`, `n`, `levels`) are read
//!   with volatile loads and strict pointer/range validation; malformed or
//!   uninitialized pools are skipped cleanly without panicking.
//!
//! Promote / remove plan (`AGENTS.md` §3):
//! - Default is `off` in this initial commit for clean live A/B (`off` vs
//!   `report` vs `1`) across both GPU-bound (`island-road`/`downtown`) and
//!   CPU-bound (`fast-drive`) routes plus `LARP_CARD_TIMES=1`.
//! - If `LARP_JOIN_WAKE=1` delivers a verified reduction in main-thread join
//!   stalls (`BetweenLists`/`Unsent`) or p99 frame time with zero stability
//!   regressions, promote `1` to default; if flat or regressive, remove the
//!   switch and revert the hook cleanly.
//!
//! Ported from `ref-hyperport` (`crates/larp-hle/src/joinwake.rs`), originally
//! from MrEikka/jaxe & VictoryX-dev/Revive#106 (GPL-3.0-or-later).

use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize};
use std::time::Duration;

use larp_game::hooks::{self, JoinWake, RETAIL_BLAKE3};
use larp_loader::callhook::{self, Regs};

use crate::clarity::{check_code_range, check_readable_data_range};

const POOL_COUNT: usize = 2;
const MAX_WORKERS: u32 = 64;
const MAX_LEVELS: i32 = 16;
const WORKER_STRIDE: usize = 0x40;
const WORKER_BUSY_OFFSET: usize = 0x10;
const QUEUE_STRIDE: usize = 0x6008;
const MAX_QUEUE_DEPTH: u32 = 2048;

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x0000_8000_0000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off = 0,
    Report = 1,
    Queued = 2,
    All = 3,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PoolHeader {
    workers: usize,
    queues: usize,
    index: u32,
    n: u32,
    levels: i32,
}

static MODE: AtomicU32 = AtomicU32::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static POOLS_ADDR: AtomicUsize = AtomicUsize::new(0);
static POOL_STRIDE: AtomicUsize = AtomicUsize::new(0);
static WAKE_WORKERS_ADDR: AtomicUsize = AtomicUsize::new(0);
static MAIN_JOIN_RET: AtomicU64 = AtomicU64::new(0);
static MAIN_TID: AtomicU32 = AtomicU32::new(0);

static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn mode() -> Mode {
    match MODE.load(Acquire) {
        1 => Mode::Report,
        2 => Mode::Queued,
        3 => Mode::All,
        _ => Mode::Off,
    }
}

fn parse_mode_raw(raw: Option<&str>) -> Result<Mode, String> {
    match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("0" | "off" | "false" | "no") => Ok(Mode::Off),
        Some("report") => Ok(Mode::Report),
        Some("1" | "on" | "true" | "yes") => Ok(Mode::Queued),
        Some("all") => Ok(Mode::All),
        Some(other) => Err(other.to_owned()),
    }
}

#[cfg(test)]
fn parse_mode(raw: Option<&str>) -> Mode {
    parse_mode_raw(raw).unwrap_or(Mode::Off)
}

fn is_valid_user_ptr(addr: usize, align: usize) -> bool {
    addr >= MIN_USER_ADDR && addr < MAX_USER_ADDR && align != 0 && (addr % align) == 0
}

fn validate_pool_header(hdr: &PoolHeader, expected_index: usize) -> bool {
    if expected_index >= POOL_COUNT {
        return false;
    }
    if hdr.index as usize != expected_index {
        return false;
    }
    if !(1..=MAX_WORKERS).contains(&hdr.n) || !(0..MAX_LEVELS).contains(&hdr.levels) {
        return false;
    }
    if !is_valid_user_ptr(hdr.workers, 4) || !is_valid_user_ptr(hdr.queues, 4) {
        return false;
    }
    let Some(workers_bytes) = (hdr.n as usize).checked_mul(WORKER_STRIDE) else {
        return false;
    };
    let Some(workers_end) = hdr.workers.checked_add(workers_bytes) else {
        return false;
    };
    let Some(queue_count) = (hdr.levels as usize).checked_add(1) else {
        return false;
    };
    let Some(queues_bytes) = queue_count.checked_mul(QUEUE_STRIDE) else {
        return false;
    };
    let Some(queues_end) = hdr.queues.checked_add(queues_bytes) else {
        return false;
    };
    workers_end <= MAX_USER_ADDR && queues_end <= MAX_USER_ADDR
}

/// Reads and validates a single job pool at `pool_addr` for `expected_index`.
///
/// # Safety
/// `pool_addr` must point to a readable pool descriptor; when its header
/// validates, the `workers` and `queues` arrays it references must be readable.
unsafe fn read_pool(pool_addr: usize, expected_index: usize) -> Option<(u32, u32, u32)> {
    if !is_valid_user_ptr(pool_addr, 8) || expected_index >= POOL_COUNT {
        return None;
    }
    // SAFETY: caller guarantees `pool_addr` is readable.
    let hdr = unsafe {
        PoolHeader {
            workers: (pool_addr as *const usize).read_volatile(),
            queues: ((pool_addr + 8) as *const usize).read_volatile(),
            index: ((pool_addr + 0x10) as *const u32).read_volatile(),
            n: ((pool_addr + 0x14) as *const u32).read_volatile(),
            levels: ((pool_addr + 0x18) as *const i32).read_volatile(),
        }
    };
    if !validate_pool_header(&hdr, expected_index) {
        return None;
    }
    // SAFETY: validated header from the title's live job-pool descriptor.
    let busy: u32 = unsafe {
        (0..hdr.n as usize)
            .map(|k| {
                ((hdr.workers + k * WORKER_STRIDE + WORKER_BUSY_OFFSET) as *const u32)
                    .read_volatile()
                    .min(1)
            })
            .sum()
    };
    // SAFETY: validated header from the title's live job-pool descriptor.
    let queued: u32 = unsafe {
        (0..=hdr.levels as usize)
            .map(|l| {
                let q = hdr.queues + l * QUEUE_STRIDE;
                let push = (q as *const u32).read_volatile();
                let pop = ((q + 4) as *const u32).read_volatile();
                push.wrapping_sub(pop)
            })
            .filter(|&d| d <= MAX_QUEUE_DEPTH)
            .sum()
    };
    Some((hdr.n, busy, queued))
}

fn pool(i: usize) -> Option<(usize, u32, u32, u32)> {
    if i >= POOL_COUNT {
        return None;
    }
    let base = POOLS_ADDR.load(Relaxed);
    let stride = POOL_STRIDE.load(Relaxed);
    let p = base.checked_add(i.checked_mul(stride)?)?;
    // SAFETY: the pool array lives in the title image's verified data range
    // (checked at install); the worker and queue arrays are allocated once at
    // startup and kept alive for the title's lifetime.
    let (n, busy, queued) = unsafe { read_pool(p, i)? };
    Some((p, n, busy, queued))
}

unsafe extern "C" fn entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let (graph, ret) = unsafe { ((*regs).rcx, (*regs).ret) };
    let Ok(graph_addr) = usize::try_from(graph) else {
        return;
    };
    if !is_valid_user_ptr(graph_addr, 4)
        || graph_addr.checked_add(0xb4).is_none_or(|end| end > MAX_USER_ADDR)
    {
        return;
    }
    // SAFETY: plain Win32 query.
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let main = MAIN_TID.load(Relaxed);
    if main == 0 {
        if ret.wrapping_sub(BASE.load(Relaxed) as u64) != MAIN_JOIN_RET.load(Relaxed) {
            return;
        }
        MAIN_TID.store(tid, Relaxed);
    } else if main != tid {
        return;
    }
    // SAFETY: the task-graph object the title is about to read at +0x48; +0xb0
    // is in the same object.
    let (count, nodes) = unsafe {
        (
            ((graph_addr + 0x48) as *const u32).read_volatile(),
            ((graph_addr + 0xb0) as *const u32).read_volatile(),
        )
    };
    if count == 0 || nodes == 0 {
        return;
    }
    COUNTS[0].fetch_add(1, Relaxed);
    let m = mode();
    let wake_addr = WAKE_WORKERS_ADDR.load(Relaxed);
    let mut helped = false;
    for i in 0..POOL_COUNT {
        let Some((pool_addr, n, busy, queued)) = pool(i) else {
            continue;
        };
        if queued > 0 && busy < n {
            helped = true;
        }
        let ask = if m == Mode::All {
            n
        } else {
            busy.saturating_add(queued).min(n)
        };
        if matches!(m, Mode::Queued | Mode::All) && ask > busy && wake_addr != 0 {
            COUNTS[2].fetch_add(1, Relaxed);
            COUNTS[3].fetch_add(u64::from(ask - busy), Relaxed);
            type Wake = unsafe extern "C" fn(u64, u32);
            // SAFETY: `Job_PoolWakeWorkers` prologue was verified at install and
            // `pool_addr` was just validated as an initialized job pool.
            unsafe {
                let wake: Wake = std::mem::transmute::<usize, Wake>(wake_addr);
                wake(pool_addr as u64, ask);
            }
        }
    }
    if helped {
        COUNTS[1].fetch_add(1, Relaxed);
    }
}

/// Verifies image bounds, page protections, and every expected prologue byte
/// before any hook is placed.
///
/// # Safety
/// `base` and `image_size` describe the mapped title image; memory reads occur
/// only after `check_code_range` / `check_readable_data_range` confirm
/// committed pages within `[base, base + image_size)`.
unsafe fn verify_sites(spec: &JoinWake, base: usize, image_size: usize) -> Result<(), String> {
    let checks: [(&str, usize, &[u8]); 4] = [
        ("the join entry", spec.wait_reset.rva, spec.wait_reset.entry),
        ("the pool maker", spec.create_pool.rva, spec.create_pool.entry),
        ("the queue-empty test", spec.queue_empty.rva, spec.queue_empty.entry),
        ("the wake loop", spec.wake_workers.rva, spec.wake_workers.entry),
    ];
    for (what, rva, want) in checks {
        let Some(addr) = check_code_range(base, image_size, rva, want.len()) else {
            return Err(format!("{what} at title+{rva:#x} is outside committed code"));
        };
        // SAFETY: `check_code_range` verified committed readable/executable memory.
        let found = unsafe { std::slice::from_raw_parts(addr as *const u8, want.len()) };
        if found != want {
            return Err(format!("{what} at title+{rva:#x} is not the known prologue"));
        }
    }
    let Some(pools_len) = spec.pool_stride.checked_mul(POOL_COUNT) else {
        return Err("job-pool array size overflow".to_owned());
    };
    if check_readable_data_range(base, image_size, spec.pools_rva, pools_len, 8).is_none() {
        return Err(format!(
            "the job pools at title+{:#x} are outside committed data",
            spec.pools_rva
        ));
    }
    if spec.main_join_ret_rva >= image_size as u64 {
        return Err(format!(
            "main join return RVA {:#x} is outside image size {image_size:#x}",
            spec.main_join_ret_rva
        ));
    }
    Ok(())
}

/// Validates mode, build hash, and prologues, then places the entry detour.
/// Returns `Ok(false)` when `mode == Mode::Off` (nothing installed), `Ok(true)`
/// when hooked, or `Err(reason)` when refused without modifying the image.
///
/// # Safety
/// `base` is the mapped title image of `image_size` bytes and no title thread
/// is running yet.
unsafe fn install_with_spec(
    mode: Mode,
    blake3_hex: &str,
    spec: Option<JoinWake>,
    base: usize,
    image_size: usize,
) -> Result<bool, String> {
    if mode == Mode::Off {
        return Ok(false);
    }
    if !blake3_hex.eq_ignore_ascii_case(RETAIL_BLAKE3) {
        return Err(format!("the image {blake3_hex} is not the known retail build"));
    }
    let Some(spec) = spec else {
        return Err("no join_wake hook metadata for this build".to_owned());
    };
    // SAFETY: forwarded from `install_with_spec` contract.
    unsafe { verify_sites(&spec, base, image_size)? };

    let pools_addr = base
        .checked_add(spec.pools_rva)
        .ok_or_else(|| "job-pool address overflow".to_owned())?;
    let wake_addr = base
        .checked_add(spec.wake_workers.rva)
        .ok_or_else(|| "wake loop address overflow".to_owned())?;
    let wait_addr = base
        .checked_add(spec.wait_reset.rva)
        .ok_or_else(|| "join entry address overflow".to_owned())?;

    BASE.store(base, Release);
    POOLS_ADDR.store(pools_addr, Release);
    POOL_STRIDE.store(spec.pool_stride, Release);
    WAKE_WORKERS_ADDR.store(wake_addr, Release);
    MAIN_JOIN_RET.store(spec.main_join_ret_rva, Release);

    // SAFETY: `wait_reset` is a verified function entry (`rsp == 8 mod 16`),
    // its prologue was verified above, and no title thread is running yet.
    if let Err(e) = unsafe { callhook::hook_entry(wait_addr, spec.wait_reset.entry, entered) } {
        return Err(format!("the join's entry not hooked ({e})"));
    }
    MODE.store(mode as u32, Release);
    Ok(true)
}

/// Places the join-entry hook for `LARP_JOIN_WAKE` (opt-in, default off) if
/// enabled and the build hash, image bounds, and function prologues match.
///
/// # Safety
/// `base` is the mapped title image of `image_size` bytes and no title thread
/// runs yet.
pub unsafe fn install(blake3_hex: &str, base: usize, image_size: usize) {
    let raw = std::env::var("LARP_JOIN_WAKE").ok();
    let m = match parse_mode_raw(raw.as_deref()) {
        Ok(Mode::Off) => return,
        Ok(m) => m,
        Err(other) => {
            tracing::warn!(
                "join wake (LARP_JOIN_WAKE={other}): not 0, off, report, 1, on, or all; nothing placed"
            );
            return;
        }
    };
    let spec = hooks::hooks(blake3_hex).and_then(|h| h.join_wake);
    // SAFETY: forwarded from `install`.
    match unsafe { install_with_spec(m, blake3_hex, spec, base, image_size) } {
        Ok(false) => return,
        Err(why) => {
            tracing::warn!("join wake (LARP_JOIN_WAKE): refused: {why}; nothing placed");
            return;
        }
        Ok(true) => {}
    }
    tracing::info!(
        mode = match m {
            Mode::Report => "report",
            Mode::Queued => "1",
            Mode::All => "all",
            Mode::Off => "0",
        },
        "join wake (LARP_JOIN_WAKE): placed at the title's task-graph join (0 disables)"
    );
    if m == Mode::Report {
        let _ = std::thread::Builder::new().name("larp-join-wake".into()).spawn(|| {
            let mut before = [0u64; 4];
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let now: [u64; 4] = std::array::from_fn(|i| COUNTS[i].load(Relaxed));
                let d: [u64; 4] = std::array::from_fn(|i| now[i].wrapping_sub(before[i]));
                before = now;
                tracing::info!(
                    "join wake: main-thread joins with the graph not done {} (work queued while a worker slept in {}); wake calls {}, workers asked {}",
                    d[0],
                    d[1],
                    d[2],
                    d[3],
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_game::hooks::Function;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
    };

    const TEST_WAIT_PROLOGUE: &[u8] = &[0x56, 0x48, 0x83, 0xEC, 0x20];
    const TEST_WAKE_PROLOGUE: &[u8] = &[0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x20];
    const TEST_CREATE_PROLOGUE: &[u8] = &[0x89, 0xC8, 0x49, 0x89, 0xD0, 0x89, 0xCA];
    const TEST_EMPTY_PROLOGUE: &[u8] = &[0x8B, 0x01, 0x8B, 0x49, 0x04, 0x39, 0xC8];

    struct ExecPage {
        ptr: *mut u8,
        len: usize,
    }

    impl ExecPage {
        fn new(len: usize) -> Self {
            // SAFETY: allocates a private test page for prologue verification tests.
            let ptr = unsafe {
                VirtualAlloc(
                    std::ptr::null(),
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            } as *mut u8;
            assert!(!ptr.is_null(), "VirtualAlloc failed");
            Self { ptr, len }
        }

        fn slice(&self) -> &[u8] {
            // SAFETY: owned committed page of `self.len` bytes.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }

        fn write_at(&mut self, offset: usize, bytes: &[u8]) {
            assert!(offset + bytes.len() <= self.len);
            // SAFETY: owned writable page.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(offset), bytes.len());
            }
        }
    }

    impl Drop for ExecPage {
        fn drop(&mut self) {
            // SAFETY: matches `VirtualAlloc` with `MEM_RELEASE` and size 0.
            unsafe {
                VirtualFree(self.ptr.cast(), 0, MEM_RELEASE);
            }
        }
    }

    fn test_spec() -> JoinWake {
        JoinWake {
            wait_reset: Function { rva: 0x0100, entry: TEST_WAIT_PROLOGUE, rip_relative: &[] },
            wake_workers: Function { rva: 0x0200, entry: TEST_WAKE_PROLOGUE, rip_relative: &[] },
            create_pool: Function { rva: 0x0300, entry: TEST_CREATE_PROLOGUE, rip_relative: &[] },
            queue_empty: Function { rva: 0x0400, entry: TEST_EMPTY_PROLOGUE, rip_relative: &[] },
            pools_rva: 0x0500,
            pool_stride: 0x40,
            main_join_ret_rva: 0x0080,
        }
    }

    fn populated_test_page(spec: &JoinWake) -> ExecPage {
        let mut page = ExecPage::new(4096);
        page.write_at(spec.wait_reset.rva, spec.wait_reset.entry);
        page.write_at(spec.wake_workers.rva, spec.wake_workers.entry);
        page.write_at(spec.create_pool.rva, spec.create_pool.entry);
        page.write_at(spec.queue_empty.rva, spec.queue_empty.entry);
        page
    }

    #[test]
    fn parse_mode_defaults_off_and_honors_overrides() {
        assert_eq!(parse_mode(None), Mode::Off);
        assert_eq!(parse_mode(Some("")), Mode::Off);
        assert_eq!(parse_mode(Some("   ")), Mode::Off);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("off")), Mode::Off);
        assert_eq!(parse_mode(Some("OFF")), Mode::Off);
        assert_eq!(parse_mode(Some("false")), Mode::Off);
        assert_eq!(parse_mode(Some("no")), Mode::Off);

        assert_eq!(parse_mode(Some("report")), Mode::Report);
        assert_eq!(parse_mode(Some(" REPORT ")), Mode::Report);

        assert_eq!(parse_mode(Some("1")), Mode::Queued);
        assert_eq!(parse_mode(Some("on")), Mode::Queued);
        assert_eq!(parse_mode(Some("true")), Mode::Queued);
        assert_eq!(parse_mode(Some("yes")), Mode::Queued);

        assert_eq!(parse_mode(Some("all")), Mode::All);

        assert_eq!(parse_mode(Some("bogus")), Mode::Off);
        assert!(parse_mode_raw(Some("bogus")).is_err());
    }

    #[test]
    fn pool_validation_accepts_valid_pool_and_reads_counts() {
        let mut workers = vec![0u32; 4 * (WORKER_STRIDE / 4)];
        // Workers 0 and 2 busy (worker 2 has value 3 -> clamped to 1).
        workers[0 * (WORKER_STRIDE / 4) + (WORKER_BUSY_OFFSET / 4)] = 1;
        workers[2 * (WORKER_STRIDE / 4) + (WORKER_BUSY_OFFSET / 4)] = 3;

        let mut queues = vec![0u32; 3 * (QUEUE_STRIDE / 4)];
        // Level 0: push=10, pop=7 => 3 queued.
        queues[0] = 10;
        queues[1] = 7;
        // Level 1: wrapping push=2, pop=u32::MAX => 3 queued.
        queues[QUEUE_STRIDE / 4] = 2;
        queues[QUEUE_STRIDE / 4 + 1] = u32::MAX;
        // Level 2: huge delta 5000 > MAX_QUEUE_DEPTH => filtered out.
        queues[2 * (QUEUE_STRIDE / 4)] = 5000;
        queues[2 * (QUEUE_STRIDE / 4) + 1] = 0;

        let hdr = PoolHeader {
            workers: workers.as_ptr() as usize,
            queues: queues.as_ptr() as usize,
            index: 1,
            n: 4,
            levels: 2,
        };
        assert!(validate_pool_header(&hdr, 1));
        // SAFETY: `hdr` and its `workers`/`queues` slices live for this call.
        let got = unsafe { read_pool(&hdr as *const PoolHeader as usize, 1) };
        assert_eq!(got, Some((4, 2, 6)));
    }

    #[test]
    fn pool_validation_rejects_malformed_and_out_of_range_pools() {
        let workers = vec![0u32; WORKER_STRIDE / 4];
        let queues = vec![0u32; QUEUE_STRIDE / 4];
        let good = PoolHeader {
            workers: workers.as_ptr() as usize,
            queues: queues.as_ptr() as usize,
            index: 0,
            n: 1,
            levels: 0,
        };
        assert!(validate_pool_header(&good, 0));

        // Null pointers.
        assert!(!validate_pool_header(&PoolHeader { workers: 0, ..good }, 0));
        assert!(!validate_pool_header(&PoolHeader { queues: 0, ..good }, 0));
        // Low/unaligned pointers.
        assert!(!validate_pool_header(&PoolHeader { workers: 0x100, ..good }, 0));
        assert!(!validate_pool_header(&PoolHeader { workers: good.workers + 1, ..good }, 0));
        // Zero and oversized worker counts.
        assert!(!validate_pool_header(&PoolHeader { n: 0, ..good }, 0));
        assert!(!validate_pool_header(&PoolHeader { n: MAX_WORKERS + 1, ..good }, 0));
        assert!(!validate_pool_header(&PoolHeader { n: u32::MAX, ..good }, 0));
        // Negative and oversized priority level counts.
        assert!(!validate_pool_header(&PoolHeader { levels: -1, ..good }, 0));
        assert!(!validate_pool_header(&PoolHeader { levels: MAX_LEVELS, ..good }, 0));
        // Index mismatch and out-of-bounds pool index.
        assert!(!validate_pool_header(&PoolHeader { index: 1, ..good }, 0));
        assert!(!validate_pool_header(&PoolHeader { index: 2, ..good }, 2));
        // Null pool address itself.
        // SAFETY: `read_pool` checks null before dereferencing.
        assert_eq!(unsafe { read_pool(0, 0) }, None);
        // SAFETY: `read_pool` checks `expected_index < POOL_COUNT` before dereferencing.
        assert_eq!(unsafe { read_pool(&good as *const PoolHeader as usize, POOL_COUNT) }, None);
    }

    #[test]
    fn prologue_and_build_hash_mismatches_fail_closed_without_patching() {
        let spec = test_spec();
        let page = populated_test_page(&spec);
        let original = page.slice().to_vec();

        // Matching page passes verification.
        // SAFETY: `page` is a committed 4096-byte executable test buffer.
        assert!(unsafe { verify_sites(&spec, page.ptr as usize, page.len) }.is_ok());

        // Off mode returns Ok(false) and never touches bytes.
        // SAFETY: test page.
        assert_eq!(
            unsafe { install_with_spec(Mode::Off, "wrong-hash", Some(spec), page.ptr as usize, page.len) },
            Ok(false)
        );
        assert_eq!(page.slice(), original.as_slice());

        // Wrong build hash fails closed without patching.
        // SAFETY: test page.
        assert!(
            unsafe { install_with_spec(Mode::Queued, "0000", Some(spec), page.ptr as usize, page.len) }
                .is_err()
        );
        assert_eq!(page.slice(), original.as_slice());

        // Truncated image size fails closed without patching.
        // SAFETY: test page.
        assert!(
            unsafe { install_with_spec(Mode::Queued, RETAIL_BLAKE3, Some(spec), page.ptr as usize, 0x0450) }
                .is_err()
        );
        assert_eq!(page.slice(), original.as_slice());

        // Any single-byte mismatch in any of the four prologues fails closed without patching.
        for bad_rva in [
            spec.wait_reset.rva,
            spec.wake_workers.rva,
            spec.create_pool.rva,
            spec.queue_empty.rva,
        ] {
            let mut bad_page = populated_test_page(&spec);
            let flipped = bad_page.slice()[bad_rva] ^ 0xFF;
            bad_page.write_at(bad_rva, &[flipped]);
            let snapshot = bad_page.slice().to_vec();
            // SAFETY: test page.
            assert!(
                unsafe {
                    install_with_spec(
                        Mode::Queued,
                        RETAIL_BLAKE3,
                        Some(spec),
                        bad_page.ptr as usize,
                        bad_page.len,
                    )
                }
                .is_err(),
                "mismatch at {bad_rva:#x} must fail closed"
            );
            assert_eq!(
                bad_page.slice(),
                snapshot.as_slice(),
                "mismatch at {bad_rva:#x} must not modify any bytes"
            );
        }
    }
}
