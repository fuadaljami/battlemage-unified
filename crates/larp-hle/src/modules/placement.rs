//! Which of the host's processors the title runs on.
//!
//! The console is uniform: eight cores of one kind with two hardware
//! threads each, seven of them the title's, which are the fourteen
//! processors its masks count. The title places its threads by those
//! numbers with `SetThreadGroupAffinity`, its only placement call (the five
//! recording threads share 8 to 12). On the console that only keeps groups
//! of threads apart; it says nothing about which of a host's cores are the
//! better ones, and a host has kinds: cores with a larger shared cache, or
//! cores of a faster class.
//!
//! `LARP_CORES` says what is done:
//! - `fast`, the default: the threads that run the title are bound to the
//!   host's better cores ([`better`]), with the layer's threads that do a
//!   frame's work beside them, and the title's masks are not passed on: the
//!   host's scheduler spreads those threads over those cores. Every other
//!   thread runs on all the processors the process was started with, so
//!   that compiles and writes do not take processors from the title's
//!   threads while the others idle: the layer's pipeline workers, its
//!   writers and watchers, the emulated console units (storage, XMA), and
//!   the host libraries' threads (the host D3D12's, the card driver's, the
//!   host's thread pool). The process itself is not bound: a thread's mask
//!   must lie inside its process's. A new thread starts with its process's
//!   mask, not its creator's (on Windows; Wine's server does the same), so
//!   each thread is bound by itself, before it runs anything of its own:
//!   - the title's main thread first thing (`spawn_main`'s start, [`title_thread`]);
//!   - every thread a title image creates: the title's `CreateThread` is
//!     this module's, which creates it suspended and binds it ([`CreateThread`]);
//!   - the layer's threads that run title code (the task queues' workers,
//!     delayed deliveries and completions, input callbacks, suspend
//!     routines) as each starts ([`title_thread`]);
//!   - the layer's frame threads as each starts (`larp_gpu::on_frame_thread`).
//!
//!   A mask a title image gives a thread with `SetThreadAffinityMask` (the
//!   video library's, for its own threads: one console processor) is not
//!   passed on either ([`SetThreadAffinityMask`]): it would take the thread
//!   off those cores, or put it on one processor of them.
//!
//!   A thread the card driver starts from the host's own side under Proton
//!   is not a Windows thread: it takes its creator's mask (Linux), which is
//!   all of the process's processors unless a bound thread created it. A host
//!   whose cores are all alike to the process binds nothing. A CPU whose
//!   fastest cores sit under several third-level caches of one size (a
//!   symmetric multi-CCD part) counts as all alike: binding the title to one
//!   CCD gave more long frames while streaming (#1802).
//! - `ccd`: as `fast`, but on such a CPU the title's threads are bound to the
//!   first CCD that holds all of the console's processors (the placement of
//!   #1223, for CPU-bound runs that gain from one shared cache).
//! - `title`: the process is not bound, and a mask of console processors is
//!   translated: each console processor is one host core, taken in the
//!   host's order, and the thread may run on every hardware thread of the
//!   cores its mask names. (The call as it was put the five recording
//!   threads on two cores and a half on Windows, which numbers a core's two
//!   hardware threads next to each other: the other hardware thread of a
//!   recording thread's core busy for 76 to 84% of its running time, kernel
//!   traces.) A host that cannot give each console processor
//!   a core of its own gets no placement.
//! - `free`: nothing is bound and no mask is passed on.
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

use crate::modules::files::host;
use crate::{HleModule, hle_export};

/// `GROUP_AFFINITY`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// Why the host has no core for each console processor.
#[derive(Clone, Copy)]
enum NoCores {
    /// The host would not describe its cores.
    NotTold,
    /// Its processors are in more than one group: a thread's mask names
    /// processors of one group only.
    Groups,
    /// It has this many cores of its fastest kind, fewer than the console
    /// has processors.
    Few(usize),
}

/// The host's cores of its fastest kind in the host's order, as the mask of
/// each core's processors: the first [`CONSOLE_PROCESSORS`] of them, one
/// for each console processor.
fn cores() -> &'static Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    static CORES: OnceLock<Result<[u64; CONSOLE_PROCESSORS], NoCores>> = OnceLock::new();
    CORES.get_or_init(|| {
        let cores = host_cores();
        match &cores {
            Ok(cores) => tracing::info!(
                "thread placement: a console processor is a host core; console processors 0 to {} are the host's \
                 processors {}",
                CONSOLE_PROCESSORS - 1,
                cores.iter().map(|&core| listed(core)).collect::<Vec<_>>().join(", ")
            ),
            Err(why) => tracing::info!(
                "thread placement: the host has no core for each of the console's {CONSOLE_PROCESSORS} processors \
                 ({}); the title's placement of its threads is not passed on",
                match why {
                    NoCores::NotTold => "it would not describe its cores".to_owned(),
                    NoCores::Groups => "its processors are in more than one group".to_owned(),
                    NoCores::Few(cores) => format!("it has {cores} cores of its fastest kind"),
                }
            ),
        }
        cores
    })
}

/// `RelationProcessorCore`.
const CORE: u32 = 0;
/// `RelationCache`.
const CACHE: u32 = 2;

/// The host's description of itself by `relation`
/// (`GetLogicalProcessorInformationEx`): of each entry, its bytes.
fn described(relation: u32) -> Option<Vec<Vec<u8>>> {
    let describe = host!("kernel32.dll", "GetLogicalProcessorInformationEx": extern "system" fn(u32, *mut u8, *mut u32) -> i32);
    let mut len = 0u32;
    describe(relation, std::ptr::null_mut(), &mut len);
    // (In 8-byte words: the entries hold 8-byte masks.)
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    if len == 0 || describe(relation, words.as_mut_ptr().cast(), &mut len) == 0 {
        return None;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = word(&bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            return None;
        }
        if word(&bytes, at, 4) as u32 == relation {
            entries.push(bytes[at..at + size].to_vec());
        }
        at += size;
    }
    Some(entries)
}

/// The `n` bytes of `bytes` at `at` as a number.
fn word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b))
}

/// The host's cores: of each, its efficiency class and its processors.
fn classed_cores() -> Result<Vec<(u8, u64)>, NoCores> {
    /// A `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` of a core with one group:
    /// relationship and size, flags, efficiency class, 20 reserved bytes,
    /// the group count at 30, the group's mask at 32 and its number at 40.
    const ENTRY: usize = 48;
    let mut found = Vec::new();
    for entry in described(CORE).ok_or(NoCores::NotTold)? {
        if entry.len() < ENTRY {
            return Err(NoCores::NotTold);
        }
        if word(&entry, 30, 2) != 1 || word(&entry, 40, 2) != 0 {
            return Err(NoCores::Groups);
        }
        found.push((entry[9], word(&entry, 32, 8)));
    }
    Ok(found)
}

/// The processors under the largest L3 cache(s), restricted to the fastest core class.
///
/// On symmetric multi-CCD CPUs the equally sized L3 domains are unioned (the
/// cores are all alike), unless `one_domain` (`LARP_CORES=ccd`): then the
/// lowest-numbered domain is picked when it can provide all console
/// processors; otherwise the union is kept.
fn largest_cache_mask(caches: &[(u64, u64)], fast: u64, one_domain: bool) -> u64 {
    let largest = caches
        .iter()
        .filter(|(_, mask)| *mask & fast != 0)
        .map(|(size, _)| *size)
        .max();
    let Some(largest) = largest else {
        return 0;
    };
    let mut masks: Vec<u64> = caches
        .iter()
        .filter(|(size, mask)| *size == largest && *mask & fast != 0)
        .map(|(_, mask)| *mask & fast)
        .collect();
    masks.sort_unstable();
    masks.dedup();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if one_domain
        && masks.len() > 1
        && let Some(mask) = masks
            .iter()
            .copied()
            .find(|mask| mask.count_ones() >= CONSOLE_PROCESSORS as u32)
    {
        return mask;
    }
    masks.into_iter().fold(0, |all, mask| all | mask)
}

/// The processors of the fastest class, and of the next ones while that is
/// fewer than [`FEWEST_CORES`] cores (e.g. Arc B390 / handhelds with only 2
/// fast cores cannot hold the title). Leaves 8C/16T, 6P+4E, and multi-CCD
/// desktops unchanged.
fn fastest_mask(cores: &[(u8, u64)]) -> Option<u64> {
    const FEWEST_CORES: usize = 4;
    let mut classes: Vec<u8> = cores.iter().map(|core| core.0).collect();
    classes.sort_unstable_by(|a, b| b.cmp(a));
    let least = *classes.get(FEWEST_CORES - 1).or(classes.last())?;
    Some(cores.iter().filter(|core| core.0 >= least).fold(0, |all, core| all | core.1))
}

/// The host's better cores, as a mask of their processors: of its cores of
/// the fastest class (widened via [`fastest_mask`] when fewer than 4 fast
/// cores exist), those under the largest third-level cache where cache
/// sizes differ (or, with `LARP_CORES=ccd`, one sufficiently large domain
/// when equal-sized L3 caches span multiple CCDs); otherwise all of that class. `None` where the host
/// does not describe its cores or has several processor groups.
fn better() -> Option<u64> {
    /// A cache's entry: its level at 8, its size at 12, its processors'
    /// mask at 40 and their group at 48.
    const ENTRY: usize = 56;
    let cores = classed_cores().ok()?;
    let fast = fastest_mask(&cores)?;
    // (size, the processors under it) of each third-level cache over them.
    let caches: Vec<(u64, u64)> = described(CACHE)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
        .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
        .filter(|cache| cache.1 & fast != 0)
        .collect();
    let under = largest_cache_mask(&caches, fast, mode() == Mode::Ccd);
    Some(if under & fast != 0 { under & fast } else { fast })
}

/// What `LARP_CORES` asks for (the module's text).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Fast,
    /// `fast`, with one CCD picked on a symmetric multi-CCD CPU.
    Ccd,
    Title,
    Free,
}

/// The mode, read when first asked ([`start`]).
fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = parse_mode(std::env::var_os("LARP_CORES").as_deref());
        if mode == Mode::Free {
            tracing::info!("thread placement: LARP_CORES=free; nothing is bound");
        }
        mode
    })
}

/// `LARP_CORES` (`fast`, `title` or `free`), as [`larp_core::switch::word`]
/// reads it: anything else is [`Mode::Fast`].
fn parse_mode(value: Option<&std::ffi::OsStr>) -> Mode {
    match larp_core::switch::word_in("LARP_CORES", value, &["fast", "ccd", "title", "free"]) {
        Some("ccd") => Mode::Ccd,
        Some("title") => Mode::Title,
        Some("free") => Mode::Free,
        _ => Mode::Fast,
    }
}

/// Reads the mode and, in [`Mode::Fast`], which processors threads are
/// bound to, and has the layer's frame threads bound as they start. Called
/// once, before any title code runs.
pub fn start() {
    if bound_to().is_some() {
        larp_gpu::on_frame_thread(frame_thread);
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(report);
    }
}

/// The processors the title's threads and the layer's frame threads are
/// bound to (the module's text): in [`Mode::Fast`] the host's better cores
/// within the process's processors, where they are fewer than those;
/// otherwise none, and nothing is bound.
fn bound_to() -> Option<usize> {
    static BOUND: OnceLock<Option<usize>> = OnceLock::new();
    *BOUND.get_or_init(|| if matches!(mode(), Mode::Fast | Mode::Ccd) { chosen() } else { None })
}

fn chosen() -> Option<usize> {
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
    let (mut allowed, mut system) = (0usize, 0usize);
    if get(process, &mut allowed, &mut system) == 0 {
        tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
        return None;
    }
    let Some(better) = better() else {
        tracing::info!("thread placement: the host does not describe its cores in one group; nothing is bound");
        return None;
    };
    // (Inside what the process was started with.)
    let wanted = better & allowed as u64;
    if wanted == 0 || wanted == allowed as u64 {
        tracing::info!(
            processors = listed(allowed as u64),
            "thread placement: the host's cores are all alike to the process; nothing is bound"
        );
        return None;
    }
    tracing::info!(
        bound = listed(wanted),
        free = listed(allowed as u64),
        "thread placement: the title's threads and the layer's frame threads are bound to the host's better cores \
         as each starts; every other thread (pipeline compiles, the layer's writers, storage and XMA, the host \
         libraries' threads) runs on all of the process's processors"
    );
    Some(wanted as usize)
}

/// Whose a bound thread is.
#[derive(Clone, Copy)]
enum Side {
    Title,
    Layer,
}

/// Threads bound so far: the title's, the layer's frame threads; and binds
/// the host refused.
static BOUND_THREADS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Binds `thread` to [`bound_to`]'s processors, if any.
fn bind(thread: *mut c_void, side: Side) {
    let Some(mask) = bound_to() else { return };
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    if set(thread, mask) == 0 {
        if BOUND_THREADS[2].fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "thread placement: the host refused to bind a thread; it runs on all of the process's processors"
            );
        }
        return;
    }
    BOUND_THREADS[side as usize].fetch_add(1, Relaxed);
}

fn current_thread() -> *mut c_void {
    host!("kernel32.dll", "GetCurrentThread": extern "system" fn() -> *mut c_void)()
}

/// MXCSR flush-to-zero (results) and denormals-are-zero (inputs) bits.
const FTZ_DAZ: u32 = 0x8000 | 0x0040;

/// `LARP_DENORMALS` (`keep` or `flush`), as [`larp_core::switch::word`] reads
/// it: defaults to `keep` (`false`); only `"flush"` opts into MXCSR
/// `FTZ | DAZ`. Unknown non-empty values warn and keep the default.
fn parse_denormals(value: Option<&std::ffi::OsStr>) -> bool {
    matches!(
        larp_core::switch::word_in("LARP_DENORMALS", value, &["flush", "keep"]),
        Some("flush")
    )
}

/// Whether LARP-owned title and XMA decoder threads opt into FTZ_DAZ: off (keep) by default;
/// `LARP_DENORMALS=flush` enables it.
fn flush_denormals() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let flush = parse_denormals(std::env::var_os("LARP_DENORMALS").as_deref());
        if flush {
            tracing::info!(
                flush,
                "LARP title/audio threads: flushing x86_64 denormal floats to zero (MXCSR FTZ|DAZ; LARP_DENORMALS=flush)"
            );
        } else {
            tracing::info!(
                flush,
                "LARP title/audio threads: keeping default IEEE denormal float mode (LARP_DENORMALS=flush opts in)"
            );
        }
        flush
    })
}

/// Sets `x86_64` `MXCSR` flush-to-zero and denormals-are-zero (`FTZ | DAZ`) on
/// the calling thread when opted in via `LARP_DENORMALS=flush`; a no-op under
/// the default `keep` mode.
pub(crate) fn apply_thread_denormal_mode() {
    if !flush_denormals() {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        let mut csr = 0u32;
        // SAFETY: reads and updates this thread's SSE control word; only FTZ/DAZ bits are set.
        unsafe {
            std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack));
            csr |= FTZ_DAZ;
            std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const csr, options(nostack));
        }
    }
}

/// Sets flush-to-zero and denormals-are-zero on a suspended thread's
/// floating-point context (`SetThreadContext`) before resuming, preserving the
/// caller's Win32 start routine.
#[cfg(target_arch = "x86_64")]
fn set_thread_float_mode(thread: *mut c_void) {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        CONTEXT, CONTEXT_FLOATING_POINT_AMD64, GetThreadContext, SetThreadContext,
    };

    #[repr(C, align(16))]
    struct AlignedContext(CONTEXT);

    // SAFETY: `CONTEXT` is plain data; 16-byte alignment is required by `GetThreadContext`.
    let mut ctx = AlignedContext(unsafe { std::mem::zeroed() });
    ctx.0.ContextFlags = CONTEXT_FLOATING_POINT_AMD64;
    // SAFETY: `thread` is a live suspended thread handle and `ctx` is 16-byte aligned.
    if unsafe { GetThreadContext(thread, &raw mut ctx.0) } == 0 {
        tracing::debug!(
            error = %std::io::Error::last_os_error(),
            "thread float mode: GetThreadContext failed"
        );
        return;
    }
    ctx.0.MxCsr |= FTZ_DAZ;
    // SAFETY: `FltSave` is the active union member when `CONTEXT_FLOATING_POINT_AMD64` is set.
    unsafe { ctx.0.Anonymous.FltSave.MxCsr |= FTZ_DAZ };
    // SAFETY: `ctx` was initialized by `GetThreadContext` and remains 16-byte aligned.
    if unsafe { SetThreadContext(thread, &raw const ctx.0) } == 0 {
        tracing::debug!(
            error = %std::io::Error::last_os_error(),
            "thread float mode: SetThreadContext failed"
        );
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn set_thread_float_mode(_thread: *mut c_void) {}

/// Binds the calling thread, one that runs title code, where the title's
/// threads run (the module's text), and applies opt-in `LARP_DENORMALS=flush`
/// MXCSR bits when enabled ([`apply_thread_denormal_mode`]). Called first by
/// such a thread.
pub fn title_thread() {
    apply_thread_denormal_mode();
    bind(current_thread(), Side::Title);
}

/// [`title_thread`] for a thread of the layer's that does a frame's work
/// (`larp_gpu::on_frame_thread`).
fn frame_thread() {
    bind(current_thread(), Side::Layer);
}

/// A thread of the layer's that computes for the title's mixer
/// (`super::audiowork`): the configured floating-point denormal mode,
/// the host's better cores (`Side::Layer` spans all better cores, never
/// pinning all helpers onto a single render core), and `THREAD_PRIORITY_HIGHEST`.
pub(crate) fn audio_helper() {
    /// `THREAD_PRIORITY_HIGHEST`.
    const HIGHEST: i32 = 2;
    apply_thread_denormal_mode();
    bind(current_thread(), Side::Layer);
    host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32)(
        current_thread(),
        HIGHEST,
    );
}

/// Opts the process out of Windows 11 EcoQoS / Efficiency Mode power
/// throttling (`ProcessPowerThrottling`) so background scheduling heuristics
/// do not park title or streaming threads onto low-power states.
pub fn opt_out_ecoqos() -> bool {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: standard Win32 `SetProcessInformation(ProcessPowerThrottling)`
    // call with the current process pseudo-handle; `state` outlives the call.
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        ) != 0
    };
    if ok {
        tracing::info!("power throttling: EcoQoS disabled for process");
    }
    ok
}

/// The report's line, when threads were bound since the last one.
#[cfg(feature = "diagnostics")]
fn report() {
    static SAID: Mutex<[u64; 3]> = Mutex::new([0; 3]);
    let now: [u64; 3] = std::array::from_fn(|i| BOUND_THREADS[i].load(Relaxed));
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if *said == now {
        return;
    }
    *said = now;
    tracing::debug!(
        "thread placement: bound to the better cores so far: {} title threads, {} of the layer's frame threads; \
         {} binds refused",
        now[0],
        now[1],
        now[2]
    );
}

/// `CREATE_SUSPENDED`.
const CREATE_SUSPENDED: u32 = 4;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_OUTOFMEMORY: u32 = 14;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_OPERATION_ABORTED: u32 = 995;
const ERROR_NO_SYSTEM_RESOURCES: u32 = 1450;
const ERROR_COMMITMENT_LIMIT: u32 = 1455;
const CREATE_THREAD_MAX_ATTEMPTS: u32 = 4;
const CREATE_THREAD_BACKOFF_MS: [u64; 3] = [1, 2, 4];

fn is_transient_create_thread_error(error: u32) -> bool {
    matches!(
        error,
        ERROR_NOT_ENOUGH_MEMORY
            | ERROR_OUTOFMEMORY
            | ERROR_NO_SYSTEM_RESOURCES
            | ERROR_COMMITMENT_LIMIT
    )
}

fn create_thread_with_retry(
    mut create: impl FnMut() -> *mut c_void,
    mut get_last_error: impl FnMut() -> u32,
    mut set_last_error: impl FnMut(u32),
    mut sleep: impl FnMut(std::time::Duration),
) -> *mut c_void {
    let mut last_error = 0;
    for attempt in 0..CREATE_THREAD_MAX_ATTEMPTS {
        let handle = create();
        if !handle.is_null() {
            // Never retry on a non-null handle (zero duplicate thread start).
            return handle;
        }
        // Capture immediately so logging/sleep cannot clobber TLS LastError.
        last_error = get_last_error();
        if !is_transient_create_thread_error(last_error) {
            set_last_error(last_error);
            return std::ptr::null_mut();
        }
        if let Some(&backoff_ms) = CREATE_THREAD_BACKOFF_MS.get(attempt as usize) {
            tracing::warn!(
                attempt = attempt + 1,
                max_attempts = CREATE_THREAD_MAX_ATTEMPTS,
                error = last_error,
                backoff_ms,
                "thread placement: transient CreateThread failure; retrying"
            );
            sleep(std::time::Duration::from_millis(backoff_ms));
        }
    }
    tracing::warn!(
        attempts = CREATE_THREAD_MAX_ATTEMPTS,
        error = last_error,
        "thread placement: CreateThread failed after bounded transient retries"
    );
    set_last_error(last_error);
    std::ptr::null_mut()
}

fn create_thread_flags(flags: u32, need_bind: bool, need_float: bool) -> u32 {
    if !need_bind && !need_float {
        flags
    } else {
        flags | CREATE_SUSPENDED
    }
}

fn resume_created_thread(
    thread: *mut c_void,
    flags: u32,
    resume: impl FnOnce(*mut c_void) -> u32,
    terminate: impl FnOnce(*mut c_void),
    close: impl FnOnce(*mut c_void),
) -> bool {
    if flags & CREATE_SUSPENDED != 0 {
        return true;
    }
    if resume(thread) == u32::MAX {
        terminate(thread);
        close(thread);
        false
    } else {
        true
    }
}

/// A title image's new thread, bound where the title's threads run (the
/// module's text) before it runs: created suspended, bound, then let go
/// unless the title asked for it suspended.
pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: *const c_void,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    let create = host!("kernel32.dll", "CreateThread": extern "system" fn(*const c_void, usize, *const c_void, *mut c_void, u32, *mut u32) -> *mut c_void);
    let get_last_error = host!("kernel32.dll", "GetLastError": extern "system" fn() -> u32);
    let set_last_error = host!("kernel32.dll", "SetLastError": extern "system" fn(u32));
    let need_bind = bound_to().is_some();
    let need_float = !start.is_null() && flush_denormals();
    let create_flags = create_thread_flags(flags, need_bind, need_float);
    let thread = create_thread_with_retry(
        || create(attributes, stack, start, parameter, create_flags, id),
        || get_last_error(),
        |error| set_last_error(error),
        std::thread::sleep,
    );
    if thread.is_null() || (!need_bind && !need_float) {
        return thread;
    }
    if need_bind {
        bind(thread, Side::Title);
    }
    if need_float {
        set_thread_float_mode(thread);
    }
    let mut resume_error = 0;
    if !resume_created_thread(
        thread,
        flags,
        |thread| {
            let resumed = host!("kernel32.dll", "ResumeThread": extern "system" fn(*mut c_void) -> u32)(thread);
            if resumed == u32::MAX {
                resume_error = host!("kernel32.dll", "GetLastError": extern "system" fn() -> u32)();
            }
            resumed
        },
        |thread| {
            let terminate = host!("kernel32.dll", "TerminateThread": extern "system" fn(*mut c_void, u32) -> i32);
            if terminate(thread, ERROR_OPERATION_ABORTED) == 0 {
                let error = host!("kernel32.dll", "GetLastError": extern "system" fn() -> u32)();
                tracing::warn!(error, "thread placement: TerminateThread failed after ResumeThread failure");
            }
        },
        |thread| {
            host!("kernel32.dll", "CloseHandle": extern "system" fn(*mut c_void) -> i32)(thread);
        },
    ) {
        tracing::warn!(error = resume_error, "thread placement: ResumeThread failed; aborting title thread creation");
        host!("kernel32.dll", "SetLastError": extern "system" fn(u32))(resume_error);
        return std::ptr::null_mut();
    }
    thread
}

/// A title image's mask for a thread: in [`Mode::Fast`] not passed on (the
/// module's text; the answer is the mask the thread is taken to have, the
/// better cores); in the other modes the host's call as it is.
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    static SAID: std::sync::Once = std::sync::Once::new();
    match bound_to() {
        Some(bound) => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: a title image places a thread with SetThreadAffinityMask; not passed on"
                )
            });
            bound
        }
        None => host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize)(thread, mask),
    }
}

fn host_cores() -> Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    // (efficiency class, the core's processors)
    let found = classed_cores()?;
    // On a host with two kinds of core, the faster kind (the higher class).
    let fastest = found.iter().map(|core| core.0).max().ok_or(NoCores::NotTold)?;
    let mut masks: Vec<u64> = found.iter().filter(|core| core.0 == fastest && core.1 != 0).map(|core| core.1).collect();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() < CONSOLE_PROCESSORS {
        return Err(NoCores::Few(masks.len()));
    }
    Ok(std::array::from_fn(|k| masks[k]))
}

/// The processors of `mask` as text: "8-12", "0-7, 13".
fn listed(mask: u64) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < 64 {
        if mask >> n & 1 == 0 {
            n += 1;
            continue;
        }
        let first = n;
        while n < 64 && mask >> n & 1 == 1 {
            n += 1;
        }
        out.push(if n - 1 == first { format!("{first}") } else { format!("{first}-{}", n - 1) });
    }
    out.join(", ")
}

/// What the layer does with a mask the title places a thread with, in
/// [`Mode::Title`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placed {
    /// A mask of console processors: these host processors.
    Host(u64),
    /// A mask of console processors on a host with no core for each: the
    /// thread is not placed.
    Dropped,
    /// Not console processors (no processor, or one past the console's:
    /// the title's mask of "all", which it makes from the host's own
    /// count): to the host as it is.
    AsItIs,
}

fn placed(mask: u64) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match cores() {
        Ok(cores) => Placed::Host(
            (0..CONSOLE_PROCESSORS).filter(|k| mask >> k & 1 == 1).fold(0, |host, k| host | cores[k]),
        ),
        Err(_) => Placed::Dropped,
    }
}

#[inline]
fn place_group_affinity_mask(
    mode: Mode,
    group: u16,
    mask: u64,
    active_groups: u16,
) -> Option<Placed> {
    if mask == 0 {
        return Some(Placed::AsItIs);
    }
    if group >= active_groups || (mode == Mode::Title && group != 0) {
        return None;
    }
    Some(match mode {
        Mode::Title => placed(mask),
        Mode::Fast | Mode::Ccd | Mode::Free => Placed::Dropped,
    })
}

#[inline]
fn host_group_affinity(mask: u64) -> GroupAffinity {
    GroupAffinity {
        mask: mask as usize,
        group: 0,
        reserved: [0; 3],
    }
}

/// Says each mask of console processors the title places threads with once,
/// with what became of it.
fn said(mask: u64, host: Option<u64>, done: bool) {
    static SAID: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&mask) {
        return;
    }
    said.push(mask);
    match host {
        Some(host) => tracing::debug!(
            console = listed(mask),
            host = listed(host),
            accepted = done,
            "thread placement: the title places a thread on console processors; it runs on the host's"
        ),
        None => tracing::debug!(console = listed(mask), "thread placement: the title places a thread on console processors; not passed on"),
    }
}

/// The title's placement of a thread: not passed on, or translated from the
/// console's processors to the host's, by the mode (the module's text).
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const GroupAffinity,
    previous: *mut GroupAffinity,
) -> i32 {
    let set = host!("kernel32.dll", "SetThreadGroupAffinity": extern "system" fn(*mut c_void, *const GroupAffinity, *mut GroupAffinity) -> i32);
    if affinity.is_null() {
        return set(thread, affinity, previous);
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    let mode = mode();
    // Validate nonzero host groups before suppressing the call; group 0 always
    // exists, and the title mode supports only that group.
    let active_groups = if asked.mask == 0 || asked.group == 0 || mode == Mode::Title {
        1
    } else {
        host!("kernel32.dll", "GetActiveProcessorGroupCount": extern "system" fn() -> u16)()
    };
    let Some(placed) =
        place_group_affinity_mask(mode, asked.group, asked.mask as u64, active_groups)
    else {
        host!("kernel32.dll", "SetLastError": extern "system" fn(u32))(ERROR_INVALID_PARAMETER);
        return 0;
    };
    match placed {
        Placed::AsItIs => set(thread, affinity, previous),
        Placed::Host(mask) => {
            // Host topology discovery currently supports only processor group 0.
            let host = host_group_affinity(mask);
            let done = set(thread, &host, previous);
            said(asked.mask as u64, Some(mask), done != 0);
            done
        }
        Placed::Dropped => {
            // Validate the thread handle even when the caller does not request
            // the previous affinity.
            let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
            let mut current = std::mem::MaybeUninit::<GroupAffinity>::uninit();
            let out = if previous.is_null() {
                current.as_mut_ptr()
            } else {
                previous
            };
            let ok = get(thread, out);
            said(asked.mask as u64, None, ok != 0);
            if previous.is_null() && ok != 0 {
                1
            } else {
                ok
            }
        }
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![hle_export!(SetThreadGroupAffinity), hle_export!(SetThreadAffinityMask), hle_export!(CreateThread)],
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CONSOLE_PROCESSORS, CREATE_SUSPENDED, Mode, Placed, host_group_affinity,
        largest_cache_mask, parse_mode, place_group_affinity_mask, resume_created_thread,
    };
    use std::ffi::{OsStr, c_void};

    #[test]
    fn cores_mode_reads_each_word_whatever_its_case() {
        let mode = |v: &str| parse_mode(Some(OsStr::new(v)));
        assert_eq!(parse_mode(None), Mode::Fast, "unset");
        assert_eq!(mode("fast"), Mode::Fast);
        assert_eq!(mode("title"), Mode::Title);
        assert_eq!(mode("free"), Mode::Free);
        assert_eq!(mode("FREE"), Mode::Free);
        assert_eq!(mode(" Title\r"), Mode::Title);
    }

    #[test]
    fn cores_mode_reads_empty_and_other_values_as_fast() {
        let mode = |v: &str| parse_mode(Some(OsStr::new(v)));
        for value in ["", " ", "fre", "freely", "1"] {
            assert_eq!(mode(value), Mode::Fast, "{value:?}");
        }
    }

    /// A 5950X / 7950X / 9950X: two CCDs of 8 cores (16 processors) under
    /// two 32 MiB caches.
    const FIRST: u64 = 0xffff;
    const SECOND: u64 = 0xffff_0000;

    #[test]
    fn symmetric_l3_domains_are_all_alike_by_default() {
        // #1802: binding the title to one CCD gave more long frames.
        assert_eq!(
            largest_cache_mask(&[(32, SECOND), (32, FIRST)], FIRST | SECOND, false),
            FIRST | SECOND
        );
    }

    #[test]
    fn symmetric_l3_domains_choose_one_console_sized_domain_with_ccd() {
        assert_eq!(
            largest_cache_mask(&[(32, SECOND), (32, FIRST)], FIRST | SECOND, true),
            FIRST
        );
    }

    #[test]
    fn symmetric_l3_domains_smaller_than_console_keep_the_union() {
        let first = 0x0fff;
        let second = 0x0fff_0000;
        for one_domain in [false, true] {
            assert_eq!(
                largest_cache_mask(&[(32, first), (32, second)], first | second, one_domain),
                first | second
            );
        }
    }

    #[test]
    fn symmetric_l3_tie_uses_the_exact_console_processor_threshold() {
        let fourteen = (1u64 << CONSOLE_PROCESSORS) - 1;
        let second_fourteen = fourteen << 16;
        assert_eq!(
            largest_cache_mask(&[(32, second_fourteen), (32, fourteen)], fourteen | second_fourteen, true),
            fourteen
        );

        let thirteen = (1u64 << (CONSOLE_PROCESSORS - 1)) - 1;
        let second_thirteen = thirteen << 16;
        assert_eq!(
            largest_cache_mask(&[(32, second_thirteen), (32, thirteen)], thirteen | second_thirteen, true),
            thirteen | second_thirteen
        );
    }

    #[test]
    fn unequal_l3_sizes_keep_the_largest_domain() {
        // An X3D part: the stacked-cache CCD, in either mode.
        for one_domain in [false, true] {
            assert_eq!(
                largest_cache_mask(&[(32, FIRST), (96, SECOND)], FIRST | SECOND, one_domain),
                SECOND
            );
        }
    }

    #[test]
    fn a_single_largest_l3_domain_keeps_existing_selection() {
        let larger_cache = 0x0fff;
        let smaller_cache = 0xffff_0000;
        for one_domain in [false, true] {
            assert_eq!(
                largest_cache_mask(&[(96, larger_cache), (32, smaller_cache)], larger_cache | smaller_cache, one_domain),
                larger_cache
            );
        }
    }

    #[test]
    fn selected_l3_mask_is_limited_to_the_fastest_class() {
        let first = 0xffff;
        let fastest = 0x00ff;
        assert_eq!(largest_cache_mask(&[(96, first)], fastest, false), fastest);
    }

    #[test]
    fn no_l3_cache_data_returns_an_empty_mask() {
        assert_eq!(largest_cache_mask(&[], u64::MAX, false), 0);
    }

    #[test]
    fn too_few_fast_cores_take_the_next_class_under_their_cache() {
        // 8C/16T desktop (e.g. Ryzen 7 5700X): all cores equal class.
        let desktop_8c: Vec<_> = (0..8).map(|i| (0u8, 0b11u64 << (i * 2))).collect();
        assert_eq!(super::fastest_mask(&desktop_8c), Some(0xffff));

        // 6P+4E desktop (e.g. i5-12600KF / 13400): 6 P-cores >= 4, E-cores excluded.
        let desktop_6p4e: Vec<_> = (0..6)
            .map(|i| (1u8, 0b11u64 << (i * 2)))
            .chain((0..4).map(|i| (0u8, 1u64 << (12 + i))))
            .collect();
        assert_eq!(super::fastest_mask(&desktop_6p4e), Some(0x0fff));

        // 2P+8E+4LPE (Arc B390 / Core Ultra handheld): 2 fast cores < 4, widens to next class
        // (P+E = 10 cores, excluding LPE class 0), then L3 mask intersects cleanly.
        let b390: Vec<_> = (0..2)
            .map(|i| (2u8, 1u64 << i))
            .chain((2..10).map(|i| (1u8, 1u64 << i)))
            .chain((10..14).map(|i| (0u8, 1u64 << i)))
            .collect();
        let fast_b390 = super::fastest_mask(&b390).unwrap();
        assert_eq!(fast_b390, 0x03ff);
        assert_eq!(largest_cache_mask(&[(12 << 20, 0x03ff)], fast_b390, false), 0x03ff);

        // 2+4 handheld (e.g. Z1): 2 fast cores < 4, widens to all 6 cores.
        let z1: Vec<_> = (0..6).map(|i| (u8::from(i < 2), 0b11u64 << (i * 2))).collect();
        assert_eq!(super::fastest_mask(&z1), Some(0x0fff));

        assert_eq!(super::fastest_mask(&[]), None);
    }

    #[test]
    fn opt_out_ecoqos_runs_without_panicking() {
        // Succeeds on Windows 11 / recent Windows 10 and cleanly returns false
        // if unsupported; must never panic.
        let _ = super::opt_out_ecoqos();
    }

    #[test]
    fn failed_resume_terminates_and_closes_the_new_thread() {
        let thread = std::ptr::NonNull::<c_void>::dangling().as_ptr();
        let events = std::cell::RefCell::new(Vec::new());
        assert!(!resume_created_thread(
            thread,
            0,
            |_| u32::MAX,
            |handle| {
                assert_eq!(handle, thread);
                events.borrow_mut().push("terminate");
            },
            |handle| {
                assert_eq!(handle, thread);
                events.borrow_mut().push("close");
            },
        ));
        assert_eq!(*events.borrow(), ["terminate", "close"]);
    }

    #[test]
    fn caller_suspended_threads_are_not_resumed_terminated_or_closed() {
        let thread = std::ptr::NonNull::<c_void>::dangling().as_ptr();
        assert!(resume_created_thread(
            thread,
            CREATE_SUSPENDED,
            |_| panic!("a caller-suspended thread must stay suspended"),
            |_| panic!("a caller-suspended thread must not be terminated"),
            |_| panic!("a caller-suspended thread must stay open"),
        ));
    }

    #[test]
    fn create_thread_retry_exhaustion_restores_final_last_error() {
        use std::cell::Cell;
        use super::{
            CREATE_THREAD_BACKOFF_MS, CREATE_THREAD_MAX_ATTEMPTS, ERROR_COMMITMENT_LIMIT,
            ERROR_NOT_ENOUGH_MEMORY, ERROR_NO_SYSTEM_RESOURCES, ERROR_OUTOFMEMORY,
            create_thread_with_retry,
        };

        for err_code in [
            ERROR_NOT_ENOUGH_MEMORY,
            ERROR_OUTOFMEMORY,
            ERROR_NO_SYSTEM_RESOURCES,
            ERROR_COMMITMENT_LIMIT,
        ] {
            let tls_last_error = Cell::new(0u32);
            let mut attempts = 0u32;
            let mut sleeps = Vec::new();
            let handle = create_thread_with_retry(
                || {
                    attempts += 1;
                    tls_last_error.set(err_code);
                    std::ptr::null_mut()
                },
                || tls_last_error.get(),
                |e| tls_last_error.set(e),
                |d| {
                    // Simulate sleep/logging clobbering TLS LastError.
                    tls_last_error.set(0);
                    sleeps.push(d.as_millis() as u64);
                },
            );
            assert!(handle.is_null());
            assert_eq!(attempts, CREATE_THREAD_MAX_ATTEMPTS);
            assert_eq!(sleeps, CREATE_THREAD_BACKOFF_MS);
            assert_eq!(
                tls_last_error.get(),
                err_code,
                "exhaustion must restore exact Win32 error {err_code}"
            );
        }
    }

    #[test]
    fn create_thread_non_transient_error_aborts_immediately() {
        use std::cell::Cell;
        use super::{ERROR_INVALID_PARAMETER, create_thread_with_retry};

        const ERROR_ACCESS_DENIED: u32 = 5;
        for err_code in [ERROR_INVALID_PARAMETER, ERROR_ACCESS_DENIED, 0] {
            let tls_last_error = Cell::new(0u32);
            let mut attempts = 0u32;
            let handle = create_thread_with_retry(
                || {
                    attempts += 1;
                    tls_last_error.set(err_code);
                    std::ptr::null_mut()
                },
                || tls_last_error.get(),
                |e| tls_last_error.set(e),
                |_| panic!("non-transient error {err_code} must never sleep or retry"),
            );
            assert!(handle.is_null());
            assert_eq!(attempts, 1);
            assert_eq!(tls_last_error.get(), err_code);
        }
    }

    #[test]
    fn create_thread_transient_then_success_preserves_tid_flags_and_no_duplicate_start() {
        use std::cell::Cell;
        use super::{
            ERROR_COMMITMENT_LIMIT, ERROR_NOT_ENOUGH_MEMORY, create_thread_flags,
            create_thread_with_retry,
        };

        // Fast path keeps exact caller flags; bound/float path adds CREATE_SUSPENDED.
        assert_eq!(create_thread_flags(0, false, false), 0);
        assert_eq!(create_thread_flags(CREATE_SUSPENDED, false, false), CREATE_SUSPENDED);
        assert_eq!(create_thread_flags(0, true, false), CREATE_SUSPENDED);
        assert_eq!(create_thread_flags(0, false, true), CREATE_SUSPENDED);
        assert_eq!(create_thread_flags(CREATE_SUSPENDED, true, true), CREATE_SUSPENDED);

        let fake_handle = std::ptr::NonNull::<c_void>::dangling().as_ptr();
        let tls_last_error = Cell::new(0u32);
        let mut attempts = 0u32;
        let mut tid = 0u32;
        let mut sleeps = Vec::new();
        let caller_flags = CREATE_SUSPENDED;
        let create_flags = create_thread_flags(caller_flags, true, false);
        assert_eq!(create_flags, CREATE_SUSPENDED);

        let handle = create_thread_with_retry(
            || {
                attempts += 1;
                match attempts {
                    1 => {
                        tls_last_error.set(ERROR_NOT_ENOUGH_MEMORY);
                        std::ptr::null_mut()
                    }
                    2 => {
                        tls_last_error.set(ERROR_COMMITMENT_LIMIT);
                        std::ptr::null_mut()
                    }
                    3 => {
                        tid = 0x1234;
                        fake_handle
                    }
                    _ => panic!("must never retry after returning a non-null handle"),
                }
            },
            || tls_last_error.get(),
            |e| tls_last_error.set(e),
            |d| {
                tls_last_error.set(0);
                sleeps.push(d.as_millis() as u64);
            },
        );
        assert_eq!(handle, fake_handle);
        assert_eq!(attempts, 3);
        assert_eq!(sleeps, [1, 2]);
        assert_eq!(tid, 0x1234);
        assert!(resume_created_thread(
            handle,
            caller_flags,
            |_| panic!("caller-suspended thread must remain suspended"),
            |_| panic!("succeeded thread must not be terminated"),
            |_| panic!("succeeded thread must not be closed"),
        ));
    }

    #[test]
    fn set_thread_group_affinity_passes_zero_through_in_every_mode() {
        for mode in [Mode::Fast, Mode::Ccd, Mode::Title, Mode::Free] {
            assert_eq!(
                place_group_affinity_mask(mode, 0, 0, 1),
                Some(Placed::AsItIs),
                "{mode:?}",
            );
        }
    }

    #[test]
    fn set_thread_group_affinity_rejects_unsupported_title_groups() {
        assert_eq!(place_group_affinity_mask(Mode::Title, 1, 1, 2), None);
        assert_eq!(
            place_group_affinity_mask(Mode::Fast, 0, 1, 1),
            Some(Placed::Dropped),
        );
        assert_eq!(
            place_group_affinity_mask(Mode::Fast, 1, 1, 2),
            Some(Placed::Dropped),
        );
        assert_eq!(place_group_affinity_mask(Mode::Fast, 1, 1, 1), None);
        for mode in [Mode::Ccd, Mode::Free] {
            assert_eq!(place_group_affinity_mask(mode, 2, 1, 2), None);
        }
    }

    #[test]
    fn translated_group_affinity_uses_host_group_zero_and_clears_reserved() {
        let host = host_group_affinity(0x30);
        assert_eq!(host.mask, 0x30);
        assert_eq!(host.group, 0);
        assert_eq!(host.reserved, [0; 3]);
    }

    struct WarnLines(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for WarnLines {
        fn register_callsite(
            &self,
            metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if *metadata.level() <= tracing::Level::WARN {
                tracing::subscriber::Interest::sometimes()
            } else {
                tracing::subscriber::Interest::never()
            }
        }

        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() != tracing::Level::WARN {
                return;
            }
            struct Text(String);
            impl tracing::field::Visit for Text {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if !self.0.is_empty() {
                        self.0.push(' ');
                    }
                    self.0.push_str(&format!("{}={value:?}", field.name()));
                }
            }
            let mut text = Text(String::new());
            event.record(&mut text);
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(text.0);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn capture_warns<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let got = tracing::subscriber::with_default(WarnLines(lines.clone()), f);
        let lines = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (got, lines)
    }

    #[test]
    fn denormals_switch_defaults_to_keep_allows_flush_and_warns_on_unknown() {
        for (raw, expected) in [
            (None, false),
            (Some(""), false),
            (Some("  "), false),
            (Some("keep"), false),
            (Some(" KEEP "), false),
            (Some("flush"), true),
            (Some(" FLUSH "), true),
        ] {
            let (got, warns) = capture_warns(|| super::parse_denormals(raw.map(OsStr::new)));
            assert_eq!(got, expected, "{raw:?}");
            assert!(warns.is_empty(), "{raw:?} unexpectedly warned: {warns:?}");
        }

        for (bad, needle) in [("invalid", "invalid"), ("1", "1"), ("\"flush\"", "flush")] {
            let (got, warns) = capture_warns(|| super::parse_denormals(Some(OsStr::new(bad))));
            assert!(!got, "{bad:?} must keep default false");
            assert_eq!(warns.len(), 1, "{bad:?} warns: {warns:?}");
            assert!(warns[0].contains("LARP_DENORMALS"), "{bad:?}: {warns:?}");
            assert!(warns[0].contains("none of flush, keep"), "{bad:?}: {warns:?}");
            assert!(warns[0].contains(needle), "{bad:?}: {warns:?}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let value = OsStr::from_bytes(b"flus\xffh");
            let (got, warns) = capture_warns(|| super::parse_denormals(Some(value)));
            assert!(!got);
            assert_eq!(warns.len(), 1, "{warns:?}");
            assert!(warns[0].contains("LARP_DENORMALS"), "{warns:?}");
        }

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let value = std::ffi::OsString::from_wide(&[0x66, 0x6c, 0xD800]);
            let (got, warns) = capture_warns(|| super::parse_denormals(Some(&value)));
            assert!(!got);
            assert_eq!(warns.len(), 1, "{warns:?}");
            assert!(warns[0].contains("LARP_DENORMALS"), "{warns:?}");
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod ftz_daz_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    const EXPECTED_FTZ_DAZ: u32 = 0x8040;

    fn on_wine() -> bool {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: static NUL-terminated names for ntdll and Wine's export.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    }

    fn mxcsr() -> u32 {
        let mut csr = 0u32;
        // SAFETY: reads this thread's SSE control word.
        unsafe { std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack)) };
        csr
    }

    fn set_mxcsr(csr: u32) {
        // SAFETY: writes this thread's SSE control word with a caller-supplied value.
        unsafe { std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const csr, options(nostack)) };
    }

    struct ThreadHandle(*mut c_void);

    impl Drop for ThreadHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(*mut c_void) -> i32);
                // SAFETY: `self.0` is an owned Win32 handle returned by `CreateThread`.
                let _ = close(self.0);
            }
        }
    }

    extern "system" fn report(out: *mut c_void) -> u32 {
        // SAFETY: creator passed one `Arc<[AtomicU32; 2]>` via `Arc::into_raw`.
        let slot = unsafe { Arc::from_raw(out.cast::<[AtomicU32; 2]>()) };
        let tiny = std::hint::black_box(f32::from_bits(1));
        slot[0].store(mxcsr(), Ordering::Release);
        slot[1].store(
            (tiny * std::hint::black_box(1.0f32)).to_bits(),
            Ordering::Release,
        );
        7
    }

    fn assert_report_start(thread: &ThreadHandle) {
        const THREAD_QUERY_SET_WIN32_START_ADDRESS: u32 = 9;
        let query = host!(
            "ntdll.dll",
            "NtQueryInformationThread": extern "system" fn(*mut c_void, u32, *mut usize, u32, *mut u32) -> i32
        );
        let mut win32_start = 0usize;
        let status = query(
            thread.0,
            THREAD_QUERY_SET_WIN32_START_ADDRESS,
            &raw mut win32_start,
            size_of::<usize>() as u32,
            std::ptr::null_mut(),
        );
        assert_eq!(status, 0);
        assert_eq!(win32_start, report as *const () as usize);
    }

    fn run_created_thread_probe() -> (u32, u32) {
        let wait = host!("kernel32.dll", "WaitForSingleObject": extern "system" fn(*mut c_void, u32) -> u32);
        let resume = host!("kernel32.dll", "ResumeThread": extern "system" fn(*mut c_void) -> u32);
        let code = host!("kernel32.dll", "GetExitCodeThread": extern "system" fn(*mut c_void, *mut u32) -> i32);

        let seen = Arc::new([AtomicU32::new(0), AtomicU32::new(u32::MAX)]);
        let raw = Arc::into_raw(Arc::clone(&seen));
        let raw_thread = CreateThread(
            std::ptr::null(),
            0,
            report as *const c_void,
            raw.cast_mut().cast(),
            CREATE_SUSPENDED,
            std::ptr::null_mut(),
        );
        if raw_thread.is_null() {
            // SAFETY: thread was never created so the thread-owned `Arc` clone must be reclaimed here.
            unsafe { drop(Arc::from_raw(raw)) };
            panic!("CreateThread returned null");
        }
        let thread = ThreadHandle(raw_thread);

        let wine = on_wine();
        if !wine {
            assert_report_start(&thread);
        }
        assert_eq!(resume(thread.0), 1, "expected one suspension");
        assert_eq!(wait(thread.0, 10_000), 0);
        if wine {
            assert_report_start(&thread);
        }
        let mut exit = 0;
        assert!(code(thread.0, &mut exit) != 0);
        assert_eq!(exit, 7);
        (seen[0].load(Ordering::Acquire), seen[1].load(Ordering::Acquire))
    }

    #[test]
    #[ignore = "spawned in isolated child processes by title_threads_flush_and_keep_denormals_in_isolated_processes"]
    fn title_threads_flush_denormals_probe() {
        set_mxcsr(mxcsr() & !EXPECTED_FTZ_DAZ);
        assert_eq!(mxcsr() & EXPECTED_FTZ_DAZ, 0);

        let (seen_csr, seen_denormal) = run_created_thread_probe();
        assert_eq!(seen_csr & EXPECTED_FTZ_DAZ, EXPECTED_FTZ_DAZ, "mxcsr {seen_csr:#x}");
        assert_eq!(seen_denormal, 0, "denormal was not flushed on created thread");
        let (rust_csr, rust_denormal) = run_rust_thread_probe();
        assert_eq!(rust_csr & EXPECTED_FTZ_DAZ, EXPECTED_FTZ_DAZ, "Rust worker mxcsr {rust_csr:#x}");
        assert_eq!(rust_denormal, 0, "denormal was not flushed on Rust-owned worker");

        apply_thread_denormal_mode();
        assert_eq!(mxcsr() & EXPECTED_FTZ_DAZ, EXPECTED_FTZ_DAZ);
    }

    #[test]
    #[ignore = "spawned in isolated child processes by title_threads_flush_and_keep_denormals_in_isolated_processes"]
    fn title_threads_keep_denormals_probe() {
        set_mxcsr(mxcsr() & !EXPECTED_FTZ_DAZ);
        assert_eq!(mxcsr() & EXPECTED_FTZ_DAZ, 0);

        apply_thread_denormal_mode();
        assert_eq!(mxcsr() & EXPECTED_FTZ_DAZ, 0, "keep mode altered calling thread MXCSR");

        let (seen_csr, seen_denormal) = run_created_thread_probe();
        assert_eq!(seen_csr & EXPECTED_FTZ_DAZ, 0, "keep mode altered created thread MXCSR {seen_csr:#x}");
        assert_eq!(seen_denormal, 1, "keep mode unexpectedly flushed subnormal");
        let (rust_csr, rust_denormal) = run_rust_thread_probe();
        assert_eq!(rust_csr & EXPECTED_FTZ_DAZ, 0, "keep mode altered Rust worker MXCSR {rust_csr:#x}");
        assert_eq!(rust_denormal, 1, "keep mode unexpectedly flushed Rust worker subnormal");
    }

    fn assert_probe_passed(mode: &str, out: &std::process::Output) {
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "{mode} probe failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
    }

    fn run_rust_thread_probe() -> (u32, u32) {
        std::thread::spawn(|| {
            set_mxcsr(mxcsr() & !EXPECTED_FTZ_DAZ);
            apply_thread_denormal_mode();
            let tiny = std::hint::black_box(f32::from_bits(1));
            (
                mxcsr(),
                (tiny * std::hint::black_box(1.0f32)).to_bits(),
            )
        })
        .join()
        .expect("Rust-owned worker probe")
    }

    #[test]
    fn title_threads_flush_and_keep_denormals_in_isolated_processes() {
        let exe = std::env::current_exe().expect("current test executable");

        let default_out = std::process::Command::new(&exe)
            .env_remove("LARP_DENORMALS")
            .args([
                "--exact",
                "modules::placement::ftz_daz_tests::title_threads_keep_denormals_probe",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn default keep denormals probe");
        assert_probe_passed("default keep", &default_out);

        let keep_out = std::process::Command::new(&exe)
            .env("LARP_DENORMALS", "keep")
            .args([
                "--exact",
                "modules::placement::ftz_daz_tests::title_threads_keep_denormals_probe",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn explicit keep denormals probe");
        assert_probe_passed("explicit keep", &keep_out);

        let flush_out = std::process::Command::new(&exe)
            .env("LARP_DENORMALS", "flush")
            .args([
                "--exact",
                "modules::placement::ftz_daz_tests::title_threads_flush_denormals_probe",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn flush denormals probe");
        assert_probe_passed("flush", &flush_out);
    }
}
