//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination, an address (a request whose destination is physical pages
//! fails, [`execute`]). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! A BCPack request from a file is served from the decoded-result store
//! when it holds the same request's bytes, and its decoded bytes are kept
//! there when not ([`store`]); every other request is decoded.
//! Diagnostics builds count the requests and their time ([`stats`]).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use larp_formats::bcpack::{self, Tables};
use larp_gpu::mips::Destination;

mod destinations;
mod stats;
mod store;

use stats::{Phase, Served, Stamp};

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// The factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_OPERATION_ABORTED)`: cancelled I/O.
const OPERATION_ABORTED: HRESULT = 0x8007_03E3_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let seeks = seek_penalty(&file);
    tracing::debug!(path = name, iid = iid_text(iid), seek_penalty = ?seeks, "dstorage: file opened");
    let id = store::FileId::of(&name, &file);
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File::new(file, seeks, id));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::debug!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries },
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus a field the title sets to 1.
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name);
    tracing::debug!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        unknown = desc.unknown,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let lane = Lane::new(desc.priority, desc.capacity);
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), Queue { id }),
    )
}

fn staging_override() -> Option<u64> {
    static BYTES: OnceLock<Option<u64>> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_STAGING_MB")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_STAGING_MB"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|mb| mb.clamp(16, 512) << 20)
    })
}

/// Machine-adaptive staging floor (bytes) so area-load decode bursts are not
/// throttled to the console's 32 MiB limit on PCs with sufficient RAM.
fn staging_floor(ram_gib: Option<u64>) -> u64 {
    match ram_gib {
        Some(gb) if gb >= 20 => 128 << 20,
        Some(gb) if gb >= 14 => 64 << 20,
        Some(_) => STAGING,
        None => 64 << 20,
    }
}

/// The title asks for 32 MiB and stops if this fails.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    let floor = staging_floor(total_ram_gib());
    let effective = staging_override().unwrap_or_else(|| u64::from(size).max(floor));
    tracing::debug!(requested = size, effective, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = effective;
    }
    S_OK
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),            // 0x18 (2020: queue creation)
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Direct unbuffered reads under RAM pressure (3C-05).

/// Enter unbuffered direct reads strictly below 2048 MiB free physical RAM.
const DIRECT_ENTER_FREE_BYTES: u64 = 2048 << 20;
/// Exit unbuffered direct reads strictly above 3072 MiB free physical RAM.
const DIRECT_EXIT_FREE_BYTES: u64 = 3072 << 20;
/// Scratch alignment and maximum supported sector size for unbuffered I/O.
const DIRECT_ALIGN: usize = 4096;
/// Maximum aligned scratch buffer capacity per in-flight direct read (1 MiB).
const DIRECT_SCRATCH_CAP: usize = 1 << 20;
/// Cumulative non-EOF direct-read errors before permanently disabling direct reads on a handle.
const DIRECT_MAX_ERRORS: u32 = 8;
/// Maximum idle 1 MiB scratch buffers retained while direct mode stays active.
const DIRECT_SCRATCH_POOL_MAX: usize = 8;
/// Minimum interval between `GlobalMemoryStatusEx` polls for direct-read hysteresis.
const DIRECT_POLL_INTERVAL_MS: u64 = 250;

/// Shared hysteresis state for unbuffered direct reads:
/// - `< 2048 MiB` free RAM -> enter direct reads (`true`)
/// - `> 3072 MiB` free RAM -> exit to cached reads (`false`)
/// - exact equality (`2048 MiB` or `3072 MiB`) or between -> retain prior state
/// - unknown/failed telemetry (`None`) -> cached reads (`false`)
struct DirectHysteresis {
    active: AtomicBool,
}

impl DirectHysteresis {
    const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
        }
    }

    fn update(&self, free_bytes: Option<u64>) -> bool {
        let Some(free) = free_bytes else {
            self.active.store(false, Ordering::Relaxed);
            return false;
        };
        let was = self.active.load(Ordering::SeqCst);
        let next = if free < DIRECT_ENTER_FREE_BYTES {
            true
        } else if free > DIRECT_EXIT_FREE_BYTES {
            false
        } else {
            was
        };
        if next != was {
            self.active.store(next, Ordering::SeqCst);
        }
        next
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
}

static DIRECT_READ_MODE: DirectHysteresis = DirectHysteresis::new();
static DIRECT_SCRATCH_POOL: DirectScratchPool = DirectScratchPool::new();

#[cfg(windows)]
fn available_ram_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` is initialized to the struct size and Windows fills the buffer.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem.ullAvailPhys)
}

#[cfg(not(windows))]
fn available_ram_bytes() -> Option<u64> {
    None
}

fn should_use_direct_reads() -> bool {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    static LAST_POLL_MS: AtomicU64 = AtomicU64::new(0);
    let now_ms = EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1;
    let last = LAST_POLL_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last) >= DIRECT_POLL_INTERVAL_MS
        && LAST_POLL_MS
            .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        let active = DIRECT_READ_MODE.update(available_ram_bytes());
        if !active {
            DIRECT_SCRATCH_POOL.release_idle_if_quiescent();
        }
        return active;
    }
    DIRECT_READ_MODE.is_active()
}

/// Validates volume logical and device physical sector sizes for unbuffered I/O.
/// Rejects zero, non-power-of-two, or `> 4096`-byte sectors so unsupported
/// devices cleanly stay on cached reads.
fn validated_direct_sector(logical_sector: u32, physical_sector: u32) -> Option<usize> {
    if logical_sector == 0 || !logical_sector.is_power_of_two() {
        return None;
    }
    let phys = if physical_sector == 0 {
        logical_sector
    } else if !physical_sector.is_power_of_two() {
        return None;
    } else {
        physical_sector
    };
    let sector = logical_sector.max(phys) as usize;
    if sector > DIRECT_ALIGN
        || !DIRECT_ALIGN.is_multiple_of(sector)
        || !DIRECT_SCRATCH_CAP.is_multiple_of(DIRECT_ALIGN)
    {
        return None;
    }
    Some(DIRECT_ALIGN)
}

#[cfg(windows)]
fn query_direct_alignment(file: &std::fs::File) -> Option<usize> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_STORAGE_INFO, FileStorageInfo, GetFileInformationByHandleEx,
    };
    let mut info: FILE_STORAGE_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is a valid open handle and `info` has size `size_of::<FILE_STORAGE_INFO>()`.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStorageInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STORAGE_INFO>() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let physical = info
        .PhysicalBytesPerSectorForAtomicity
        .max(info.PhysicalBytesPerSectorForPerformance);
    validated_direct_sector(info.LogicalBytesPerSector, physical)
}

#[cfg(not(windows))]
fn query_direct_alignment(_file: &std::fs::File) -> Option<usize> {
    None
}

/// 4096-byte aligned heap buffer (`<= 1 MiB`) for `FILE_FLAG_NO_BUFFERING` reads.
struct AlignedScratch {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
}

// SAFETY: `AlignedScratch` has unique ownership of its heap allocation.
unsafe impl Send for AlignedScratch {}

impl AlignedScratch {
    fn new(len: usize) -> Result<Self, HRESULT> {
        if len == 0 || len > DIRECT_SCRATCH_CAP || !len.is_multiple_of(DIRECT_ALIGN) {
            return Err(E_INVALIDARG);
        }
        let layout = std::alloc::Layout::from_size_align(len, DIRECT_ALIGN).map_err(|_| E_OUTOFMEMORY)?;
        // SAFETY: `len > 0` and `DIRECT_ALIGN` is a non-zero power of two.
        let raw = unsafe { std::alloc::alloc(layout) };
        let Some(ptr) = std::ptr::NonNull::new(raw) else {
            return Err(E_OUTOFMEMORY);
        };
        Ok(Self { ptr, len })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` is valid for `len` bytes and uniquely owned by `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedScratch {
    fn drop(&mut self) {
        if let Ok(layout) = std::alloc::Layout::from_size_align(self.len, DIRECT_ALIGN) {
            // SAFETY: matches the exact layout used in `AlignedScratch::new`.
            unsafe { std::alloc::dealloc(self.ptr.as_ptr(), layout) };
        }
    }
}

/// Pool of 4096-byte aligned scratch buffers (`<= 1 MiB`) that only frees idle
/// buffers once all outstanding direct I/O leases have completed.
struct DirectScratchPool {
    idle: Mutex<Vec<AlignedScratch>>,
    in_flight: AtomicUsize,
}

impl DirectScratchPool {
    const fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
        }
    }

    fn acquire(&self, len: usize) -> Result<ScratchLease<'_>, HRESULT> {
        self.acquire_with_mode(len, &DIRECT_READ_MODE)
    }

    fn acquire_with_mode<'a>(
        &'a self,
        len: usize,
        mode: &'a DirectHysteresis,
    ) -> Result<ScratchLease<'a>, HRESULT> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let reused = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.iter()
                .position(|b| b.len == len)
                .map(|i| idle.swap_remove(i))
        };
        let buf = match reused {
            Some(buf) => buf,
            None => match AlignedScratch::new(len) {
                Ok(buf) => buf,
                Err(hr) => {
                    let remaining = self.in_flight.fetch_sub(1, Ordering::SeqCst) - 1;
                    if remaining == 0 && !mode.is_active() {
                        self.release_idle_if_quiescent();
                    }
                    return Err(hr);
                }
            },
        };
        Ok(ScratchLease {
            pool: self,
            mode,
            buf: Some(buf),
            keep_on_drop: true,
        })
    }

    /// Frees idle scratch buffers ONLY when no direct I/O is outstanding.
    /// Returns `true` if quiescent (idle pool drained), `false` if I/O is still in flight.
    fn release_idle_if_quiescent(&self) -> bool {
        if self.in_flight.load(Ordering::SeqCst) != 0 {
            return false;
        }
        let drained = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if self.in_flight.load(Ordering::SeqCst) != 0 {
                return false;
            }
            let drained = std::mem::take(&mut *idle);
            idle.shrink_to_fit();
            drained
        };
        drop(drained);
        true
    }
}

struct ScratchLease<'a> {
    pool: &'a DirectScratchPool,
    mode: &'a DirectHysteresis,
    buf: Option<AlignedScratch>,
    keep_on_drop: bool,
}

impl ScratchLease<'_> {
    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.buf.as_mut().expect("active scratch lease").as_mut_slice()
    }
}

impl Drop for ScratchLease<'_> {
    fn drop(&mut self) {
        let buf = self.buf.take();
        if let Some(buf) = buf
            && self.keep_on_drop
            && self.mode.is_active()
        {
            let mut idle = self.pool.idle.lock().unwrap_or_else(|e| e.into_inner());
            if idle.len() < DIRECT_SCRATCH_POOL_MAX {
                idle.push(buf);
            }
        }
        let remaining = self.pool.in_flight.fetch_sub(1, Ordering::SeqCst) - 1;
        if remaining == 0 && !self.mode.is_active() {
            self.pool.release_idle_if_quiescent();
        }
    }
}

// Files.

struct File {
    file: std::fs::File,
    /// Cached file length in bytes (initialized from `FileId.size` when present,
    /// else one `metadata().len()` at open; `0` if unavailable). Valid reads
    /// (`end <= len`) take zero Win32 metadata syscalls; `end > len` triggers a
    /// cold 1-shot `metadata().len()` refresh to preserve `#5914` bounds checks
    /// while handling growing files.
    len: AtomicU64,
    /// Handles the workers read through, reopened from `file` and given
    /// back after each read. A synchronous handle runs one read at a time,
    /// so workers sharing `file` would wait for each other's reads.
    readers: Mutex<Vec<std::fs::File>>,
    /// No more handles are opened: `file` is on a drive that seeks (or one
    /// the host can't tell), or the host refused to reopen it. Reads that
    /// find `readers` empty go through `file`, one at a time as before.
    no_readers: AtomicBool,
    /// Separate `FILE_FLAG_NO_BUFFERING` handles — NEVER mixed with cached `readers`.
    direct_readers: Mutex<Vec<std::fs::File>>,
    /// Validated volume/device sector alignment (`Some(4096)`), or `None` if unsupported.
    direct_align: Option<usize>,
    /// Cumulative non-EOF direct-read errors on this handle; permanently disables
    /// direct reads on this handle at [`DIRECT_MAX_ERRORS`] (8).
    direct_errors: AtomicU32,
    /// Permanently disables direct reads on this handle once set.
    direct_disabled: AtomicBool,
    /// What the decoded-result store knows it by (`None`: its size and
    /// time could not be read; nothing of it is stored).
    id: Option<store::FileId>,
}

fn initial_file_len(file: &std::fs::File, id: Option<&store::FileId>) -> u64 {
    id.map(store::FileId::size)
        .or_else(|| file.metadata().ok().map(|m| m.len()))
        .unwrap_or(0)
}

impl File {
    /// `seeks`: whether the drive under `file` pays for seeks (`None`: the
    /// host can't tell). Reads go side by side only where it's known not to.
    fn new(file: std::fs::File, seeks: Option<bool>, id: Option<store::FileId>) -> Self {
        let len = initial_file_len(&file, id.as_ref());
        let direct_align = query_direct_alignment(&file);
        File {
            file,
            len: AtomicU64::new(len),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(seeks != Some(false)),
            direct_readers: Mutex::new(Vec::new()),
            direct_align,
            direct_errors: AtomicU32::new(0),
            direct_disabled: AtomicBool::new(direct_align.is_none()),
            id,
        }
    }

    fn drain_direct_readers(&self) {
        let drained = {
            let mut pool = self.direct_readers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *pool)
        };
        drop(drained);
    }

    #[allow(dead_code)]
    fn note_direct_error(&self) -> u32 {
        let count = self.direct_errors.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        if count >= DIRECT_MAX_ERRORS {
            self.direct_disabled.store(true, Ordering::Release);
            // Drop any pooled unbuffered handles outside the lock now that this handle is permanently cached.
            self.drain_direct_readers();
        }
        count
    }

    #[cfg(windows)]
    fn direct_reader(&self) -> Option<std::fs::File> {
        if self.direct_align.is_none()
            || self.direct_disabled.load(Ordering::Acquire)
            || self.no_readers.load(Ordering::Relaxed)
        {
            return None;
        }
        if let Some(reader) = self.direct_readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(reader);
        }
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ, ReOpenFile,
        };
        const GENERIC_READ: u32 = 0x8000_0000;
        // SAFETY: `file` is an open handle; the new unbuffered handle is ours alone.
        let handle = unsafe {
            ReOpenFile(
                self.file.as_raw_handle(),
                GENERIC_READ,
                FILE_SHARE_READ,
                FILE_FLAG_NO_BUFFERING,
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            if !self.direct_disabled.swap(true, Ordering::Release) {
                tracing::debug!(
                    error = %std::io::Error::last_os_error(),
                    "dstorage: reopening an unbuffered file handle failed; staying cached"
                );
                self.drain_direct_readers();
            }
            return None;
        }
        // SAFETY: a handle we just opened and nobody else owns.
        Some(unsafe { std::fs::File::from_raw_handle(handle) })
    }

    #[cfg(not(windows))]
    fn direct_reader(&self) -> Option<std::fs::File> {
        None
    }

    fn return_direct_reader(&self, reader: std::fs::File) {
        let mut rejected = None;
        if self.direct_disabled.load(Ordering::Acquire) {
            rejected = Some(reader);
        } else {
            let mut pool = self.direct_readers.lock().unwrap_or_else(|e| e.into_inner());
            if self.direct_disabled.load(Ordering::Acquire) {
                rejected = Some(reader);
            } else {
                pool.push(reader);
            }
        }
        // Never call `CloseHandle` while holding `self.direct_readers`.
        drop(rejected);
    }

    fn check_range_with(
        &self,
        offset: u64,
        source_size: u32,
        refresh_len: impl FnOnce(&std::fs::File) -> std::io::Result<u64>,
    ) -> Result<(), HRESULT> {
        if source_size == 0 {
            return Ok(());
        }
        let Some(end) = offset.checked_add(u64::from(source_size)) else {
            return Err(END_OF_FILE);
        };
        if end <= self.len.load(Ordering::Relaxed) {
            return Ok(());
        }
        let fresh = refresh_len(&self.file).map_err(|error| from_win32(&error))?;
        self.len.store(fresh, Ordering::Relaxed);
        if end > fresh {
            return Err(END_OF_FILE);
        }
        Ok(())
    }

    /// A handle of its own for one read: a returned one, else `file`
    /// reopened (`None` if the host refuses; read through `file` then).
    fn reader(&self) -> Option<std::fs::File> {
        if let Some(reader) = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(reader);
        }
        if self.no_readers.load(Ordering::Relaxed) {
            return None;
        }
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};
        const GENERIC_READ: u32 = 0x8000_0000;
        // SAFETY: `file` is an open handle; the new one is ours alone.
        let handle = unsafe { ReOpenFile(self.file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, 0) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            if !self.no_readers.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %std::io::Error::last_os_error(), "dstorage: reopening a file failed");
            }
            return None;
        }
        // SAFETY: a handle we just opened and nobody else owns.
        Some(unsafe { std::fs::File::from_raw_handle(handle) })
    }
}

/// Whether the drive under `file` pays for seeks (a spinning disk), where
/// reads side by side could cost more seeks than they save. `None` if the
/// host can't tell.
fn seek_penalty(file: &std::fs::File) -> Option<bool> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW, OPEN_EXISTING, VOLUME_NAME_GUID,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
        StorageDeviceSeekPenaltyProperty,
    };
    // `\\?\Volume{...}\the\path`: the volume is the part before the 4th `\`.
    let mut path = vec![0u16; 512];
    loop {
        // SAFETY: `path` holds `path.len()` characters.
        let n = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), path.len() as u32, VOLUME_NAME_GUID)
        } as usize;
        match n {
            0 => return None,
            n if n >= path.len() => path.resize(n + 1, 0),
            n => break path.truncate(n),
        }
    }
    let end = path.iter().enumerate().filter(|&(_, &c)| c == u16::from(b'\\')).nth(3)?.0;
    path.truncate(end);
    path.push(0);
    // SAFETY: a NUL-terminated path; no access is asked, only queries.
    let handle = unsafe {
        CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: a handle we just opened and nobody else owns; closed on drop.
    let volume = unsafe { std::fs::File::from_raw_handle(handle) };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut answer = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut size = 0u32;
    // SAFETY: both buffers are the sizes passed; the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            (&raw mut answer).cast(),
            size_of_val(&answer) as u32,
            &mut size,
            std::ptr::null_mut(),
        )
    };
    (ok != 0 && size as usize >= size_of_val(&answer)).then_some(answer.IncursSeekPenalty)
}

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    status_result(this, index) != E_PENDING
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const PRIORITY_CLASSES: usize = 4;
const COST: [u64; PRIORITY_CLASSES] = [1000, 100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;
/// Maximum smaller requests that may bypass a blocked minimum-virtual-time
/// winner before `Lanes::start` pauses bypasses so in-flight staging drains.
const MAX_HOL_BYPASS: usize = 4;

#[derive(Clone, Copy)]
struct BlockedWinner {
    lane: u64,
    seq: u64,
    bypasses: usize,
}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    destinations: destinations::Destinations,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// Blocked minimum-virtual-time winner and its bypass count for HoL fairness.
    blocked: Option<BlockedWinner>,
    /// Displaced ordinary WRR leader `(lane_id, seq)` protected on the next
    /// turn after one bounded submitted-barrier urgency promotion.
    owed: Option<(u64, u64)>,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; PRIORITY_CLASSES],
    now: u64,
    lane_now: [u64; PRIORITY_CLASSES],
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started (with when they
    /// were submitted, and their destination: [`Command::Read`]), status
    /// entries not written, reads running, and failures not yet reported.
    reads: VecDeque<(u64, QueuedRequest, Stamp, Option<Destination>)>,
    statuses: VecDeque<(u64, Status)>,
    /// Reads running, each with its destination range if it names an
    /// address ([`Request::address_destination`]).
    running: BTreeMap<u64, Option<(usize, usize)>>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
}

// SAFETY: requests point into title memory and our own objects; file sources
// and status arrays count their references atomically, and title buffers stay
// valid until the title has seen them complete.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: QueuedRequest,
    /// Its destination ([`Command::Read`]), taken when it has run.
    into: Option<Destination>,
    staging: u64,
    queued: Stamp,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

#[cfg(windows)]
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` is initialized to the struct size and Windows fills the buffer.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem.ullTotalPhys >> 30)
}

#[cfg(not(windows))]
fn total_ram_gib() -> Option<u64> {
    None
}

/// Physical-RAM worker tiers for default DirectStorage decompression workers.
///
/// Unset `LARP_DSTORAGE_WORKERS` shares system RAM and CPU time with concurrent
/// host D3D12 pipeline compilation, render/lander threads, and DirectStorage
/// staging. Bounding default decompression workers to `memory_cap(ram_gib)`
/// (4 at <=16 GiB, 6 at <=24 GiB, 8 above or if unknown; `GlobalMemoryStatusEx`
/// rounds `ullTotalPhys >> 30` down, so 16/24/32/64 GiB hosts typically report
/// 15/23/31/63 GiB) avoids 12/16/24-worker contention on high-core-count PCs.
/// Explicit `LARP_DSTORAGE_WORKERS` / `DARNER_DSTORAGE_WORKERS` stays uncapped
/// by RAM (`clamp(1, 64)`).
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(_) => 8,
        None => 8,
    }
}

fn dstorage_workers_for(ram_gib: Option<u64>, parallelism: usize) -> usize {
    // 8 workers on 12+ logical threads (avoiding 12/16/24-worker contention
    // with render/lander threads), scaled down on smaller CPUs and capped by
    // installed RAM (`memory_cap`).
    let cpu_cap = if parallelism >= 12 {
        8
    } else if parallelism >= 8 {
        (parallelism / 2).max(4)
    } else {
        parallelism.max(1)
    };
    cpu_cap.min(memory_cap(ram_gib))
}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    destinations: Default::default(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: staging_override().unwrap_or_else(|| staging_floor(total_ram_gib())),
                    starved: false,
                    blocked: None,
                    owed: None,
                    clock: [0; PRIORITY_CLASSES],
                    now: 0,
                    lane_now: [0; PRIORITY_CLASSES],
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        let parallelism = std::thread::available_parallelism().map_or(4, |n| n.get());
        let default_workers = dstorage_workers_for(total_ram_gib(), parallelism);
        let workers = std::env::var("LARP_DSTORAGE_WORKERS")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_WORKERS"))
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1, 64))
            .unwrap_or(default_workers);
        let started = (0..workers)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(|| work(scheduler))
                    .is_ok()
            })
            .count();
        tracing::debug!(workers = started, "dstorage: workers");
        #[cfg(feature = "diagnostics")]
        {
            larp_gpu::overlay::perf::set_storage_diagnostics_supported();
            larp_gpu::on_report(stats::report);
        }
    });
    Some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Keeps BCPack requests' decoded bytes in `dir` (a folder of the cache)
/// across runs ([`store`]).
pub fn use_cache(dir: std::path::PathBuf) {
    #[cfg(feature = "diagnostics")]
    larp_gpu::overlay::perf::set_storage_diagnostics_supported();
    store::open(dir);
}

/// Requests waiting for a worker and running, over every queue.
#[cfg(feature = "diagnostics")]
fn depth_now() -> (usize, usize) {
    let Some(scheduler) = scheduler() else {
        return (0, 0);
    };
    let lanes = scheduler.lock();
    lanes
        .lanes
        .values()
        .fold((0, 0), |(w, r), l| (w + l.reads.len(), r + l.running.len()))
}

/// Queue depth threshold that triggers worker priority boost during area loads.
const BURST_BOOST_PENDING: usize = 4;
/// Maximum number of DirectStorage workers simultaneously boosted to
/// `THREAD_PRIORITY_NORMAL` so bursts do not oversubscribe CPU cores alongside
/// title and subrender recording threads.
const MAX_BOOSTED_WORKERS: usize = 2;
/// Number of singleton scheduler workers currently boosted to
/// `THREAD_PRIORITY_NORMAL` (capped at `MAX_BOOSTED_WORKERS`).
static BOOSTED_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Decides whether a worker should stay boosted (`THREAD_PRIORITY_NORMAL`) or
/// run at steady-state (`THREAD_PRIORITY_BELOW_NORMAL`) with hysteresis:
/// boosts at `>= BURST_BOOST_PENDING` queued reads, keeps the boost while
/// queued reads remain (`1..BURST_BOOST_PENDING`), and drops boost when the
/// queue drains (`pending == 0`).
fn next_worker_boost(boosted: bool, pending: usize) -> bool {
    if pending >= BURST_BOOST_PENDING {
        true
    } else if pending == 0 {
        false
    } else {
        boosted
    }
}

/// Acquires, retains, or releases a worker's boost token against `counter`,
/// capping concurrently boosted workers at `max_boosted`.
#[cfg(test)]
fn acquire_or_keep_boost(
    counter: &AtomicUsize,
    currently_boosted: bool,
    want_boost: bool,
    max_boosted: usize,
) -> bool {
    if !want_boost {
        if currently_boosted {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
        return false;
    }
    if currently_boosted {
        return true;
    }
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < max_boosted).then_some(n + 1)
        })
        .is_ok()
}

/// Applies worker thread priority changes, returning whether the OS accepted
/// the priority change. Must be called without holding `scheduler.lock()`.
fn apply_worker_thread_priority(boosted: bool) -> bool {
    #[cfg(windows)]
    // SAFETY: pseudo-handle is valid for the current thread.
    unsafe {
        let prio = if boosted {
            windows_sys::Win32::System::Threading::THREAD_PRIORITY_NORMAL
        } else {
            windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL
        };
        windows_sys::Win32::System::Threading::SetThreadPriority(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            prio,
        ) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = boosted;
        true
    }
}

/// RAII guard for one worker's boost token, ensuring a held token is always
/// returned to `counter` on drop (including panics and thread exit), and that
/// the OS thread priority transition is confirmed before releasing a token
/// (preventing > `MAX_BOOSTED_WORKERS` overlapping `NORMAL` workers).
struct WorkerBoostGuard<'a> {
    counter: &'a AtomicUsize,
    boosted: bool,
    idle_demote_failed: bool,
}

impl<'a> WorkerBoostGuard<'a> {
    #[cfg(test)]
    fn new(counter: &'a AtomicUsize) -> Self {
        Self {
            counter,
            boosted: false,
            idle_demote_failed: false,
        }
    }

    /// Creates a guard reflecting whether the worker's initial startup demotion
    /// to `BELOW_NORMAL` succeeded. If initial demotion failed, the worker is
    /// still running at `NORMAL` priority, so reserve a token immediately so
    /// other workers do not silently exceed `MAX_BOOSTED_WORKERS`; the worker
    /// will retry demotion on the next idle/low-queue check.
    fn new_with_initial(counter: &'a AtomicUsize, initial_demoted: bool) -> Self {
        if initial_demoted {
            Self {
                counter,
                boosted: false,
                idle_demote_failed: false,
            }
        } else {
            counter.fetch_add(1, Ordering::AcqRel);
            tracing::warn!(
                "dstorage: initial worker SetThreadPriority(BELOW_NORMAL) failed; holding boost token until demotion succeeds"
            );
            Self {
                counter,
                boosted: true,
                idle_demote_failed: false,
            }
        }
    }

    fn is_boosted(&self) -> bool {
        self.boosted
    }

    /// True when the worker is boosted and has not just failed an idle demotion
    /// attempt (so the idle loop should attempt demotion before parking).
    fn needs_idle_demote(&self) -> bool {
        self.boosted && !self.idle_demote_failed
    }

    /// Resets the idle demotion backoff after parking or running a job so the
    /// worker retries demotion once on the next idle opportunity.
    fn clear_idle_demote_backoff(&mut self) {
        self.idle_demote_failed = false;
    }

    #[cfg(test)]
    fn update_token(&mut self, want: bool, max_boosted: usize) -> bool {
        self.boosted = acquire_or_keep_boost(self.counter, self.boosted, want, max_boosted);
        self.boosted
    }

    /// Updates this worker's boost token and OS thread priority using `set_priority`.
    /// Must be called without holding `scheduler.lock()`:
    /// - Promoting (`false -> true`): reserve token first; on OS failure, immediately
    ///   return the token and stay unboosted.
    /// - Demoting (`true -> false`): demote OS priority FIRST; release the token ONLY
    ///   after OS demotion succeeds so > `max_boosted` `NORMAL` workers never overlap.
    fn apply_with(
        &mut self,
        want: bool,
        max_boosted: usize,
        mut set_priority: impl FnMut(bool) -> bool,
    ) -> bool {
        if want == self.boosted {
            if !want {
                self.idle_demote_failed = false;
            }
            return self.boosted;
        }
        if want {
            let reserved = self
                .counter
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < max_boosted).then_some(n + 1)
                })
                .is_ok();
            if !reserved {
                return false;
            }
            if set_priority(true) {
                self.boosted = true;
                self.idle_demote_failed = false;
            } else {
                self.counter.fetch_sub(1, Ordering::AcqRel);
                tracing::warn!("dstorage: SetThreadPriority(NORMAL) failed; released boost token");
            }
        } else if set_priority(false) {
            self.boosted = false;
            self.idle_demote_failed = false;
            self.counter.fetch_sub(1, Ordering::AcqRel);
        } else {
            self.idle_demote_failed = true;
            tracing::warn!(
                "dstorage: SetThreadPriority(BELOW_NORMAL) failed; retaining boost token until demotion succeeds"
            );
        }
        self.boosted
    }

    /// Updates this worker's boost token and OS thread priority. Must be
    /// called without holding `scheduler.lock()`.
    fn apply(&mut self, want: bool, max_boosted: usize) {
        self.apply_with(want, max_boosted, apply_worker_thread_priority);
    }
}

impl Drop for WorkerBoostGuard<'_> {
    fn drop(&mut self) {
        if self.boosted {
            self.counter.fetch_sub(1, Ordering::AcqRel);
            self.boosted = false;
        }
    }
}

/// A worker: runs the next read of the most deserving queue.
fn work(scheduler: &'static Scheduler) {
    let initial_demoted = apply_worker_thread_priority(false);
    let mut boost = WorkerBoostGuard::new_with_initial(&BOOSTED_WORKERS, initial_demoted);
    let mut lanes = scheduler.lock();
    loop {
        let Some(mut job) = lanes.start() else {
            if boost.needs_idle_demote() {
                // Drop the scheduler lock before releasing the boost token and
                // invoking Win32 priority syscalls, then re-lock and re-check
                // so no wakeup is missed.
                drop(lanes);
                boost.apply(false, MAX_BOOSTED_WORKERS);
                lanes = scheduler.lock();
                continue;
            }
            if boost.is_boosted() {
                // Idle demotion failed: park with a bounded timeout instead of
                // spinning 100% CPU, then retry demotion on wakeup or timeout.
                let (guard, _) = scheduler
                    .work
                    .wait_timeout(lanes, std::time::Duration::from_millis(250))
                    .unwrap_or_else(|e| e.into_inner());
                lanes = guard;
                boost.clear_idle_demote_backoff();
            } else {
                lanes = scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner());
            }
            continue;
        };
        let pending: usize = lanes.lanes.values().map(|l| l.reads.len()).sum();
        drop(lanes);
        let want_boost = next_worker_boost(boost.is_boosted(), pending);
        boost.apply(want_boost, MAX_BOOSTED_WORKERS);
        stats::started(job.queued);
        let result = execute(&job.request, job.into.as_ref());
        // Release source staging budget before synchronous mip landing so another
        // queued read can enter staging without waiting on GPU upload scheduling.
        if matches!(job.into, Some(Destination::Buffer(_))) && job.staging > 0 {
            let mut lanes = scheduler.lock();
            lanes.release_staging(&mut job);
            if std::mem::take(&mut lanes.starved) {
                scheduler.work.notify_all();
            }
        }
        // A read into a mip handle's transient buffer: its bytes are in
        // (or failed), and the buffer it completes is detiled and its copy
        // queued here, before the status entry after it is written
        // (`Lanes::finish`): a view the title writes after the status never
        // names a level whose copy is not queued. Its hold on the buffer's
        // memory goes with it.
        if let Some(into) = job.into.take() {
            larp_gpu::mips::landed(into, result.is_ok());
        }
        stats::finished(&job.request, *result.as_ref().unwrap_or(&Served::Failed));
        // Release the file handle before taking the scheduler lock and before
        // `Lanes::finish` publishes status completion.
        job.request.release_file();
        lanes = scheduler.lock();
        lanes.finish(&job, result.map(drop));
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
        scheduler.finished.notify_all();
    }
}

/// Whether a lane's front submitted read precedes its front submitted status
/// barrier, so starting it can advance a barrier the title already submitted.
/// Unsubmitted commands are never inspected, and a read queued after an earlier
/// pending status (`running 10, status 11, queued 12`) is not urgent.
fn front_is_urgent(lane: &Lane) -> bool {
    lane.reads.front().is_some_and(|(rseq, ..)| {
        lane.statuses
            .front()
            .is_some_and(|(sseq, _)| *rseq < *sseq)
    })
}

impl Lanes {
    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes, if the staging buffer
    /// has room for it (or nothing else holds any). With neither an active
    /// staging-blocked leader nor a protected displaced leader, a fitting
    /// submitted-barrier-urgent front may jump ahead of a fitting non-urgent
    /// leader once (cross-class only if it also leads its own class), saving
    /// the displaced leader as `owed` for the next turn. If a leader's front
    /// request exceeds remaining staging, allows up to `MAX_HOL_BYPASS`
    /// smaller front requests from other lanes to bypass, then pauses bypasses
    /// until in-flight staging drains enough for the blocked winner (or
    /// `staged == 0` for oversized requests).
    fn start(&mut self) -> Option<Job> {
        if let Some(blocked) = self.blocked {
            let still_front = self
                .lanes
                .get(&blocked.lane)
                .and_then(|l| l.reads.front())
                .is_some_and(|(seq, ..)| *seq == blocked.seq);
            if !still_front {
                self.blocked = None;
            }
        }
        if let Some((owed_lane, owed_seq)) = self.owed {
            let still_front = self
                .lanes
                .get(&owed_lane)
                .and_then(|l| l.reads.front())
                .is_some_and(|(seq, ..)| *seq == owed_seq);
            if !still_front {
                self.owed = None;
            }
        }

        let clock = self.clock;
        let staged = self.staged;
        let staging = self.staging;
        let key = |l: &Lane, seq: u64| {
            let lane_clock = if l.class == 3 { 0 } else { l.clock };
            (clock[l.class], l.class, lane_clock, seq)
        };
        let fits = |bytes: u64| staged == 0 || staged.saturating_add(bytes) <= staging;

        let (winner_id, winner_seq, winner_staging, winner_class, winner_urgent, debt_active) =
            if let Some(blocked) = self.blocked {
                let lane = self.lanes.get(&blocked.lane)?;
                let (seq, req, _, _) = lane.reads.front()?;
                (
                    blocked.lane,
                    *seq,
                    staging_bytes(req),
                    lane.class,
                    false,
                    true,
                )
            } else if let Some((owed_lane, _)) = self.owed {
                let lane = self.lanes.get(&owed_lane)?;
                let (seq, req, _, _) = lane.reads.front()?;
                (owed_lane, *seq, staging_bytes(req), lane.class, false, true)
            } else {
                let (_, id, seq, bytes, class, urgent) = self
                    .lanes
                    .iter()
                    .filter_map(|(&id, l)| {
                        let (seq, req, _, _) = l.reads.front()?;
                        Some((
                            key(l, *seq),
                            id,
                            *seq,
                            staging_bytes(req),
                            l.class,
                            front_is_urgent(l),
                        ))
                    })
                    .min_by_key(|&(k, ..)| k)?;
                (id, seq, bytes, class, urgent, false)
            };

        let id = if fits(winner_staging) {
            if !debt_active && !winner_urgent {
                let mut class_min: [Option<((u64, u64), u64)>; PRIORITY_CLASSES] =
                    [None; PRIORITY_CLASSES];
                for (&id, l) in &self.lanes {
                    if let Some((seq, ..)) = l.reads.front() {
                        let lane_key = (l.clock, *seq);
                        if class_min[l.class].is_none_or(|(best_key, _)| lane_key < best_key) {
                            class_min[l.class] = Some((lane_key, id));
                        }
                    }
                }
                let urgent_id = self
                    .lanes
                    .iter()
                    .filter_map(|(&id, l)| {
                        if id == winner_id || !front_is_urgent(l) {
                            return None;
                        }
                        let (seq, req, _, _) = l.reads.front()?;
                        if !fits(staging_bytes(req)) {
                            return None;
                        }
                        if l.class != winner_class
                            && !class_min[l.class].is_some_and(|(_, min_id)| min_id == id)
                        {
                            return None;
                        }
                        Some((key(l, *seq), id))
                    })
                    .min_by_key(|&(k, _)| k)
                    .map(|(_, id)| id);
                if let Some(urgent_id) = urgent_id {
                    self.owed = Some((winner_id, winner_seq));
                    urgent_id
                } else {
                    winner_id
                }
            } else {
                if self
                    .blocked
                    .is_some_and(|b| b.lane == winner_id && b.seq == winner_seq)
                {
                    self.blocked = None;
                }
                if self.owed == Some((winner_id, winner_seq)) {
                    self.owed = None;
                }
                winner_id
            }
        } else {
            // Preserve accumulated bypasses if another blocked leader takes
            // over while `staged > 0` so alternating leaders cannot starve.
            let bypasses = self.blocked.map_or(0, |b| b.bypasses);
            if self
                .blocked
                .is_none_or(|b| b.lane != winner_id || b.seq != winner_seq)
            {
                self.blocked = Some(BlockedWinner {
                    lane: winner_id,
                    seq: winner_seq,
                    bypasses,
                });
            }
            if bypasses >= MAX_HOL_BYPASS {
                self.starved = true;
                stats::refused();
                return None;
            }
            let Some(bypass_id) = self
                .lanes
                .iter()
                .filter_map(|(&id, l)| {
                    let (seq, req, _, _) = l.reads.front()?;
                    fits(staging_bytes(req)).then_some((key(l, *seq), id))
                })
                .min_by_key(|&(k, _)| k)
                .map(|(_, id)| id)
            else {
                self.starved = true;
                stats::refused();
                return None;
            };
            if let Some(blocked) = &mut self.blocked {
                blocked.bypasses += 1;
            }
            bypass_id
        };
        let lane = self.lanes.get_mut(&id)?;
        let class = lane.class;
        let (seq, request, queued, into) = lane.reads.pop_front()?;
        let staging = staging_bytes(&request);
        lane.running.insert(seq, request.address_destination());
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            into,
            staging,
            queued,
        })
    }

    fn release_staging(&mut self, job: &mut Job) {
        self.staged -= std::mem::take(&mut job.staging);
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            if let Some(dest) = lane.running.remove(&job.seq) { self.destinations.remove(dest); }
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers (on the title's
    /// Submit, or because the queue fills).
    fn submit(&mut self, id: u64) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        let now = Stamp::now();
        for command in lane.unsubmitted.drain(..) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(request, into) => lane.reads.push_back((seq, request, now, into)),
                Command::Status(mut status) => {
                    status.submitted = now;
                    lane.statuses.push_back((seq, status));
                }
            }
        }
        lane.flush();
        stats::depth(self.lanes.values().map(|l| l.reads.len()).sum());
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            class: priority.clamp(-1, 2).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            running: BTreeMap::new(),
            failures: BTreeMap::new(),
            closed: false,
        }
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some(&(seq, _)) = self.statuses.front() {
            let waiting = self.reads.front().map(|r| r.0);
            if waiting.into_iter().chain(self.running.first_key_value().map(|r| *r.0)).any(|s| s < seq) {
                return;
            }
            let Some((_, status)) = self.statuses.pop_front() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
            stats::status_written(status.submitted);
        }
    }
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Plain file reads have a bounce buffer too;
/// zlib before BCPack also holds the inflated source alongside the input.
fn staging_bytes(request: &Request) -> u64 {
    let file = request.options & MEMORY_SOURCE == 0;
    let two_stages = request.options & ZLIB != 0 && request.options & BCPACK != 0;
    u64::from(file) * u64::from(request.source_size)
        + u64::from(two_stages) * u64::from(request.intermediate_size)
}

/// Notifies `larp_gpu::mips` that an unrun read's transient mip buffer failed
/// so its buffer and open mip-change counter are released. Must be called
/// without holding the scheduler lock.
fn drop_unrun(command: Command) {
    if let Command::Read(_, Some(into)) = command {
        larp_gpu::mips::landed(into, false);
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut dropped = Vec::new();
    let mut dropped_requests = Vec::new();
    let mut lanes = scheduler.lock();
    let Lanes { lanes: queues, destinations, .. } = &mut *lanes;
    let Some(lane) = queues.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    for command in lane.unsubmitted.drain(..) {
        if let Command::Read(r, into) = command {
            destinations.remove(r.address_destination());
            dropped_requests.push(r);
            if let Some(into) = into {
                dropped.push(into);
            }
        }
    }
    for (_, r, _, into) in lane.reads.drain(..) {
        destinations.remove(r.address_destination());
        dropped_requests.push(r);
        if let Some(into) = into {
            dropped.push(into);
        }
    }
    lane.statuses.clear(); // releases their arrays
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
    drop(lanes);
    drop(dropped_requests);
    for into in dropped {
        larp_gpu::mips::landed(into, false);
    }
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers (such a request fails, [`execute`]).
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    _page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

impl Request {
    /// The range of title memory the read writes, if it names it by address
    /// (not with `PAGE_DESTINATION`).
    fn address_destination(&self) -> Option<(usize, usize)> {
        (self.options & PAGE_DESTINATION == 0).then_some((self.destination as usize, self.destination_size as usize))
    }

    /// Our file object for a file-backed request (`None` for memory sources,
    /// unsupported options that never dereference `source`, or null).
    fn file_source(&self) -> Option<*mut Instance<File>> {
        (self.options & !(ZLIB | BCPACK) == 0 && !self.source.is_null())
            .then(|| self.source.cast_mut().cast())
    }
}

/// A queued read request, holding a reference on its file source (if any) so
/// releasing an `IDStorageFile` after enqueueing cannot free it while the
/// request is still queued or running.
struct QueuedRequest {
    request: Request,
}

impl QueuedRequest {
    fn new(request: Request) -> Self {
        if let Some(file) = request.file_source() {
            add_ref_instance(file);
        }
        Self { request }
    }

    /// Releases the held file reference early (outside the scheduler lock and
    /// before status completion is published).
    fn release_file(&mut self) {
        if let Some(file) = self.request.file_source() {
            self.request.source = std::ptr::null();
            release(file);
        }
    }
}

impl Drop for QueuedRequest {
    fn drop(&mut self) {
        self.release_file();
    }
}

impl std::ops::Deref for QueuedRequest {
    type Target = Request;

    fn deref(&self) -> &Request {
        &self.request
    }
}

/// Whether a read the layer serves, enqueued and not finished or dropped,
/// writes title memory in `[at, at + len)` by address: the streaming
/// allocator's question before it hands a released block out again
/// (`larp_gpu::pager` `install`).
pub fn destination_in_flight(at: usize, len: usize) -> bool {
    let Some(scheduler) = scheduler() else {
        return false;
    };
    scheduler.lock().destinations.meets(at, len)
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
/// The destination is physical pages: the title's streaming pager's pool
/// named its pages so, and it does not run (`larp_gpu::pager`), so every
/// read names its destination by address. A request with it fails, said
/// once ([`execute`]).
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

enum Command {
    /// A read, with where its address destination lies, asked at its
    /// enqueue (`larp_gpu::mips::destination`; none for page
    /// destinations): from then on the request names that memory, and one
    /// in a mip handle's transient buffer holds the buffer's memory until
    /// the request has run (`larp_gpu::mips::landed`) or is dropped
    /// unrun (a queue closed).
    Read(QueuedRequest, Option<Destination>),
    Status(Status),
}


/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// When the title submitted it.
    submitted: Stamp,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let into = request
        .address_destination()
        .map(|(at, len)| larp_gpu::mips::destination(at, len));
    queue(this, Command::Read(QueuedRequest::new(request), into));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    queue(
        this,
        Command::Status(Status {
            array,
            index,
            submitted: Stamp::now(),
        }),
    );
}

/// Adds a command to the queue; blocks while the queue is full. A queue's
/// requests start at the title's Submit and not before.
///
/// The title fills a batch of up to 4,095 requests into a queue of 4,159
/// (`g_xmem_stream_batch_request_limit` 4095, set by sub_1428CB7D0; the
/// queue line in the log says its capacity) and only at its own Submit
/// (`xmem_pager_submit_vfn` 0x1400E88F0) makes their destinations: first
/// `xmem_pager_flush` 0x140F2C470 maps the batch's pages in its CPU window
/// (`XMemMapPhysicalPagesScatter`) and its GPU window (the page-mapping
/// copies) and writes each mapped page's physical frame into
/// `g_xmem_pager_page_frames` (`xmem_pager_set_page_frame` 0x1455AA6A0,
/// called only there), the array a page-destination request names; then
/// it enqueues the status entry and submits. A request started before
/// that reads the page array of the last mapping of those pages (no code
/// clears an entry when a page is unmapped: `xmem_pager_take_page_frame`
/// 0x14221BA60 leaves it) or zeros (`filled`), and an address destination
/// in the CPU window is written before its pages are mapped there: the
/// bytes go to the pages of the range's previous owner, and the pages the
/// title's resource gets keep what they held. The title sees the request
/// complete all the same and places the resource.
///
/// A queue submits on its own only when it is full and the title could
/// otherwise wait for room forever (never with the title's batches, which
/// fit).
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        drop_unrun(command);
        return;
    };
    let mut lanes = scheduler.lock();
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            drop(lanes);
            drop_unrun(command);
            return; // closed: dropped (a status releases its array; mip reads land failed)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        // Full with commands the title has not submitted: nothing would
        // ever make room. They go now.
        if !lane.unsubmitted.is_empty() {
            lanes.submit(id);
            scheduler.work.notify_all();
            continue;
        }
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    let Lanes { lanes: queues, destinations, .. } = &mut *lanes;
    let Some(lane) = queues.get_mut(&id) else {
        drop(lanes);
        drop_unrun(command);
        return;
    };
    if let Command::Read(r, _) = &command { destinations.add(r.address_destination()); }
    lane.unsubmitted.push(command);
}

extern "system" fn submit(this: QueueRef) {
    let _zone = larp_tracy::zone!("dstorage: the title submits");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::trace!(commands = pending, "dstorage: submit");
    lanes.submit(id);
    scheduler.work.notify_all();
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// A short actionable hint for common source-data failures.
fn failure_hint(hr: HRESULT) -> Option<&'static str> {
    match hr {
        INVALID_DATA => Some(
            "the compressed source was rejected as invalid; if this repeats for one title, verify its game files",
        ),
        END_OF_FILE => Some(
            "the requested range extends past the source length; check the request offset and file size",
        ),
        _ => None,
    }
}

/// Says why a request failed; its result.
fn fail(request: &Request, hr: HRESULT, why: &str) -> HRESULT {
    tracing::warn!(
        options = format_args!("{:#x}", request.options),
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        intermediate_size = request.intermediate_size,
        tag = request.tag,
        name = text(request.name),
        hr = format_args!("{:#010x}", hr as u32),
        hint = ?failure_hint(hr),
        "dstorage: request failed: {why}"
    );
    hr
}

/// Reads, inflates and/or unpacks, and writes one request; how it was
/// served.
fn execute(request: &Request, into: Option<&Destination>) -> Result<Served, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: request", "{} B", request.destination_size);
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| fail(request, hr, why);
    if options & PAGE_DESTINATION != 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                options = format_args!("{options:#x}"),
                destination_size = request.destination_size,
                name = text(request.name),
                "dstorage: requests that name their destination by physical pages are not supported: they fail \
                 with their destinations unwritten"
            );
        });
        return Err(E_NOTIMPL);
    }
    if options & !(ZLIB | BCPACK | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        if !matches!(into, Some(Destination::Title | Destination::Buffer(_))) {
            return Err(fail(E_INVALIDARG, "copying"));
        }
        // A mip hold pins private, unguarded memory until landed(). A failed
        // read may write a prefix, but landed(false) discards the entire
        // buffer. Keep range validation and the exact-read retries.
        if options & MEMORY_SOURCE == 0 && matches!(into, Some(Destination::Buffer(_))) {
            check_file_range(request).map_err(|hr| fail(hr, "reading the plain source"))?;
            return stats::timed(Phase::Write, || {
                into_destination(request, into, size, |out| {
                    if !out.is_empty() {
                        read_into(request, out)?;
                    }
                    Ok(size)
                })
            })
            .map(|()| Served::Plain)
            .map_err(|hr| fail(hr, "copying"));
        }
        // A file read into a title address is the kernel's write, and the
        // kernel does not fault into the GPU side's guard: a block guarded
        // again between `kernel_write_begins` and the read (the guard over all
        // the views of a page protects other views from other threads) made
        // the read fail with ERROR_INVALID_USER_BUFFER, and the title stops
        // at the failed request (runs amd-C and amd-C2, seconds after the
        // world's first frame). It is read beside and copied in: our copy
        // faults into the guard like the title's own writes.
        // Opening title pages before file I/O leaves them exposed throughout
        // the disk wait, and reports a write even if no bytes could be read.
        let bytes = if options & MEMORY_SOURCE == 0 {
            Some(read_file_bytes(request).map_err(|hr| fail(hr, "reading the plain source"))?)
        } else { None };
        return stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                if let Some(data) = &bytes { out.copy_from_slice(data); }
                else { read_into(request, out)?; }
                Ok(size)
            })
        })
        .map(|()| Served::Plain)
        .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    // The store: a BCPack request from a file it holds is written from
    // there, through the same destination path as a decode.
    let wanted = store::wanted(request, file_id(request));
    let stored = wanted.as_ref().and_then(|w| stats::timed(Phase::Store, || w.get()));
    if let (Some(wanted), Some(stored)) = (&wanted, stored) {
        let bytes = stored.bytes();
        if store::check() {
            let mut decoded = vec![0; size];
            let n = unpacked_source(request, bc)
                .and_then(|source| unpack(request, bc, tables, &source, &mut decoded))
                .ok();
            wanted.checked(request, bytes, n.map(|n| &decoded[..n]));
        }
        let n = bytes.len().min(size);
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                out[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            })
        })?;
        return Ok(Served::Stored);
    }
    let source = unpacked_source(request, bc)?;
    let mut kept = None;
    stats::timed(Phase::Write, || {
        into_destination(request, into, size, |out| {
            let n = unpack(request, bc, tables, &source, out)?;
            if let Some(wanted) = &wanted {
                kept = stats::timed(Phase::Store, || wanted.keep(&out[..n]));
            }
            Ok(n)
        })
    })?;
    if let (Some(wanted), Some(kept)) = (wanted, kept) {
        wanted.put(kept);
    }
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(Served::Decoded)
}

/// The store's name for a request's file (none for a memory source).
fn file_id(request: &Request) -> Option<&store::FileId> {
    if request.options & MEMORY_SOURCE != 0 {
        return None;
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .id
        .as_ref()
}

fn alloc_zeroed(size: usize) -> Result<Vec<u8>, HRESULT> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(size).map_err(|_| E_OUTOFMEMORY)?;
    buf.resize(size, 0);
    Ok(buf)
}

fn checked_read_offset(base: u64, done: usize) -> Result<u64, HRESULT> {
    base.checked_add(done as u64).ok_or(E_INVALIDARG)
}

/// A compressed request's source as the last stage takes it: read, and
/// with zlib before BCPack (the console's order) inflated.
fn unpacked_source(request: &Request, bc: u8) -> Result<Cow<'static, [u8]>, HRESULT> {
    let source = read_source(request).map_err(|hr| fail(request, hr, "reading the source"))?;
    if bc != 0 && request.options & ZLIB != 0 {
        let mut packed = alloc_zeroed(request.intermediate_size as usize)
            .map_err(|hr| fail(request, hr, "allocating intermediate buffer"))?;
        let n = inflate(&source, &mut packed).map_err(|why| fail(request, INVALID_DATA, &why))?;
        packed.truncate(n);
        return Ok(Cow::Owned(packed));
    }
    Ok(source)
}

/// The last stage into `out` (the destination's size): BCPack with
/// `tables`, else zlib. Returns the bytes it produced.
fn unpack(request: &Request, bc: u8, tables: Option<&Tables>, source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    match tables {
        Some(tables) => stats::timed(Phase::Unpack, || bcpack::decode(bc, source, out, tables))
            .map(|()| out.len())
            .map_err(|e| fail(request, INVALID_DATA, &e.to_string())),
        None => inflate(source, out).map_err(|why| fail(request, INVALID_DATA, &why)),
    }
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, String> {
    let _zone = larp_tracy::zone!("dstorage: inflate");
    stats::timed(Phase::Inflate, || inflate_into(source, out))
}

fn inflate_into(source: &[u8], out: &mut [u8]) -> Result<usize, String> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream or
        // trailer-only step from an insufficient buffer when `avail_out == 0`,
        // so pass a 1-byte scratch destination whenever `out_pos == out_len`
        // and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            let dest = if out_pos < out_len {
                &mut out[out_pos..]
            } else {
                &mut scratch[..]
            };
            match state.decompress(&source[in_pos..], dest, zlib_rs::InflateFlush::NoFlush) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_out > out_len {
                        break Ok(zlib_rs::Status::Ok);
                    }
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let final_in = state.total_in() as usize;
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            Ok(zlib_rs::Status::StreamEnd) => Err(format!(
                "zlib: output overflow (in {final_in}/{}, out {written}/{out_len})",
                source.len()
            )),
            other => {
                tracing::debug!(
                    ?other,
                    in_pos = final_in,
                    source_len = source.len(),
                    written,
                    out_len,
                    "dstorage: zlib stream"
                );
                Err(format!(
                    "zlib: {other:?} (in {final_in}/{}, out {written}/{out_len})",
                    source.len()
                ))
            }
        }
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why}");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::trace!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables larp ships with.
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// Reject past-EOF and overflowing ranges before writing mip memory or
/// allocating scratch (a title ask can be `u32::MAX`, 4 GiB).
fn check_file_range(request: &Request) -> Result<(), HRESULT> {
    if request.source_size == 0 {
        return Ok(());
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    let state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    state.check_range_with(request.offset, request.source_size, |f| f.metadata().map(|m| m.len()))
}

/// Reads `request.source`'s file for `source_size` bytes at `offset`.
fn read_file_bytes(request: &Request) -> Result<Vec<u8>, HRESULT> {
    check_file_range(request)?;
    let size = request.source_size as usize;
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut bytes = alloc_zeroed(size)?;
    read_into(request, &mut bytes)?;
    Ok(bytes)
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source(request: &Request) -> Result<Cow<'static, [u8]>, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read the source");
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Cow::Borrowed(bytes));
    }
    Ok(Cow::Owned(read_file_bytes(request)?))
}

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read");
    stats::timed(Phase::Read, || read_from(request, out))
}

const ERROR_NO_SYSTEM_RESOURCES: i32 = 1450;
const READ_RETRY_MAX: u32 = 2;
const READ_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(2);

/// Reads `out` from `base_offset` using `read_at`, retrying up to
/// [`READ_RETRY_MAX`] times on transient Win32 `ERROR_NO_SYSTEM_RESOURCES`
/// (`1450`) with a short sleep and resuming at `base_offset + done`.
fn read_all_with_retry<F>(
    base_offset: u64,
    out: &mut [u8],
    mut read_at: F,
    mut sleep: impl FnMut(std::time::Duration),
) -> Result<(), HRESULT>
where
    F: FnMut(&mut [u8], u64) -> std::io::Result<usize>,
{
    let mut done = 0;
    let mut retries = 0;
    while done < out.len() {
        let offset = checked_read_offset(base_offset, done)?;
        match read_at(&mut out[done..], offset) {
            Ok(0) => return Err(END_OF_FILE),
            Ok(n) => {
                done += n;
                retries = 0;
            }
            Err(error) if error.raw_os_error() == Some(ERROR_NO_SYSTEM_RESOURCES) && retries < READ_RETRY_MAX => {
                retries += 1;
                sleep(READ_RETRY_DELAY);
            }
            Err(error) => return Err(from_win32(&error)),
        }
    }
    Ok(())
}

#[derive(Debug)]
enum DirectReadError {
    /// Clean EOF reached before filling `out` (NOT counted as a direct-read error).
    Eof,
    /// Arithmetic overflow computing aligned offset/length.
    Overflow,
    /// Cancelled before completion.
    Cancelled,
    /// Non-EOF I/O error (triggers exact-range cached fallback and increments error counter).
    Io(std::io::Error),
}

fn checked_round_up(len: usize, align: usize) -> Option<usize> {
    debug_assert!(align > 0 && align.is_power_of_two());
    let mask = align - 1;
    len.checked_add(mask).map(|v| v & !mask)
}

/// Reads `[base_offset, base_offset + out.len())` via aligned direct I/O using
/// `scratch` (`scratch.len()` must be a non-zero multiple of `align`):
/// - Rounds offset down to `align` and checked-rounds length up including lead.
/// - Guards all `u64` / `usize` arithmetic against overflow.
/// - Splits at `scratch.len()`, copies ONLY completed requested bytes, and
///   preserves short last-sector and EOF semantics (EOF is not an I/O error).
fn read_direct_range<F, C>(
    base_offset: u64,
    out: &mut [u8],
    align: usize,
    scratch: &mut [u8],
    mut read_aligned: F,
    mut is_cancelled: C,
) -> Result<(), DirectReadError>
where
    F: FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    C: FnMut() -> bool,
{
    if out.is_empty() {
        return Ok(());
    }
    if align == 0 || !align.is_power_of_two() || scratch.is_empty() || !scratch.len().is_multiple_of(align) {
        return Err(DirectReadError::Overflow);
    }
    // Reject any range whose end overflows u64 before issuing I/O.
    base_offset
        .checked_add(out.len() as u64)
        .ok_or(DirectReadError::Overflow)?;

    let align_u64 = align as u64;
    let mut done = 0usize;
    while done < out.len() {
        if is_cancelled() {
            return Err(DirectReadError::Cancelled);
        }
        let cur_offset = base_offset
            .checked_add(done as u64)
            .ok_or(DirectReadError::Overflow)?;
        let aligned_offset = cur_offset & !(align_u64 - 1);
        let lead = (cur_offset - aligned_offset) as usize;
        let max_payload = scratch.len().checked_sub(lead).ok_or(DirectReadError::Overflow)?;
        if max_payload == 0 {
            return Err(DirectReadError::Overflow);
        }
        let want = (out.len() - done).min(max_payload);
        let need = lead.checked_add(want).ok_or(DirectReadError::Overflow)?;
        let aligned_len = checked_round_up(need, align).ok_or(DirectReadError::Overflow)?;
        if aligned_len > scratch.len() {
            return Err(DirectReadError::Overflow);
        }
        aligned_offset
            .checked_add(aligned_len as u64)
            .ok_or(DirectReadError::Overflow)?;

        let got = read_aligned(&mut scratch[..aligned_len], aligned_offset).map_err(DirectReadError::Io)?;
        if got <= lead {
            return Err(DirectReadError::Eof);
        }
        let avail = got - lead;
        let take = avail.min(want);
        out[done..done + take].copy_from_slice(&scratch[lead..lead + take]);
        done += take;
    }
    Ok(())
}

/// Executes a read trying direct unbuffered I/O when `try_direct` is `true`
/// and the handle has not been disabled, falling back to exact-range cached
/// read on any non-EOF I/O error and permanently disabling direct reads on the
/// 8th cumulative non-EOF error.
fn read_with_direct_fallback<FD, FC, C>(
    base_offset: u64,
    out: &mut [u8],
    align: usize,
    scratch: &mut [u8],
    try_direct: bool,
    direct_errors: &AtomicU32,
    direct_disabled: &AtomicBool,
    mut read_direct: FD,
    mut read_cached: FC,
    is_cancelled: C,
) -> Result<(), HRESULT>
where
    FD: FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    FC: FnMut(&mut [u8], u64) -> Result<(), HRESULT>,
    C: FnMut() -> bool,
{
    if try_direct && !direct_disabled.load(Ordering::Acquire) {
        match read_direct_range(base_offset, out, align, scratch, &mut read_direct, is_cancelled) {
            Ok(()) => return Ok(()),
            Err(DirectReadError::Eof) | Err(DirectReadError::Overflow) => return Err(END_OF_FILE),
            Err(DirectReadError::Cancelled) => return Err(OPERATION_ABORTED),
            Err(DirectReadError::Io(error)) => {
                let count = direct_errors.fetch_add(1, Ordering::Relaxed).saturating_add(1);
                if count >= DIRECT_MAX_ERRORS {
                    direct_disabled.store(true, Ordering::Release);
                    if count == DIRECT_MAX_ERRORS {
                        tracing::debug!(
                            %error,
                            errors = count,
                            "dstorage: direct unbuffered reads reached error limit; permanently falling back to cached"
                        );
                    }
                }
                // Retry the exact requested range via the cached handle.
                return read_cached(out, base_offset);
            }
        }
    }
    read_cached(out, base_offset)
}

fn read_cached_from_state(state: &File, offset: u64, out: &mut [u8]) -> Result<(), HRESULT> {
    let reader = state.reader();
    let file = reader.as_ref().unwrap_or(&state.file);
    let read = read_all_with_retry(
        offset,
        out,
        |buf, at| file.seek_read(buf, at),
        std::thread::sleep,
    );
    if let Some(reader) = reader {
        state.readers.lock().unwrap_or_else(|e| e.into_inner()).push(reader);
    }
    read
}

#[cfg(windows)]
fn read_from_state_with<FD>(
    state: &File,
    offset: u64,
    out: &mut [u8],
    try_direct_mode: bool,
    mut read_direct: FD,
) -> Result<(), HRESULT>
where
    FD: FnMut(&std::fs::File, &mut [u8], u64) -> std::io::Result<usize>,
{
    if try_direct_mode
        && let Some(align) = state.direct_align
        && let Some(direct_file) = state.direct_reader()
    {
        if let Ok(mut lease) = DIRECT_SCRATCH_POOL.acquire(DIRECT_SCRATCH_CAP) {
            let result = read_with_direct_fallback(
                offset,
                out,
                align,
                lease.as_mut_slice(),
                true,
                &state.direct_errors,
                &state.direct_disabled,
                |buf, at| read_direct(&direct_file, buf, at),
                |dst, at| read_cached_from_state(state, at, dst),
                || false,
            );
            drop(lease);
            if state.direct_disabled.load(Ordering::Acquire) {
                state.drain_direct_readers();
                drop(direct_file);
            } else {
                state.return_direct_reader(direct_file);
            }
            return result;
        } else {
            state.return_direct_reader(direct_file);
        }
    }
    read_cached_from_state(state, offset, out)
}

fn read_from(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    if out.is_empty() {
        return Ok(());
    }
    // SAFETY: a file object we created; `QueuedRequest` holds a reference on
    // it until the request finishes.
    let state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    #[cfg(windows)]
    {
        read_from_state_with(state, request.offset, out, should_use_direct_reads(), |f, buf, at| {
            f.seek_read(buf, at)
        })
    }
    #[cfg(not(windows))]
    {
        read_cached_from_state(state, request.offset, out)
    }
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so the address is written in place.
/// `into` is where the destination lies, asked at the request's enqueue
/// ([`Command::Read`]). One inside a mip handle's transient buffer
/// (`larp_gpu::mips::read_into`) is the layer's own memory: written
/// there, with nothing announced. One that is a handle, or that runs past
/// such a buffer, is no memory to write: the request fails.
fn into_destination(
    request: &Request,
    into: Option<&Destination>,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: into the destination");
    match into {
        Some(Destination::Title) => {}
        Some(Destination::Buffer(_)) => {
            // SAFETY: the buffer holds the request's `destination_size`
            // bytes, at least `len`, and the request's hold keeps them until
            // it has run.
            let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
            return fill(out).map(drop);
        }
        // (None: a page destination, which `execute` fails before.)
        Some(Destination::Refused) | None => return Err(E_INVALIDARG),
    }
    // Opens the guarded blocks. `fill` writes from user mode (a file read is
    // read beside first, see `execute`), so a block guarded again meanwhile
    // faults into the guard instead of failing the write.
    larp_gpu::kernel_write_begins(request.destination as usize, len);
    // SAFETY: the title's destination holds `destination_size` bytes, at
    // least `len`, and nothing else writes it until completion.
    let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
    let done = fill(out);
    // The GPU side is told the bytes changed once they are in: `fill` reads
    // the file and decodes, and told before it a submission or a texture
    // drain that began meanwhile took the destination half written, with
    // nothing to tell it again. (After a failure too: part may be written.)
    larp_gpu::kernel_wrote(request.destination as usize, len);
    done.map(drop)
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
/// Spare slots follow, as on the factory: a method a newer interface adds
/// logs its offset instead of jumping into whatever lies past the table.
static QUEUE_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),    // 0x28 (2020: fence signal)
    submit as *const (),          // 0x30
    missing::<7> as *const (),    // 0x38 (2020: cancel by tag)
    close as *const (),           // 0x40
    missing::<9> as *const (),    // 0x48 (2020: error event)
    missing::<10> as *const (),   // 0x50 (2020: error record)
    missing::<11> as *const (),   // 0x58 (2020: queue info)
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn invalid_source_errors_include_a_repair_hint() {
        assert!(failure_hint(INVALID_DATA).is_some_and(|hint| {
            hint.contains("compressed source") && hint.contains("verify its game files")
        }));
        assert!(failure_hint(END_OF_FILE).is_some_and(|hint| {
            hint.contains("requested range") && hint.contains("file size")
        }));
        assert_eq!(failure_hint(E_INVALIDARG), None);
    }

    /// The queue's table has spare slots past the 2020 ones, each its own
    /// logging stub, so a newer method never jumps past the table.
    #[test]
    fn the_queue_table_has_room_after_its_last_method() {
        let table = &QUEUE_VTABLE.0;
        assert!(table.len() >= 16, "{} slots", table.len());
        let spares = &table[12..];
        assert!(spares.iter().all(|f| !f.is_null()));
        for (i, f) in spares.iter().enumerate() {
            assert!(!spares[..i].contains(f), "spare slot {} repeats", 12 + i);
        }
    }

    #[test]
    fn the_staging_gate_charges_plain_files_and_the_overlapping_decode_buffers() {
        let base = Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 64 << 20,
            source: std::ptr::null(), offset: 0, source_size: 8 << 20, intermediate_size: 24 << 20,
            tag: 0, name: std::ptr::null(),
        };
        let size = |options| staging_bytes(&Request { options, ..base });
        assert_eq!(size(0) * 4, STAGING);
        assert_eq!(size(MEMORY_SOURCE), 0);
        assert_eq!(size(ZLIB), 8 << 20);
        assert_eq!(size(ZLIB | 2), STAGING);
        assert_eq!(size(MEMORY_SOURCE | ZLIB | 2), 24 << 20);
    }

    /// Workers reading one file at once each read through a handle of
    /// their own, which is kept for the next read.
    #[test]
    fn concurrent_reads_of_a_file_take_handles_of_their_own() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-readers-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let state = File {
            file: std::fs::File::open(&path).unwrap(),
            len: AtomicU64::new(bytes.len() as u64),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            direct_readers: Mutex::new(Vec::new()),
            direct_align: None,
            direct_errors: AtomicU32::new(0),
            direct_disabled: AtomicBool::new(true),
            id: None,
        };
        let (mut a, mut b) = (state.reader().unwrap(), state.reader().unwrap());
        let handles = [state.file.as_raw_handle(), a.as_raw_handle(), b.as_raw_handle()];
        assert!(handles[0] != handles[1] && handles[0] != handles[2] && handles[1] != handles[2]);
        // Each its own file object (a duplicated handle would share one, and
        // its reads would still wait for each other): positions are apart.
        use std::io::Seek;
        a.seek(std::io::SeekFrom::Start(9)).unwrap();
        assert_eq!(b.stream_position().unwrap(), 0);
        state.readers.lock().unwrap().extend([a, b]);

        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
            source: file.cast_const(), offset: 40, source_size: 16, intermediate_size: 0, tag: 0,
            name: std::ptr::null(),
        };
        let mut out = [0u8; 16];
        assert_eq!(read_from(&request, &mut out), Ok(()));
        assert_eq!(out[..], bytes[40..56]);
        let mut past = [0u8; 32];
        assert_eq!(read_from(&request, &mut past), Err(END_OF_FILE));
        // SAFETY: created above and not shared.
        assert_eq!(unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().len(), 2);
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    /// Only a drive known not to seek reads side by side: one that seeks,
    /// or one the host can't tell, keeps reading through its one handle.
    #[test]
    fn only_a_drive_known_not_to_seek_reads_side_by_side() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-seeks-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        for (seeks, side_by_side) in [(Some(false), true), (Some(true), false), (None, false)] {
            let state = File::new(std::fs::File::open(&path).unwrap(), seeks, None);
            assert_eq!(state.reader().is_some(), side_by_side, "{seeks:?}");
            let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
            let request = Request {
                options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
                source: file.cast_const(), offset: 8, source_size: 16, intermediate_size: 0, tag: 0,
                name: std::ptr::null(),
            };
            let mut out = [0u8; 16];
            assert_eq!(read_from(&request, &mut out), Ok(()));
            assert_eq!(out[..], bytes[8..24]);
            // A reopened handle is kept for the next read; none is opened otherwise.
            // SAFETY: created above and not shared.
            let kept = unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().len();
            assert_eq!(kept, usize::from(side_by_side), "{seeks:?}");
            release::<File>(file.cast());
        }

        // The real query, through `open_file`: the file starts the way
        // `File::new` says for whatever this drive answers.
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut raw = std::ptr::null_mut();
        assert_eq!(open_file(std::ptr::null(), wide.as_ptr(), std::ptr::null(), &mut raw), 0);
        // SAFETY: just created and not shared.
        let state = &unsafe { &*raw.cast::<Instance<File>>() }.state;
        assert_eq!(state.no_readers.load(Ordering::Relaxed), seek_penalty(&state.file) != Some(false));
        release::<File>(raw.cast());
        std::fs::remove_file(&path).unwrap();
    }

    /// A file the host refuses to reopen (here: held without sharing)
    /// stops trying and reads through its own handle, to the end and past.
    #[test]
    fn a_file_that_cannot_be_reopened_reads_through_its_own_handle() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("larp-dstorage-unshared-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let state = File {
            file: std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap(),
            len: AtomicU64::new(bytes.len() as u64),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            direct_readers: Mutex::new(Vec::new()),
            direct_align: None,
            direct_errors: AtomicU32::new(0),
            direct_disabled: AtomicBool::new(true),
            id: None,
        };
        assert!(state.reader().is_none());
        assert!(state.no_readers.load(Ordering::Relaxed));

        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = |offset| Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
            source: file.cast_const(), offset, source_size: 16, intermediate_size: 0, tag: 0,
            name: std::ptr::null(),
        };
        for _ in 0..2 {
            let mut out = [0u8; 16];
            assert_eq!(read_from(&request(48), &mut out), Ok(()));
            assert_eq!(out[..], bytes[48..64]);
            assert_eq!(read_from(&request(56), &mut out), Err(END_OF_FILE));
        }
        // SAFETY: created above and not shared.
        assert!(unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().is_empty());
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn read_offset_overflow_and_oom_allocation_fail_cleanly() {
        assert_eq!(checked_read_offset(u64::MAX - 4, 4), Ok(u64::MAX));
        assert_eq!(checked_read_offset(u64::MAX - 4, 5), Err(E_INVALIDARG));
        assert_eq!(checked_read_offset(u64::MAX, 1), Err(E_INVALIDARG));
        assert_eq!(alloc_zeroed(usize::MAX), Err(E_OUTOFMEMORY));
    }

    fn queue_for_test() -> *mut Instance<Queue> {
        let desc = QueueDesc { source_type: 0, capacity: 8, priority: 0, name: std::ptr::null(), unknown: 1 };
        let mut raw = std::ptr::null_mut();
        assert_eq!(create_queue(std::ptr::null(), &desc, std::ptr::null(), &mut raw), S_OK);
        raw.cast()
    }

    #[test]
    fn cancelling_a_queue_leaves_an_overlapping_running_read_protected() {
        let (a, b) = (queue_for_test(), queue_for_test());
        let mut bytes = [0u8; 96];
        let source = [1u8; 32];
        let at = bytes.as_ptr() as usize;
        let r = Request {
            options: MEMORY_SOURCE, destination: bytes.as_mut_ptr().cast(), _page_offset: 0, destination_size: 32,
            source: source.as_ptr().cast(), offset: 0, source_size: 32, intermediate_size: 0, tag: 0, name: std::ptr::null(),
        };
        enqueue_request(a, &r);
        enqueue_request(b, &r);
        enqueue_request(b, &Request { destination: bytes[64..].as_mut_ptr().cast(), ..r });
        assert!(destination_in_flight(at + 64, 32));

        let scheduler = scheduler().unwrap();
        let job = {
            let mut lanes = scheduler.lock();
            // SAFETY: the test holds its newly created queue until `release`.
            let id = unsafe { (*a).state.id };
            lanes.submit(id);
            assert!(lanes.destinations.meets(at, 32));
            let job = lanes.start().expect("the submitted read");
            assert_eq!(job.lane, id);
            job
        };
        close(b);
        assert!(!destination_in_flight(at + 64, 32));
        assert!(destination_in_flight(at + 31, 1));
        scheduler.lock().finish(&job, Err(E_INVALIDARG));
        assert!(!destination_in_flight(at, 32));
        release(a);
        release(b);
    }

    #[test]
    fn dstorage_workers_are_capped_by_installed_memory() {
        assert_eq!(dstorage_workers_for(Some(15), 16), 4);
        assert_eq!(dstorage_workers_for(Some(16), 16), 4);
        assert_eq!(dstorage_workers_for(Some(17), 16), 6);
        assert_eq!(dstorage_workers_for(Some(23), 16), 6);
        assert_eq!(dstorage_workers_for(Some(24), 16), 6);
        assert_eq!(dstorage_workers_for(Some(25), 16), 8);
        assert_eq!(dstorage_workers_for(Some(31), 24), 8);
        assert_eq!(dstorage_workers_for(Some(32), 16), 8);
        assert_eq!(dstorage_workers_for(Some(33), 32), 8);
        assert_eq!(dstorage_workers_for(Some(63), 32), 8);
        assert_eq!(dstorage_workers_for(Some(64), 32), 8);
        assert_eq!(dstorage_workers_for(Some(65), 32), 8);
        assert_eq!(dstorage_workers_for(Some(128), 48), 8);
        assert_eq!(dstorage_workers_for(None, 16), 8);
        assert_eq!(dstorage_workers_for(None, 12), 8);
        assert_eq!(dstorage_workers_for(Some(32), 10), 5);
        assert_eq!(dstorage_workers_for(Some(32), 8), 4);
        assert_eq!(dstorage_workers_for(Some(32), 4), 4);
        assert_eq!(dstorage_workers_for(Some(16), 0), 1);
    }

    #[test]
    fn staging_floor_adapts_to_installed_memory() {
        assert_eq!(staging_floor(Some(8)), 32 << 20);
        assert_eq!(staging_floor(Some(13)), 32 << 20);
        assert_eq!(staging_floor(Some(14)), 64 << 20);
        assert_eq!(staging_floor(Some(15)), 64 << 20);
        assert_eq!(staging_floor(Some(19)), 64 << 20);
        assert_eq!(staging_floor(Some(20)), 128 << 20);
        assert_eq!(staging_floor(Some(31)), 128 << 20);
        assert_eq!(staging_floor(Some(32)), 128 << 20);
        assert_eq!(staging_floor(None), 64 << 20);
    }

    #[test]
    fn burst_boost_threshold_applies_hysteresis() {
        // Below threshold from steady state: stays unboosted.
        assert!(!next_worker_boost(false, 0));
        assert!(!next_worker_boost(false, 1));
        assert!(!next_worker_boost(false, BURST_BOOST_PENDING - 1));
        // At or above threshold: boosts.
        assert!(next_worker_boost(false, BURST_BOOST_PENDING));
        assert!(next_worker_boost(false, BURST_BOOST_PENDING + 8));
        // While boosted with remaining queued reads: holds boost.
        assert!(next_worker_boost(true, BURST_BOOST_PENDING));
        assert!(next_worker_boost(true, BURST_BOOST_PENDING - 1));
        assert!(next_worker_boost(true, 1));
        // Queue drained: drops boost.
        assert!(!next_worker_boost(true, 0));
    }

    #[test]
    fn boost_budget_caps_workers_preserves_hysteresis_and_releases_on_drop() {
        let counter = AtomicUsize::new(0);
        let mut w0 = WorkerBoostGuard::new(&counter);
        let mut w1 = WorkerBoostGuard::new(&counter);
        let mut w2 = WorkerBoostGuard::new(&counter);
        let mut w3 = WorkerBoostGuard::new(&counter);

        // Four workers see a burst (>= BURST_BOOST_PENDING): only MAX_BOOSTED_WORKERS (2) acquire boost.
        let want0 = next_worker_boost(w0.is_boosted(), BURST_BOOST_PENDING);
        let want1 = next_worker_boost(w1.is_boosted(), BURST_BOOST_PENDING);
        let want2 = next_worker_boost(w2.is_boosted(), BURST_BOOST_PENDING);
        let want3 = next_worker_boost(w3.is_boosted(), BURST_BOOST_PENDING);
        assert!(w0.update_token(want0, MAX_BOOSTED_WORKERS));
        assert!(w1.update_token(want1, MAX_BOOSTED_WORKERS));
        assert!(!w2.update_token(want2, MAX_BOOSTED_WORKERS));
        assert!(!w3.update_token(want3, MAX_BOOSTED_WORKERS));
        assert_eq!(counter.load(Ordering::Acquire), MAX_BOOSTED_WORKERS);

        // Hysteresis keeps a boosted worker boosted while pending > 0 without changing the counter.
        let keep0 = next_worker_boost(w0.is_boosted(), 1);
        assert!(keep0);
        assert!(w0.update_token(keep0, MAX_BOOSTED_WORKERS));
        assert_eq!(counter.load(Ordering::Acquire), MAX_BOOSTED_WORKERS);

        // Draining to pending == 0 releases w0's token, letting w2 acquire boost on the next burst.
        let drop0 = next_worker_boost(w0.is_boosted(), 0);
        assert!(!drop0);
        assert!(!w0.update_token(drop0, MAX_BOOSTED_WORKERS));
        assert_eq!(counter.load(Ordering::Acquire), MAX_BOOSTED_WORKERS - 1);
        assert!(w2.update_token(
            next_worker_boost(w2.is_boosted(), BURST_BOOST_PENDING),
            MAX_BOOSTED_WORKERS
        ));
        assert_eq!(counter.load(Ordering::Acquire), MAX_BOOSTED_WORKERS);

        // Dropping a boosted guard (e.g. panic or thread exit) always returns its token.
        drop(w1);
        assert_eq!(counter.load(Ordering::Acquire), MAX_BOOSTED_WORKERS - 1);
        assert!(w3.update_token(
            next_worker_boost(w3.is_boosted(), BURST_BOOST_PENDING),
            MAX_BOOSTED_WORKERS
        ));
        assert_eq!(counter.load(Ordering::Acquire), MAX_BOOSTED_WORKERS);

        drop(w2);
        drop(w3);
        drop(w0);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    #[test]
    fn m1_worker_boost_confirms_os_priority_before_releasing_token() {
        let counter = AtomicUsize::new(0);
        let mut w0 = WorkerBoostGuard::new(&counter);
        let mut w1 = WorkerBoostGuard::new(&counter);
        let mut w2 = WorkerBoostGuard::new(&counter);

        // 1. Promotion failure immediately returns the reserved token and stays unboosted.
        assert!(!w0.apply_with(true, MAX_BOOSTED_WORKERS, |boosted| {
            assert!(boosted);
            assert_eq!(counter.load(Ordering::Acquire), 1, "token must be reserved during promotion syscall");
            false
        }));
        assert!(!w0.is_boosted());
        assert_eq!(counter.load(Ordering::Acquire), 0);

        // 2. Two workers promote cleanly to the cap (2).
        assert!(w0.apply_with(true, MAX_BOOSTED_WORKERS, |b| b));
        assert!(w1.apply_with(true, MAX_BOOSTED_WORKERS, |b| b));
        assert_eq!(counter.load(Ordering::Acquire), 2);

        // 3. Demotion failure retains the token so a 3rd worker CANNOT overlap at NORMAL.
        assert!(w0.apply_with(false, MAX_BOOSTED_WORKERS, |boosted| {
            assert!(!boosted);
            assert_eq!(counter.load(Ordering::Acquire), 2, "token must still be held during demotion syscall");
            false
        }));
        assert!(w0.is_boosted());
        assert_eq!(counter.load(Ordering::Acquire), 2);
        assert!(!w2.apply_with(true, MAX_BOOSTED_WORKERS, |_| panic!("must not promote past cap")));
        assert!(!w2.is_boosted());

        // 4. Successful demotion releases token ONLY AFTER OS demotion returns true,
        //    allowing w2 to promote without overlapping >2 NORMAL workers.
        assert!(!w0.apply_with(false, MAX_BOOSTED_WORKERS, |boosted| {
            assert!(!boosted);
            assert_eq!(counter.load(Ordering::Acquire), 2, "token must remain held until OS demotion confirms");
            true
        }));
        assert!(!w0.is_boosted());
        assert_eq!(counter.load(Ordering::Acquire), 1);
        assert!(w2.apply_with(true, MAX_BOOSTED_WORKERS, |b| b));
        assert_eq!(counter.load(Ordering::Acquire), 2);

        // 5. Initial startup demotion failure accounts for the NORMAL worker until demoted.
        let counter_init = AtomicUsize::new(0);
        let mut init_fail = WorkerBoostGuard::new_with_initial(&counter_init, false);
        assert!(init_fail.is_boosted());
        assert!(init_fail.needs_idle_demote());
        assert_eq!(counter_init.load(Ordering::Acquire), 1);
        assert!(!init_fail.apply_with(false, MAX_BOOSTED_WORKERS, |_| true));
        assert!(!init_fail.needs_idle_demote());
        assert_eq!(counter_init.load(Ordering::Acquire), 0);

        drop(w1);
        drop(w2);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    #[test]
    fn m1_idle_demote_failure_backs_off_without_losing_token_accounting() {
        let counter = AtomicUsize::new(0);
        let mut w = WorkerBoostGuard::new_with_initial(&counter, false);
        assert!(w.is_boosted());
        assert!(w.needs_idle_demote());
        assert_eq!(counter.load(Ordering::Acquire), 1);

        // First idle demotion attempt fails: retains token and stops immediate retry
        // so the idle loop parks on `wait_timeout` instead of spinning 100% CPU.
        assert!(w.apply_with(false, MAX_BOOSTED_WORKERS, |_| false));
        assert!(w.is_boosted());
        assert!(!w.needs_idle_demote());
        assert_eq!(counter.load(Ordering::Acquire), 1);

        // After parking wakes up, backoff clears for one retry; persistent failure
        // re-engages backoff without drifting token accounting.
        w.clear_idle_demote_backoff();
        assert!(w.needs_idle_demote());
        assert!(w.apply_with(false, MAX_BOOSTED_WORKERS, |_| false));
        assert!(w.is_boosted());
        assert!(!w.needs_idle_demote());
        assert_eq!(counter.load(Ordering::Acquire), 1);

        // Once OS demotion later succeeds, token releases cleanly and worker parks unboosted.
        w.clear_idle_demote_backoff();
        assert!(w.needs_idle_demote());
        assert!(!w.apply_with(false, MAX_BOOSTED_WORKERS, |_| true));
        assert!(!w.is_boosted());
        assert!(!w.needs_idle_demote());
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    fn test_lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            destinations: Default::default(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            starved: false,
            blocked: None,
            owed: None,
            clock: [0; PRIORITY_CLASSES],
            now: 0,
            lane_now: [0; PRIORITY_CLASSES],
        }
    }

    fn test_req(source_size: u32, options: u64) -> Request {
        Request {
            options,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: source_size,
            source: std::ptr::null(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    #[test]
    fn submit_keeps_command_capacity_and_global_read_order_across_batches() {
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));
        let mut capacity = None;
        let mut address = None;
        for (batch, id) in [1, 2, 1].into_iter().enumerate() {
            let lane = lanes.lanes.get_mut(&id).unwrap();
            for item in 0..4 {
                let mut request = test_req(16, 0);
                request.tag = (batch * 4 + item) as u64;
                lane.unsubmitted.push(Command::Read(QueuedRequest::new(request), None));
            }
            if id == 1 {
                let held = *capacity.get_or_insert(lane.unsubmitted.capacity());
                let at = *address.get_or_insert(lane.unsubmitted.as_ptr());
                assert_eq!(lane.unsubmitted.capacity(), held);
                assert_eq!(lane.unsubmitted.as_ptr(), at);
            }
            lanes.submit(id);
            let lane = &lanes.lanes[&id];
            assert!(lane.unsubmitted.is_empty());
            if id == 1 {
                assert_eq!(lane.unsubmitted.capacity(), capacity.unwrap());
                assert_eq!(lane.unsubmitted.as_ptr(), address.unwrap());
            }
        }
        assert_eq!(lanes.next_seq, 12);
        let mut reads: Vec<_> = lanes.lanes.values().flat_map(|lane| {
            lane.reads.iter().map(|(seq, request, _, _)| (*seq, request.tag))
        }).collect();
        reads.sort_unstable();
        assert_eq!(reads, (0..12).map(|n| (n, n)).collect::<Vec<_>>());
        lanes.submit(1);
        assert_eq!(lanes.next_seq, 12);
        assert_eq!(lanes.lanes[&1].unsubmitted.capacity(), capacity.unwrap());
    }

    fn status_array_for_test(count: u32) -> Array {
        let mut raw = std::ptr::null_mut();
        assert_eq!(create_status_array(std::ptr::null(), count, std::ptr::null(), std::ptr::null(), &mut raw), S_OK);
        raw.cast()
    }

    fn test_status(array: Array, index: u32) -> Command {
        add_ref_instance(array);
        unsafe { &*array }.state.entries[index as usize].store(E_PENDING, Ordering::Release);
        Command::Status(Status { array, index, submitted: Stamp::now() })
    }

    #[test]
    fn repeated_submit_preserves_status_boundaries_and_releases_status_ownership() {
        let array = status_array_for_test(2);
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        for _ in 0..3 {
            let lane = lanes.lanes.get_mut(&1).unwrap();
            lane.unsubmitted.push(Command::Read(QueuedRequest::new(test_req(16, 0)), None));
            lane.unsubmitted.push(test_status(array, 0));
            lane.unsubmitted.push(Command::Read(QueuedRequest::new(test_req(16, 0)), None));
            lane.unsubmitted.push(test_status(array, 1));
            lanes.submit(1);
            assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 3);
            let first = lanes.start().unwrap();
            let second = lanes.start().unwrap();
            lanes.finish(&second, Err(E_INVALIDARG));
            assert_eq!(status_result(array, 0), E_PENDING);
            assert_eq!(status_result(array, 1), E_PENDING);
            lanes.finish(&first, Ok(()));
            assert_eq!(status_result(array, 0), S_OK);
            assert_eq!(status_result(array, 1), E_INVALIDARG);
            assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
            assert!(lanes.lanes[&1].statuses.is_empty());
            assert!(lanes.lanes[&1].running.is_empty());
        }
        release(array);
    }

    #[test]
    fn closing_unsubmitted_status_releases_ownership_without_completing_it() {
        let queue = queue_for_test();
        let array = status_array_for_test(1);
        enqueue_status(queue, array, 0);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 2);
        close(queue);
        assert_eq!(status_result(array, 0), E_PENDING);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
        release(queue);
        release(array);
    }

    include!("dstorage/submit_bench.rs");

    fn push_read(lanes: &mut Lanes, id: u64, source_size: u32) {
        lanes
            .lanes
            .get_mut(&id)
            .unwrap()
            .unsubmitted
            .push(Command::Read(QueuedRequest::new(test_req(source_size, 0)), None));
        lanes.submit(id);
    }

    #[test]
    fn queue_priority_preserves_all_four_console_classes() {
        let classes = [-1, 0, 1, 2].map(|priority| Lane::new(priority, 8).class);
        assert_eq!(classes, [0, 1, 2, 3]);
        assert_eq!(Lane::new(i8::MIN, 8).class, 0);
        assert_eq!(Lane::new(i8::MAX, 8).class, 3);
    }

    #[test]
    fn realtime_lane_has_its_own_virtual_clock_after_high_starts() {
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(1, 8));
        lanes.lanes.insert(2, Lane::new(1, 8));
        lanes.lanes.insert(3, Lane::new(2, 8));
        push_read(&mut lanes, 1, 1 << 20);
        push_read(&mut lanes, 2, 1 << 20);
        push_read(&mut lanes, 3, 1 << 20);

        // The first high-priority request ties at virtual time zero and starts
        // before real-time. Once high advances its class clock, real-time must
        // win before another high lane; the old three-class clamp merged them.
        let high = lanes.start().expect("high-priority request starts");
        assert_eq!(high.lane, 1);
        lanes.finish(&high, Ok(()));

        let realtime = lanes.start().expect("real-time request starts next");
        assert_eq!(realtime.lane, 3);
        lanes.finish(&realtime, Ok(()));
    }

    #[test]
    fn realtime_lanes_drain_fifo_by_submission_sequence() {
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(2, 8));
        lanes.lanes.insert(2, Lane::new(2, 8));
        // Submit two reads on lane 1 (seq 0, 1) before one read on lane 2 (seq 2).
        // Under WRR lane clocks, finishing seq 0 raised lane 1's lane clock and let
        // newer lane 2 cut ahead of older lane 1; realtime (class 3) must drain FIFO.
        push_read(&mut lanes, 1, 2 << 20);
        push_read(&mut lanes, 1, 2 << 20);
        push_read(&mut lanes, 2, 2 << 20);

        let first = lanes.start().expect("seq 0 starts");
        assert_eq!((first.lane, first.seq), (1, 0));
        lanes.finish(&first, Ok(()));

        let second = lanes.start().expect("seq 1 starts before newer lane 2");
        assert_eq!((second.lane, second.seq), (1, 1));
        lanes.finish(&second, Ok(()));

        let third = lanes.start().expect("seq 2 starts last");
        assert_eq!((third.lane, third.seq), (2, 2));
        lanes.finish(&third, Ok(()));

        // Non-realtime classes (e.g., high = class 2) retain per-lane WRR fairness.
        let mut high = test_lanes(32 << 20);
        high.lanes.insert(1, Lane::new(1, 8));
        high.lanes.insert(2, Lane::new(1, 8));
        push_read(&mut high, 1, 2 << 20);
        push_read(&mut high, 1, 2 << 20);
        push_read(&mut high, 2, 2 << 20);

        let a = high.start().expect("high lane 1 first");
        assert_eq!(a.lane, 1);
        high.finish(&a, Ok(()));
        let b = high.start().expect("high lane 2 gets WRR turn");
        assert_eq!(b.lane, 2);
        high.finish(&b, Ok(()));
    }

    #[test]
    fn start_bypasses_head_of_line_blocking_across_lanes_and_allows_first_large_request() {
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));

        // First large request (> staging) is still allowed when staged == 0.
        push_read(&mut lanes, 1, 20 << 20);
        let mut large = lanes.start().expect("first large request allowed");
        assert_eq!(large.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.release_staging(&mut large);
        assert_eq!(lanes.staged, 0);
        assert_eq!(large.staging, 0);
        lanes.finish(&large, Ok(()));
        assert_eq!(lanes.staged, 0);

        // Hold 10 MiB in flight; high-priority lane 1 wants 12 MiB (doesn't fit),
        // normal-priority lane 2 wants 4 MiB (fits) -> lane 2 starts instead of HoL blocking.
        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB request fits");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 4 << 20);

        let small = lanes.start().expect("smaller lane 2 request bypasses HoL");
        assert_eq!(small.lane, 2);
        assert_eq!(lanes.staged, 14 << 20);
        assert!(!lanes.starved);

        // Now only lane 1's 12 MiB remains and doesn't fit -> starved.
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        lanes.finish(&small, Ok(()));
        assert_eq!(lanes.staged, 0);
        let now_fits = lanes.start().expect("lane 1 fits once staging freed");
        assert_eq!(now_fits.lane, 1);
        lanes.finish(&now_fits, Ok(()));
    }

    #[test]
    fn start_prevents_hol_starvation_under_sustained_small_requests() {
        // 1. Sustained stream of small requests while a holding job keeps staging > 0.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        let mut bypasses = 0usize;
        for _ in 0..(MAX_HOL_BYPASS + 4) {
            if let Some(job) = lanes.start() {
                assert_eq!(job.lane, 2, "only small fitting requests may bypass hold");
                bypasses += 1;
                lanes.finish(&job, Ok(()));
                push_read(&mut lanes, 2, 2 << 20);
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(bypasses, MAX_HOL_BYPASS);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("blocked large winner starts immediately after drain");
        assert_eq!(large.lane, 1);
        assert_eq!(large.staging, 12 << 20);
        lanes.finish(&large, Ok(()));

        // 2. Partial drain where hold finishes while a 6 MiB bypass stays in flight:
        //    subsequent 6 MiB requests cannot keep staged >= 6 MiB forever.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 8 << 20);
        let hold = lanes.start().expect("8 MiB hold starts");
        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 6 << 20);
        push_read(&mut lanes, 2, 6 << 20);

        let mut in_flight = lanes.start().expect("first 6 MiB bypasses hold");
        assert_eq!(in_flight.lane, 2);
        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 6 << 20);

        let mut total_bypasses = 1usize;
        for _ in 0..MAX_HOL_BYPASS {
            push_read(&mut lanes, 2, 6 << 20);
            if let Some(next) = lanes.start() {
                assert_eq!(next.lane, 2);
                total_bypasses += 1;
                lanes.finish(&in_flight, Ok(()));
                in_flight = next;
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(total_bypasses, MAX_HOL_BYPASS);
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&in_flight, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("12 MiB winner starts once remaining bypass drains");
        assert_eq!(large.lane, 1);
        lanes.finish(&large, Ok(()));

        // 3. Oversized winner (> staging) still starts at staged == 0 even with small stream.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        push_read(&mut lanes, 1, 20 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        for _ in 0..MAX_HOL_BYPASS {
            let job = lanes.start().expect("bypass within budget");
            assert_eq!(job.lane, 2);
            lanes.finish(&job, Ok(()));
            push_read(&mut lanes, 2, 2 << 20);
        }
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let oversized = lanes
            .start()
            .expect("oversized request starts when staged == 0");
        assert_eq!(oversized.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.finish(&oversized, Ok(()));

        let resumed = lanes
            .start()
            .expect("small stream resumes once oversized finishes");
        assert_eq!(resumed.lane, 2);
        lanes.finish(&resumed, Ok(()));
    }

    fn push_urgent_read(lanes: &mut Lanes, id: u64, source_size: u32, array: Array, index: u32) {
        let lane = lanes.lanes.get_mut(&id).unwrap();
        lane.unsubmitted
            .push(Command::Read(QueuedRequest::new(test_req(source_size, 0)), None));
        lane.unsubmitted.push(test_status(array, index));
        lanes.submit(id);
    }

    #[test]
    fn bounded_urgency_promotes_once_protects_owed_and_guards_cross_class_siblings() {
        let array = status_array_for_test(4);

        // 1. Same-class urgency promotes ahead of a plain leader once, records
        //    `owed` without charging the displaced leader's clock, and the next
        //    turn dispatches `owed` even when more urgent reads remain.
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));
        push_read(&mut lanes, 1, 1 << 20); // seq 0 (ordinary leader)
        push_urgent_read(&mut lanes, 2, 1 << 20, array, 0); // seq 1, status 2
        push_urgent_read(&mut lanes, 2, 1 << 20, array, 1); // seq 3, status 4

        let first = lanes.start().expect("same-class urgent read promotes");
        assert_eq!(first.lane, 2);
        assert_eq!(first.seq, 1);
        assert_eq!(lanes.owed, Some((1, 0)));
        assert_eq!(lanes.lanes[&1].clock, 0, "displaced leader clock stays unchanged");

        let second = lanes
            .start()
            .expect("protected owed leader runs before second urgent read");
        assert_eq!(second.lane, 1);
        assert_eq!(second.seq, 0);
        assert!(lanes.owed.is_none());

        lanes.finish(&first, Ok(()));
        lanes.finish(&second, Ok(()));
        let third = lanes.start().expect("second urgent read runs after owed");
        assert_eq!(third.lane, 2);
        assert_eq!(third.seq, 3);
        lanes.finish(&third, Ok(()));
        assert_eq!(status_result(array, 0), S_OK);
        assert_eq!(status_result(array, 1), S_OK);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);

        // 2. Cross-class urgency is rejected when the urgent lane is NOT its
        //    own class's `(lane.clock, seq)` minimum, and allowed once it is.
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(-1, 8)); // class 0
        lanes.lanes.insert(2, Lane::new(0, 8)); // class 1 plain sibling
        lanes.lanes.insert(3, Lane::new(0, 8)); // class 1 urgent sibling
        lanes.lanes.insert(4, Lane::new(1, 8)); // class 2 plain

        push_read(&mut lanes, 1, 1 << 20); // seq 0, class 0 ordinary winner
        push_read(&mut lanes, 2, 1 << 20); // seq 1, class 1 min `(0, 1)`
        push_urgent_read(&mut lanes, 3, 1 << 20, array, 2); // seq 2, NOT class 1 min

        let plain_win = lanes
            .start()
            .expect("non-leading cross-class urgent sibling must not promote");
        assert_eq!(plain_win.lane, 1);
        assert!(lanes.owed.is_none());
        lanes.finish(&plain_win, Ok(()));
        while let Some(job) = lanes.start() {
            lanes.finish(&job, Ok(()));
        }

        // 2b. Cross-class urgency IS allowed when the urgent lane leads its own
        //     class by `(lane.clock, seq)` even with a non-leading sibling queued.
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(2, Lane::new(0, 8)); // class 1 plain sibling
        lanes.lanes.insert(3, Lane::new(0, 8)); // class 1 urgent sibling
        lanes.lanes.insert(4, Lane::new(1, 8)); // class 2 plain

        push_read(&mut lanes, 2, 1 << 20);
        let warmup = lanes.start().expect("warmup advances lane 2 clock and class 1 clock");
        assert_eq!(warmup.lane, 2);
        lanes.finish(&warmup, Ok(()));

        push_read(&mut lanes, 2, 1 << 20); // lane 2.clock = 1 MiB
        push_urgent_read(&mut lanes, 3, 1 << 20, array, 2); // lane 3.clock = 0 -> class 1 min
        push_read(&mut lanes, 4, 1 << 20); // class 2 clock = 0 < class 1 clock -> ordinary leader
        let lane4_seq = lanes.lanes[&4].reads.front().unwrap().0;

        let cross_promoted = lanes
            .start()
            .expect("class-leading cross-class urgent lane promotes ahead of class 2");
        assert_eq!(cross_promoted.lane, 3);
        assert_eq!(lanes.owed, Some((4, lane4_seq)));

        push_urgent_read(&mut lanes, 3, 1 << 20, array, 3);
        let owed_class2 = lanes
            .start()
            .expect("owed class 2 leader starts before another cross-class urgent read");
        assert_eq!(owed_class2.lane, 4);
        assert_eq!(owed_class2.seq, lane4_seq);
        assert!(lanes.owed.is_none());

        lanes.finish(&cross_promoted, Ok(()));
        lanes.finish(&owed_class2, Ok(()));
        while let Some(job) = lanes.start() {
            lanes.finish(&job, Ok(()));
        }
        assert_eq!(status_result(array, 2), S_OK);
        assert_eq!(status_result(array, 3), S_OK);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
        release(array);
    }

    #[test]
    fn bounded_urgency_prevents_starvation_and_ignores_post_status_or_unsubmitted_reads() {
        let array = status_array_for_test(2);

        // 1. `running 10, status 11, queued 12` is NOT urgent, and an unsubmitted
        //    status never marks a submitted front read urgent.
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));
        {
            let lane2 = lanes.lanes.get_mut(&2).unwrap();
            lane2
                .unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(16, 0)), None));
            lane2.unsubmitted.push(test_status(array, 0));
            lane2
                .unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(16, 0)), None));
        }
        lanes.submit(2); // read 0, status 1, read 2
        push_read(&mut lanes, 1, 16); // read 3
        lanes
            .lanes
            .get_mut(&1)
            .unwrap()
            .unsubmitted
            .push(test_status(array, 1));
        assert!(
            !front_is_urgent(&lanes.lanes[&1]),
            "unsubmitted status must not make submitted read urgent"
        );
        assert!(front_is_urgent(&lanes.lanes[&2]));

        let running_10 = lanes.start().expect("read before barrier starts");
        assert_eq!(running_10.lane, 2);
        assert_eq!(running_10.seq, 0);
        assert!(
            !front_is_urgent(&lanes.lanes[&2]),
            "read queued after pending status (running 0, status 1, queued 2) must not be urgent"
        );

        let plain = lanes
            .start()
            .expect("plain lane 1 runs without being displaced by post-status read");
        assert_eq!(plain.lane, 1);
        assert!(lanes.owed.is_none());

        lanes.lanes.get_mut(&1).unwrap().unsubmitted.clear();
        lanes.finish(&plain, Ok(()));
        let queued_12 = lanes.start().expect("post-status read starts next");
        assert_eq!(queued_12.lane, 2);
        assert_eq!(queued_12.seq, 2);
        lanes.finish(&queued_12, Ok(()));
        assert_eq!(status_result(array, 0), E_PENDING);
        lanes.finish(&running_10, Ok(()));
        assert_eq!(status_result(array, 0), S_OK);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);

        // 2. Perpetual tiny urgent stream vs large plain front: plain front is
        //    displaced at most once per turn and always makes progress.
        let mut lanes = test_lanes(32 << 20);
        lanes.lanes.insert(1, Lane::new(1, 16)); // class 2 (cost 10), large 2 MiB plain fronts
        lanes.lanes.insert(2, Lane::new(0, 64)); // class 1 (cost 100), perpetual 64 KiB urgent
        for _ in 0..4 {
            push_read(&mut lanes, 1, 2 << 20);
        }
        push_urgent_read(&mut lanes, 2, 64 << 10, array, 0);

        let mut plain_started = 0usize;
        let mut owed_displacements = 0usize;
        let mut was_owed = false;
        for step in 0..40 {
            let job = lanes.start().expect("work available");
            if job.lane == 1 {
                plain_started += 1;
                assert!(lanes.owed.is_none());
                was_owed = false;
            } else {
                assert_eq!(job.lane, 2);
                assert!(
                    !was_owed,
                    "owed plain leader must not be displaced twice in a row (step {step})"
                );
                if lanes.owed.is_some() {
                    owed_displacements += 1;
                    was_owed = true;
                }
            }
            lanes.finish(&job, Ok(()));
            if job.lane == 2 {
                push_urgent_read(&mut lanes, 2, 64 << 10, array, 0);
            }
            if plain_started == 4 {
                break;
            }
        }
        assert_eq!(
            plain_started, 4,
            "large plain lane must complete all fronts under perpetual tiny urgent work"
        );
        assert!(
            owed_displacements >= 1,
            "perpetual tiny urgent stream should exercise bounded owed displacement"
        );
        lanes.lanes.get_mut(&2).unwrap().reads.clear();
        lanes.lanes.get_mut(&2).unwrap().statuses.clear();
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
        release(array);
    }

    #[test]
    fn owed_leader_blocked_by_promoted_read_uses_bounded_hol_bypass_and_oversized_drain() {
        let array = status_array_for_test(2);

        // 1. Formerly fitting owed front (12 MiB) no longer fits after promoted
        //    urgent read (6 MiB) consumes staging (16 MiB cap): enters bounded
        //    MAX_HOL_BYPASS = 4 path, disables urgency while blocked, refuses
        //    the 5th bypass, and dispatches the exact owed front on drain.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8)); // 12 MiB plain
        lanes.lanes.insert(2, Lane::new(0, 8)); // 6 MiB urgent
        lanes.lanes.insert(3, Lane::new(-1, 32)); // 2 MiB urgent bypass stream

        push_read(&mut lanes, 1, 12 << 20); // seq 0
        push_urgent_read(&mut lanes, 2, 6 << 20, array, 0); // seq 1, status 2

        let promoted = lanes.start().expect("6 MiB urgent promotes over 12 MiB plain");
        assert_eq!(promoted.lane, 2);
        assert_eq!(lanes.staged, 6 << 20);
        assert_eq!(lanes.owed, Some((1, 0)));
        assert!(lanes.blocked.is_none());
        assert_eq!(lanes.lanes[&1].clock, 0);

        push_urgent_read(&mut lanes, 3, 2 << 20, array, 1);
        for bypass_num in 1..=MAX_HOL_BYPASS {
            let bypass = lanes.start().expect("fitting bypass within budget");
            assert_eq!(bypass.lane, 3);
            assert_eq!(lanes.owed, Some((1, 0)));
            assert_eq!(lanes.blocked.map(|b| (b.lane, b.seq, b.bypasses)), Some((1, 0, bypass_num)));
            lanes.finish(&bypass, Ok(()));
            push_urgent_read(&mut lanes, 3, 2 << 20, array, 1);
        }

        // 5th bypass must be refused even though lane 3's front is urgent and fits.
        assert!(lanes.start().is_none());
        assert!(lanes.starved);
        assert_eq!(lanes.owed, Some((1, 0)));
        assert_eq!(
            lanes.blocked.map(|b| (b.lane, b.seq, b.bypasses)),
            Some((1, 0, MAX_HOL_BYPASS))
        );

        lanes.finish(&promoted, Ok(()));
        assert_eq!(lanes.staged, 0);
        let owed_job = lanes
            .start()
            .expect("exact owed front starts immediately once staging drains");
        assert_eq!(owed_job.lane, 1);
        assert_eq!(owed_job.seq, 0);
        assert_eq!(owed_job.staging, 12 << 20);
        assert!(lanes.owed.is_none());
        assert!(lanes.blocked.is_none());
        lanes.finish(&owed_job, Ok(()));
        assert_eq!(lanes.staged, 0);
        assert_eq!(status_result(array, 0), S_OK);
        while let Some(job) = lanes.start() {
            lanes.finish(&job, Ok(()));
        }

        // 2. Oversized owed front (20 MiB > 16 MiB staging) promoted past at
        //    staged == 0 still drains through MAX_HOL_BYPASS and admits at staged == 0.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));
        lanes.lanes.insert(3, Lane::new(-1, 32));

        push_read(&mut lanes, 1, 20 << 20); // seq 0 (fits at staged == 0)
        push_urgent_read(&mut lanes, 2, 4 << 20, array, 0); // seq 1, status 2

        let promoted = lanes.start().expect("urgent read promotes at staged == 0");
        assert_eq!(promoted.lane, 2);
        assert_eq!(lanes.owed, Some((1, 0)));

        for _ in 0..MAX_HOL_BYPASS {
            push_read(&mut lanes, 3, 2 << 20);
            let bypass = lanes.start().expect("bypass within budget");
            assert_eq!(bypass.lane, 3);
            lanes.finish(&bypass, Ok(()));
        }
        push_read(&mut lanes, 3, 2 << 20);
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&promoted, Ok(()));
        assert_eq!(lanes.staged, 0);
        let oversized = lanes
            .start()
            .expect("oversized owed front admits at staged == 0");
        assert_eq!(oversized.lane, 1);
        assert_eq!(oversized.seq, 0);
        assert_eq!(lanes.staged, 20 << 20);
        assert!(lanes.owed.is_none());
        assert!(lanes.blocked.is_none());
        lanes.finish(&oversized, Ok(()));
        assert_eq!(lanes.staged, 0);
        while let Some(job) = lanes.start() {
            lanes.finish(&job, Ok(()));
        }
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
        release(array);
    }

    #[test]
    fn closing_owed_or_blocked_lane_clears_debt_and_preserves_status_barriers_across_staging_release()
    {
        let array = status_array_for_test(2);

        // 1. Draining reads on an `owed` lane (as close_lane does) and removing
        //    a lane that is both `owed` and `blocked` clear debt cleanly.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(0, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));
        lanes.lanes.insert(3, Lane::new(0, 8));
        push_read(&mut lanes, 1, 12 << 20);
        push_urgent_read(&mut lanes, 2, 6 << 20, array, 0);
        push_read(&mut lanes, 3, 2 << 20);

        let promoted = lanes.start().unwrap();
        assert_eq!(promoted.lane, 2);
        assert_eq!(lanes.owed, Some((1, 0)));

        lanes.lanes.get_mut(&1).unwrap().reads.clear();
        let after_drain = lanes
            .start()
            .expect("stale owed lane clears and dispatches remaining work");
        assert_eq!(after_drain.lane, 3);
        assert!(lanes.owed.is_none());
        assert!(lanes.blocked.is_none());
        lanes.finish(&promoted, Ok(()));
        lanes.finish(&after_drain, Ok(()));

        // Now create combined `owed` + `blocked` debt on lane 4, then remove lane 4.
        lanes.lanes.insert(4, Lane::new(0, 8));
        push_read(&mut lanes, 4, 12 << 20);
        let lane4_seq = lanes.lanes[&4].reads.front().unwrap().0;
        push_urgent_read(&mut lanes, 2, 6 << 20, array, 0);
        push_read(&mut lanes, 3, 2 << 20);
        push_read(&mut lanes, 3, 2 << 20);

        let promoted2 = lanes.start().unwrap();
        assert_eq!(promoted2.lane, 2);
        assert_eq!(lanes.owed, Some((4, lane4_seq)));
        let bypass = lanes.start().unwrap();
        assert_eq!(bypass.lane, 3);
        assert_eq!(lanes.owed, Some((4, lane4_seq)));
        assert_eq!(lanes.blocked.map(|b| (b.lane, b.seq)), Some((4, lane4_seq)));

        lanes.lanes.remove(&4);
        let after_remove = lanes
            .start()
            .expect("removing owed+blocked lane clears both debts cleanly");
        assert_eq!(after_remove.lane, 3);
        assert!(lanes.owed.is_none());
        assert!(lanes.blocked.is_none());
        lanes.finish(&promoted2, Ok(()));
        lanes.finish(&bypass, Ok(()));
        lanes.finish(&after_remove, Ok(()));
        assert_eq!(lanes.staged, 0);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);

        // 2. Paused landing after `release_staging`, two barriers with out-of-order
        //    failures, and reused status index preserve exact first-failure order,
        //    staging balance, and status array refcounts.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(0, 16));
        {
            let lane = lanes.lanes.get_mut(&1).unwrap();
            lane.unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(4 << 20, 0)), None)); // A
            lane.unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(4 << 20, 0)), None)); // B
            lane.unsubmitted.push(test_status(array, 0)); // barrier 0
            lane.unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(4 << 20, 0)), None)); // C
            lane.unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(4 << 20, 0)), None)); // D
            lane.unsubmitted.push(test_status(array, 1)); // barrier 1
        }
        lanes.submit(1);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 3);

        let mut a = lanes.start().unwrap();
        let b = lanes.start().unwrap();
        let c = lanes.start().unwrap();
        let d = lanes.start().unwrap();
        assert_eq!(lanes.staged, 16 << 20);

        // Release A's staging before landing completes: seq stays in `running`.
        lanes.release_staging(&mut a);
        assert_eq!(a.staging, 0);
        assert_eq!(lanes.staged, 12 << 20);
        assert!(lanes.lanes[&1].running.contains_key(&a.seq));

        // Finish B, D, and C out of order while A is still landing.
        lanes.finish(&b, Err(END_OF_FILE));
        lanes.finish(&d, Err(INVALID_DATA));
        lanes.finish(&c, Err(E_INVALIDARG));
        assert_eq!(lanes.staged, 0);
        assert_eq!(
            status_result(array, 0),
            E_PENDING,
            "barrier 0 must not flush while earlier read is still landing after release_staging"
        );
        assert_eq!(
            status_result(array, 1),
            E_PENDING,
            "barrier 1 must stay pending behind barrier 0"
        );
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 3);

        // Completing A flushes both barriers with each barrier's first failure in queue order.
        lanes.finish(&a, Ok(()));
        assert_eq!(lanes.staged, 0);
        assert_eq!(status_result(array, 0), END_OF_FILE);
        assert_eq!(status_result(array, 1), E_INVALIDARG);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
        assert!(lanes.lanes[&1].running.is_empty());
        assert!(lanes.lanes[&1].statuses.is_empty());
        assert!(lanes.lanes[&1].failures.is_empty());

        // Reuse status index 0 with out-of-order failures: earlier sequence wins.
        {
            let lane = lanes.lanes.get_mut(&1).unwrap();
            lane.unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(1 << 20, 0)), None)); // E
            lane.unsubmitted
                .push(Command::Read(QueuedRequest::new(test_req(1 << 20, 0)), None)); // F
            lane.unsubmitted.push(test_status(array, 0));
        }
        lanes.submit(1);
        let mut e = lanes.start().unwrap();
        let f = lanes.start().unwrap();
        lanes.finish(&f, Err(INVALID_DATA));
        lanes.release_staging(&mut e);
        assert_eq!(status_result(array, 0), E_PENDING);
        lanes.finish(&e, Err(E_OUTOFMEMORY));
        assert_eq!(lanes.staged, 0);
        assert_eq!(status_result(array, 0), E_OUTOFMEMORY);
        assert_eq!(unsafe { &*array }.refs.load(Ordering::Acquire), 1);
        release(array);
    }

    /// One at a time for the tests that hand out a mip buffer. They ask
    /// `larp_gpu::mips` what lies at their buffer's address after it is
    /// freed, and that table is the process's: run together, one test's new
    /// buffer can be given the address another's has just left, which then
    /// reads as a buffer where the test expects the title's own memory.
    fn mip_buffers() -> std::sync::MutexGuard<'static, ()> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mip_handle_with_buffer(len: u64) -> (u64, *mut u8) {
        let handle = larp_gpu::mips::hand_out(&larp_gpu::mips::Range {
            kind: larp_gpu::mips::Kind::Whole,
            texinfo: 0x1000,
            class: 0,
            desc: [0; 14],
            first: 0,
            size: len,
            cpu_read: true,
            shifted: false,
            content: None,
        });
        let ptr = larp_gpu::mips::read_into(handle, 0, len);
        larp_gpu::mips::issued(handle);
        assert!(larp_gpu::mips::reads_pending(handle));
        assert!(matches!(
            larp_gpu::mips::destination(ptr as usize, len as usize),
            Destination::Buffer(_)
        ));
        (handle, ptr)
    }

    #[test]
    fn close_lane_releases_unsubmitted_mip_destinations() {
        let _one = mip_buffers();
        let q = queue_for_test();
        let (handle, ptr) = mip_handle_with_buffer(64);
        let req = Request {
            options: MEMORY_SOURCE,
            destination: ptr.cast(),
            _page_offset: 0,
            destination_size: 64,
            source: std::ptr::null(),
            offset: 0,
            source_size: 64,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);
        close(q);

        assert!(
            !larp_gpu::mips::reads_pending(handle),
            "closing a queue with an unsubmitted mip read must land it failed"
        );
        assert!(
            matches!(larp_gpu::mips::destination(ptr as usize, 64), Destination::Title),
            "transient mip buffer must be removed after unsubmitted read is dropped"
        );
        larp_gpu::mips::release(handle);
        release(q);
    }

    #[test]
    fn close_lane_releases_submitted_unstarted_mip_destinations() {
        let _one = mip_buffers();
        let q = queue_for_test();
        let (handle, ptr) = mip_handle_with_buffer(64);
        let scheduler = scheduler().unwrap();

        // Reserve 1 byte of staging while submitting a read whose staging size
        // equals `lanes.staging`, so workers cannot start it before `close(q)`
        // drains `lane.reads` (without blocking other tests' 0-staging reads).
        let source_size = {
            let mut lanes = scheduler.lock();
            lanes.staged += 1;
            u32::try_from(lanes.staging.max(1)).unwrap_or(u32::MAX)
        };

        let req = Request {
            options: 0,
            destination: ptr.cast(),
            _page_offset: 0,
            destination_size: 64,
            source: std::ptr::null(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);
        {
            let mut lanes = scheduler.lock();
            // SAFETY: test holds `q` until `release(q)`.
            let q_id = unsafe { (*q).state.id };
            lanes.submit(q_id);
            assert_eq!(lanes.lanes[&q_id].reads.len(), 1);
        }

        close(q);
        {
            let mut lanes = scheduler.lock();
            lanes.staged -= 1;
            scheduler.work.notify_all();
        }

        assert!(
            !larp_gpu::mips::reads_pending(handle),
            "closing a queue with a submitted unstarted mip read must land it failed"
        );
        assert!(
            matches!(larp_gpu::mips::destination(ptr as usize, 64), Destination::Title),
            "transient mip buffer must be removed after queued read is dropped"
        );
        larp_gpu::mips::release(handle);
        release(q);
    }

    #[test]
    fn enqueue_on_closed_queue_releases_mip_destination() {
        let _one = mip_buffers();
        let q = queue_for_test();
        close(q);

        let (handle, ptr) = mip_handle_with_buffer(64);
        let req = Request {
            options: MEMORY_SOURCE,
            destination: ptr.cast(),
            _page_offset: 0,
            destination_size: 64,
            source: std::ptr::null(),
            offset: 0,
            source_size: 64,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);

        assert!(
            !larp_gpu::mips::reads_pending(handle),
            "enqueueing onto an already-closed queue must land the mip destination failed"
        );
        assert!(
            matches!(larp_gpu::mips::destination(ptr as usize, 64), Destination::Title),
            "transient mip buffer must be removed when enqueue drops a read on a closed queue"
        );
        larp_gpu::mips::release(handle);
        release(q);
    }

    fn open_file_for_test(path: &std::path::Path) -> *mut Instance<File> {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut raw = std::ptr::null_mut();
        assert_eq!(open_file(std::ptr::null(), wide.as_ptr(), std::ptr::null(), &mut raw), S_OK);
        raw.cast()
    }

    #[test]
    fn file_read_completes_after_title_releases_file_handle() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-file-addref-{}", std::process::id()));
        let expected: Vec<u8> = (0..64u8).map(|b| b.wrapping_mul(3).wrapping_add(7)).collect();
        std::fs::write(&path, &expected).unwrap();

        let file = open_file_for_test(&path);
        // SAFETY: newly created file with refcount 1.
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);

        let q = queue_for_test();
        let array = status_array_for_test(1);
        let mut out = [0u8; 32];
        let req = Request {
            options: 0,
            destination: out.as_mut_ptr().cast(),
            _page_offset: 0,
            destination_size: out.len() as u32,
            source: file.cast(),
            offset: 16,
            source_size: out.len() as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        enqueue_request(q, &req);
        // SAFETY: queue now holds a second reference on `file`.
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 2);

        // Title drops its own reference immediately after enqueueing, before Submit.
        assert_eq!(release::<File>(file), 1);

        enqueue_status(q, array, 0);
        submit(q);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !is_complete(array, 0) {
            assert!(std::time::Instant::now() < deadline, "file read did not complete in time");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        assert_eq!(status_result(array, 0), S_OK);
        assert_eq!(&out[..], &expected[16..48]);
        // `open_file` opens without `FILE_SHARE_DELETE`; immediate removal proves
        // the worker released the last `IDStorageFile` reference and closed its
        // OS handles before publishing status completion.
        std::fs::remove_file(&path).unwrap();

        release(array);
        release(q);
    }

    #[test]
    fn closing_queue_and_closed_enqueue_release_file_reference() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-file-close-{}", std::process::id()));
        std::fs::write(&path, [0x5Au8; 64]).unwrap();
        let file = open_file_for_test(&path);

        let make_req = |options: u64, source_size: u32| Request {
            options,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: source_size,
            source: file.cast(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };

        // 1. Unsubmitted file read dropped by `close(q)` releases its reference.
        let q1 = queue_for_test();
        enqueue_request(q1, &make_req(0, 16));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 2);
        close(q1);
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);
        release(q1);

        // 2. Submitted-but-unstarted file read dropped by `close(q)` releases its reference.
        let q2 = queue_for_test();
        let scheduler = scheduler().unwrap();
        let source_size = {
            let mut lanes = scheduler.lock();
            lanes.staged += 1;
            u32::try_from(lanes.staging.max(1)).unwrap_or(u32::MAX)
        };
        enqueue_request(q2, &make_req(0, source_size));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 2);
        {
            let mut lanes = scheduler.lock();
            // SAFETY: test holds `q2` until `release(q2)`.
            let q_id = unsafe { (*q2).state.id };
            lanes.submit(q_id);
            assert_eq!(lanes.lanes[&q_id].reads.len(), 1);
        }
        close(q2);
        {
            let mut lanes = scheduler.lock();
            lanes.staged -= 1;
            scheduler.work.notify_all();
        }
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);
        release(q2);

        // 3. Enqueueing onto an already-closed queue releases its reference immediately.
        let q3 = queue_for_test();
        close(q3);
        enqueue_request(q3, &make_req(0, 16));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);

        // 4. Memory-source and unsupported-option requests do not touch `file`'s refcount.
        let q4 = queue_for_test();
        enqueue_request(q4, &make_req(MEMORY_SOURCE, 16));
        enqueue_request(q4, &make_req(PAGE_DESTINATION, 16));
        enqueue_request(q4, &make_req(1 << 23, 16));
        assert_eq!(unsafe { &*file }.refs.load(Ordering::Acquire), 1);
        close(q4);
        release(q3);
        release(q4);

        assert_eq!(release::<File>(file), 0);
        std::fs::remove_file(&path).unwrap();
    }

    fn zlib_compress_with_sync_flush_before_finish(data: &[u8]) -> Vec<u8> {
        let mut deflater = zlib_rs::Deflate::new(6, true, 15);
        let mut out = vec![0u8; data.len() + 64];
        let mut in_pos = 0;
        let mut out_pos = 0;
        loop {
            let status = deflater
                .compress(
                    &data[in_pos..],
                    &mut out[out_pos..],
                    zlib_rs::DeflateFlush::SyncFlush,
                )
                .unwrap();
            in_pos = deflater.total_in() as usize;
            out_pos = deflater.total_out() as usize;
            if in_pos == data.len() && status == zlib_rs::Status::Ok {
                break;
            }
        }
        loop {
            let status = deflater
                .compress(&[], &mut out[out_pos..], zlib_rs::DeflateFlush::Finish)
                .unwrap();
            out_pos = deflater.total_out() as usize;
            if status == zlib_rs::Status::StreamEnd {
                break;
            }
        }
        out.truncate(out_pos);
        out
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; data.len() + 64];
        let (written, status) =
            zlib_rs::compress_slice(&mut out, data, zlib_rs::DeflateConfig::default());
        assert_eq!(status, zlib_rs::ReturnCode::Ok);
        written.to_vec()
    }

    #[test]
    fn inflate_into_exact_fill_and_edge_cases() {
        // 1. Standard exact-fill zlib stream.
        let payload: Vec<u8> = (0..4096).map(|i| (i * 31 % 251) as u8).collect();
        let compressed = zlib_compress(&payload);
        let mut out = vec![0u8; payload.len()];
        assert_eq!(inflate_into(&compressed, &mut out), Ok(payload.len()));
        assert_eq!(out, payload);

        // 2. Exact-fill zlib stream that fills `out` before the final trailer step
        //    (SyncFlush after payload, then Finish).
        let split_compressed = zlib_compress_with_sync_flush_before_finish(&payload);
        let mut out_split = vec![0u8; payload.len()];
        assert_eq!(
            inflate_into(&split_compressed, &mut out_split),
            Ok(payload.len())
        );
        assert_eq!(out_split, payload);

        // 3. Empty zlib stream (`out_len == 0`).
        let empty_compressed = zlib_compress(&[]);
        let mut empty_out = [];
        assert_eq!(inflate_into(&empty_compressed, &mut empty_out), Ok(0));

        // 4. Short valid stream (`written < out_len`).
        let mut short_out = vec![0u8; payload.len() + 128];
        assert_eq!(
            inflate_into(&compressed, &mut short_out),
            Ok(payload.len())
        );
        assert_eq!(&short_out[..payload.len()], &payload[..]);

        // 5. Overflowing stream (`written > out_len` -> `INVALID_DATA`).
        let mut small_out = vec![0u8; payload.len() - 1];
        assert!(inflate_into(&compressed, &mut small_out).is_err());

        // 6. Corrupt stream (`INVALID_DATA`).
        let mut corrupt = compressed.clone();
        corrupt[10] ^= 0xff;
        let mut corrupt_out = vec![0u8; payload.len()];
        let err = inflate_into(&corrupt, &mut corrupt_out).unwrap_err();
        assert!(err.starts_with("zlib: "), "unexpected error: {err}");

        // 7. Direct `zlib_rs` behavior check when `avail_out == 0` on the 4-byte trailer step:
        //    passing `&mut []` vs `&mut [0u8; 1]`.
        let mut raw = zlib_rs::Inflate::new(true, 15);
        let mut raw_out = vec![0u8; payload.len()];
        let split_at = compressed.len() - 4;
        let s1 = raw
            .decompress(&compressed[..split_at], &mut raw_out, zlib_rs::InflateFlush::NoFlush)
            .unwrap();
        assert_eq!(s1, zlib_rs::Status::Ok);
        assert_eq!(raw.total_out() as usize, payload.len());
        let mut raw_empty_out = zlib_rs::Inflate::new(true, 15);
        let mut raw_out2 = vec![0u8; payload.len()];
        assert_eq!(
            raw_empty_out
                .decompress(&compressed[..split_at], &mut raw_out2, zlib_rs::InflateFlush::NoFlush)
                .unwrap(),
            zlib_rs::Status::Ok
        );
        let s2_empty = raw_empty_out
            .decompress(&compressed[split_at..], &mut [], zlib_rs::InflateFlush::NoFlush)
            .unwrap();
        assert_eq!(s2_empty, zlib_rs::Status::StreamEnd);

        let mut scratch = [0u8; 1];
        let s2_scratch = raw
            .decompress(&compressed[split_at..], &mut scratch, zlib_rs::InflateFlush::NoFlush)
            .unwrap();
        assert_eq!(s2_scratch, zlib_rs::Status::StreamEnd);
    }

    /// A file read whose range runs past the file's end fails with
    /// `END_OF_FILE` before the request's size is allocated.
    #[test]
    fn a_past_eof_file_read_fails_without_allocating_source_size() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-eof-{}.bin", std::process::id()));
        std::fs::write(&path, b"hello").unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), None, None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = Request {
            options: 0,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: u32::MAX,
            source: file.cast_const(),
            offset: 2,
            source_size: u32::MAX,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        assert_eq!(read_file_bytes(&request), Err(END_OF_FILE));
        assert_eq!(read_source(&request).unwrap_err(), END_OF_FILE);
        // A range that fits is still read, and its bytes still come back.
        let in_range = Request { offset: 1, source_size: 4, ..request };
        assert_eq!(read_file_bytes(&in_range).unwrap(), b"ello");
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn read_all_with_retry_recovers_from_transient_1450_and_fails_after_max() {
        let mut out = [0u8; 6];
        let mut calls = 0;
        let mut sleeps = Vec::new();
        let res = read_all_with_retry(
            10,
            &mut out,
            |buf, offset| {
                calls += 1;
                match calls {
                    1 => {
                        assert_eq!(offset, 10);
                        buf[..2].copy_from_slice(b"ab");
                        Ok(2)
                    }
                    2 | 3 => {
                        assert_eq!(offset, 12);
                        Err(std::io::Error::from_raw_os_error(ERROR_NO_SYSTEM_RESOURCES))
                    }
                    4 => {
                        assert_eq!(offset, 12);
                        buf[..4].copy_from_slice(b"cdef");
                        Ok(4)
                    }
                    _ => unreachable!(),
                }
            },
            |d| sleeps.push(d),
        );
        assert_eq!(res, Ok(()));
        assert_eq!(&out, b"abcdef");
        assert_eq!(sleeps, vec![READ_RETRY_DELAY, READ_RETRY_DELAY]);

        // Exceeding READ_RETRY_MAX fails with the mapped Win32 HRESULT.
        let mut fail_out = [0u8; 4];
        let mut fail_calls = 0;
        let mut fail_sleeps = 0;
        let err = read_all_with_retry(
            0,
            &mut fail_out,
            |_, _| {
                fail_calls += 1;
                Err(std::io::Error::from_raw_os_error(ERROR_NO_SYSTEM_RESOURCES))
            },
            |_| fail_sleeps += 1,
        );
        assert_eq!(fail_calls, READ_RETRY_MAX + 1);
        assert_eq!(fail_sleeps, READ_RETRY_MAX);
        assert_eq!(
            err,
            Err(from_win32(&std::io::Error::from_raw_os_error(ERROR_NO_SYSTEM_RESOURCES)))
        );
    }

    #[test]
    fn plain_file_reads_use_the_mip_hold_directly_and_preserve_zero_tail() {
        use larp_gpu::mips;

        let path = std::env::temp_dir().join(format!("larp-dstorage-mip-{}.bin", std::process::id()));
        std::fs::write(&path, b"hello").unwrap();
        let state = File::new(std::fs::File::open(&path).unwrap(), None, None);
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        for (offset, size, poison, expected, want) in [
            (2, 3, false, Ok(()), *b"llo\0\0\0\0\0"),
            (0, 8, true, Err(END_OF_FILE), [0xa5; 8]),
            (u64::MAX, 3, true, Err(END_OF_FILE), [0xa5; 8]),
            (u64::MAX, 0, true, Ok(()), [0xa5; 8]),
        ] {
            let at = mips::read_into(mips::HANDLE, 0, 8);
            let into = mips::destination(at as usize, 8);
            assert!(matches!(into, Destination::Buffer(_)));
            if poison {
                // SAFETY: our hold covers all eight bytes with no other writer.
                unsafe { at.write_bytes(0xa5, 8) };
            }
            let request = Request {
                options: 0,
                destination: at.cast(),
                _page_offset: 0,
                destination_size: 8,
                source: file.cast_const(),
                offset,
                source_size: size,
                intermediate_size: 0,
                tag: 0,
                name: std::ptr::null(),
            };
            let result = execute(&request, Some(&into));
            assert_eq!(result.map(drop), expected);
            // SAFETY: execution finished and the hold remains live.
            let out = unsafe { std::slice::from_raw_parts(at, 8) };
            assert_eq!(out, &want);
            mips::landed(into, expected.is_ok());
        }
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cached_file_len_avoids_metadata_syscalls_on_valid_reads_and_refreshes_on_growth() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-cached-len-{}.bin", std::process::id()));
        std::fs::write(&path, b"hello").unwrap();
        let raw_file = std::fs::File::open(&path).unwrap();
        let id = store::FileId::of("test.bin", &raw_file);
        assert_eq!(id.as_ref().map(store::FileId::size), Some(5));
        let state = File::new(raw_file, Some(true), id);
        assert_eq!(state.len.load(Ordering::Relaxed), 5);

        // In-range reads must never invoke the metadata refresh closure.
        let mut refreshes = 0u32;
        assert_eq!(
            state.check_range_with(0, 5, |_| {
                refreshes += 1;
                Ok(5)
            }),
            Ok(())
        );
        assert_eq!(
            state.check_range_with(2, 3, |_| {
                refreshes += 1;
                Ok(5)
            }),
            Ok(())
        );
        // Zero-length and overflowing ranges also take zero metadata calls.
        assert_eq!(
            state.check_range_with(u64::MAX, 0, |_| {
                refreshes += 1;
                Ok(5)
            }),
            Ok(())
        );
        assert_eq!(
            state.check_range_with(u64::MAX, 4, |_| {
                refreshes += 1;
                Ok(5)
            }),
            Err(END_OF_FILE)
        );
        assert_eq!(refreshes, 0, "valid, empty, and overflowing reads must avoid metadata()");

        // Past-EOF triggers a single cold refresh and returns END_OF_FILE.
        assert_eq!(
            state.check_range_with(4, 4, |f| {
                refreshes += 1;
                f.metadata().map(|m| m.len())
            }),
            Err(END_OF_FILE)
        );
        assert_eq!(refreshes, 1);

        // Growing the backing file succeeds via cold refresh and updates cached len.
        std::fs::write(&path, b"hello world!").unwrap();
        assert_eq!(
            state.check_range_with(6, 6, |f| {
                refreshes += 1;
                f.metadata().map(|m| m.len())
            }),
            Ok(())
        );
        assert_eq!(refreshes, 2);
        assert_eq!(state.len.load(Ordering::Relaxed), 12);

        // Subsequent reads within the refreshed 12-byte length again take zero metadata calls.
        assert_eq!(
            state.check_range_with(0, 12, |_| {
                refreshes += 1;
                Ok(12)
            }),
            Ok(())
        );
        assert_eq!(refreshes, 2);

        drop(state);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn direct_hysteresis_retains_on_exact_boundaries_and_unknown_uses_cached() {
        const MIB: u64 = 1 << 20;
        let h = DirectHysteresis::new();
        assert!(!h.is_active());

        // Exact 2048 MiB retains prior state (false -> false).
        assert!(!h.update(Some(2048 * MIB)));
        // Strictly below 2048 MiB enters direct mode.
        assert!(h.update(Some(2048 * MIB - 1)));
        // Oscillating inside [2048, 3072] including exact equality retains true.
        assert!(h.update(Some(2048 * MIB)));
        assert!(h.update(Some(2500 * MIB)));
        assert!(h.update(Some(3072 * MIB)));
        // Strictly above 3072 MiB exits back to cached.
        assert!(!h.update(Some(3072 * MIB + 1)));
        // Oscillating back down to exact 3072 and 2048 retains false.
        assert!(!h.update(Some(3072 * MIB)));
        assert!(!h.update(Some(2048 * MIB)));
        // Re-enter, then unknown telemetry (`None`) MUST drop back to cached reads.
        assert!(h.update(Some(1024 * MIB)));
        assert!(!h.update(None));
        assert!(!h.is_active());
    }

    #[test]
    fn direct_sector_validation_rejects_unsupported_and_accepts_512_and_4096() {
        assert_eq!(validated_direct_sector(512, 512), Some(DIRECT_ALIGN));
        assert_eq!(validated_direct_sector(512, 4096), Some(DIRECT_ALIGN));
        assert_eq!(validated_direct_sector(4096, 4096), Some(DIRECT_ALIGN));
        assert_eq!(validated_direct_sector(512, 0), Some(DIRECT_ALIGN));
        // Reject zero, non-power-of-two, and sectors exceeding 4096-byte scratch alignment.
        assert_eq!(validated_direct_sector(0, 4096), None);
        assert_eq!(validated_direct_sector(1536, 4096), None);
        assert_eq!(validated_direct_sector(512, 3000), None);
        assert_eq!(validated_direct_sector(8192, 8192), None);
        assert_eq!(validated_direct_sector(512, 8192), None);
    }

    #[test]
    fn direct_read_handles_offsets_0_4095_4096_short_last_sector_eof_overflow_and_cancel() {
        // File length 10_000 bytes (non-multiple of 4096: last sector is short, 1808 bytes).
        let backing: Vec<u8> = (0..10_000usize).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
        let mut scratch = AlignedScratch::new(8192).expect("8 KiB 4K-aligned scratch");
        assert_eq!(scratch.as_mut_slice().as_ptr() as usize % DIRECT_ALIGN, 0);

        let sim_read = |buf: &mut [u8], off: u64| -> std::io::Result<usize> {
            assert_eq!(off % DIRECT_ALIGN as u64, 0, "offset must be 4096-aligned");
            assert_eq!(buf.len() % DIRECT_ALIGN, 0, "length must be 4096-aligned");
            assert_eq!(buf.as_ptr() as usize % DIRECT_ALIGN, 0, "buffer must be 4096-aligned");
            let start = off as usize;
            if start >= backing.len() {
                return Ok(0);
            }
            let n = (backing.len() - start).min(buf.len());
            buf[..n].copy_from_slice(&backing[start..start + n]);
            Ok(n)
        };

        // Test offsets 0, 4095 (lead=4095 crossing sector & scratch boundaries), 4096, and short last sector.
        for &(offset, len) in &[
            (0u64, 1usize),
            (0, 4096),
            (0, 10_000),
            (4095, 1),
            (4095, 2),
            (4095, 5905), // reaches exact short last-sector end (10_000) across multiple scratch chunks
            (4096, 4096),
            (4096, 5904),
            (8192, 1808), // exact short last sector
        ] {
            let mut out = vec![0xEEu8; len];
            read_direct_range(offset, &mut out, DIRECT_ALIGN, scratch.as_mut_slice(), sim_read, || false)
                .expect("direct read must succeed");
            assert_eq!(&out[..], &backing[offset as usize..offset as usize + len]);
        }

        // Reading past EOF returns Eof cleanly (not an I/O error).
        let mut past_eof = vec![0u8; 64];
        assert!(matches!(
            read_direct_range(9980, &mut past_eof, DIRECT_ALIGN, scratch.as_mut_slice(), sim_read, || false),
            Err(DirectReadError::Eof)
        ));
        assert_eq!(&past_eof[..20], &backing[9980..10_000]);

        // Arithmetic overflow rejection (both end overflow and aligned-end overflow near u64::MAX).
        let mut small = [0u8; 16];
        assert!(matches!(
            read_direct_range(u64::MAX - 4, &mut small, DIRECT_ALIGN, scratch.as_mut_slice(), sim_read, || false),
            Err(DirectReadError::Overflow)
        ));
        let mut tiny = [0u8; 4];
        assert!(matches!(
            read_direct_range(u64::MAX - 10, &mut tiny, DIRECT_ALIGN, scratch.as_mut_slice(), sim_read, || false),
            Err(DirectReadError::Overflow)
        ));

        // Cancellation between chunks stops cleanly before reading the second chunk.
        let calls = AtomicUsize::new(0);
        let mut out = vec![0u8; 9000];
        let res = read_direct_range(
            0,
            &mut out,
            DIRECT_ALIGN,
            scratch.as_mut_slice(),
            |buf, off| {
                calls.fetch_add(1, Ordering::Relaxed);
                sim_read(buf, off)
            },
            || calls.load(Ordering::Relaxed) >= 1,
        );
        assert!(matches!(res, Err(DirectReadError::Cancelled)));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn direct_errors_recover_via_cached_and_disable_on_eighth_non_eof_error() {
        let backing: Vec<u8> = (0..8192usize).map(|i| (i & 0xFF) as u8).collect();
        let mut scratch = AlignedScratch::new(4096).expect("4K scratch");
        let errors = AtomicU32::new(0);
        let disabled = AtomicBool::new(false);
        let mut direct_calls = 0usize;
        let mut cached_calls = 0usize;

        // EOF MUST NOT increment error count or disable direct reads.
        let mut eof_out = [0u8; 32];
        let r = read_with_direct_fallback(
            8192,
            &mut eof_out,
            DIRECT_ALIGN,
            scratch.as_mut_slice(),
            true,
            &errors,
            &disabled,
            |_, _| {
                direct_calls += 1;
                Ok(0)
            },
            |_, _| {
                cached_calls += 1;
                Ok(())
            },
            || false,
        );
        assert_eq!(r, Err(END_OF_FILE));
        assert_eq!(errors.load(Ordering::Relaxed), 0);
        assert!(!disabled.load(Ordering::Relaxed));
        assert_eq!(cached_calls, 0);

        // 7 cumulative non-EOF errors: each recovers via cached fallback, handle stays enabled.
        for i in 1..=7u32 {
            let mut out = vec![0u8; 100];
            let res = read_with_direct_fallback(
                4095,
                &mut out,
                DIRECT_ALIGN,
                scratch.as_mut_slice(),
                true,
                &errors,
                &disabled,
                |_, _| {
                    direct_calls += 1;
                    Err(std::io::Error::from_raw_os_error(5))
                },
                |dst, off| {
                    cached_calls += 1;
                    dst.copy_from_slice(&backing[off as usize..off as usize + dst.len()]);
                    Ok(())
                },
                || false,
            );
            assert_eq!(res, Ok(()));
            assert_eq!(out, backing[4095..4195]);
            assert_eq!(errors.load(Ordering::Relaxed), i);
            assert!(!disabled.load(Ordering::Relaxed), "handle must stay enabled after {i} (<8) errors");
        }

        // 8th cumulative non-EOF error: recovers via cached fallback and permanently disables direct reads.
        let mut out = vec![0u8; 100];
        let res = read_with_direct_fallback(
            123,
            &mut out,
            DIRECT_ALIGN,
            scratch.as_mut_slice(),
            true,
            &errors,
            &disabled,
            |_, _| {
                direct_calls += 1;
                Err(std::io::Error::from_raw_os_error(5))
            },
            |dst, off| {
                cached_calls += 1;
                dst.copy_from_slice(&backing[off as usize..off as usize + dst.len()]);
                Ok(())
            },
            || false,
        );
        assert_eq!(res, Ok(()));
        assert_eq!(out, backing[123..223]);
        assert_eq!(errors.load(Ordering::Relaxed), 8);
        assert!(disabled.load(Ordering::Relaxed), "8th non-EOF error must permanently disable direct reads");

        // 9th call goes straight to cached with ZERO direct attempts.
        let prev_direct = direct_calls;
        let mut out9 = vec![0u8; 64];
        let res9 = read_with_direct_fallback(
            0,
            &mut out9,
            DIRECT_ALIGN,
            scratch.as_mut_slice(),
            true,
            &errors,
            &disabled,
            |_, _| {
                direct_calls += 1;
                Ok(4096)
            },
            |dst, off| {
                cached_calls += 1;
                dst.copy_from_slice(&backing[off as usize..off as usize + dst.len()]);
                Ok(())
            },
            || false,
        );
        assert_eq!(res9, Ok(()));
        assert_eq!(direct_calls, prev_direct, "permanently disabled handle must never retry direct I/O");
    }

    #[test]
    fn direct_scratch_pool_frees_idle_only_after_outstanding_io_completes() {
        let pool = DirectScratchPool::new();
        let mut lease = pool.acquire(DIRECT_ALIGN).expect("acquire scratch");
        assert_eq!(lease.as_mut_slice().as_ptr() as usize % DIRECT_ALIGN, 0);
        // While I/O lease is in flight, release_idle_if_quiescent must report busy (false).
        assert!(!pool.release_idle_if_quiescent());
        lease.keep_on_drop = false;
        drop(lease);
        // After outstanding I/O completes, pool is quiescent and drains cleanly.
        assert!(pool.release_idle_if_quiescent());
        assert!(pool.idle.lock().unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn direct_unbuffered_byte_stream_parity_with_cached_and_worker_tiers_preserved() {
        // Verify worker tiers (`dstorage_workers_for` / `memory_cap`) are completely unchanged.
        assert_eq!(dstorage_workers_for(Some(15), 16), 4);
        assert_eq!(dstorage_workers_for(Some(16), 16), 4);
        assert_eq!(dstorage_workers_for(Some(24), 16), 6);
        assert_eq!(dstorage_workers_for(Some(31), 16), 8);
        assert_eq!(dstorage_workers_for(None, 16), 8);

        let path = std::env::temp_dir().join(format!("larp-dstorage-direct-parity-{}.bin", std::process::id()));
        // 13_005 bytes: crosses multiple 4096 sectors + short final sector.
        let payload: Vec<u8> = (0..13_005usize).map(|i| ((i * 131 + 7) & 0xFF) as u8).collect();
        std::fs::write(&path, &payload).unwrap();

        let raw = std::fs::File::open(&path).unwrap();
        let state = File::new(raw, Some(false), None);
        if let Some(align) = state.direct_align
            && let Some(direct_file) = state.direct_reader()
        {
            let mut scratch = AlignedScratch::new(8192).expect("8K aligned scratch");
            for &(off, len) in &[(0u64, 5000usize), (4095, 4097), (4096, 8909), (12_288, 717)] {
                let mut direct_out = vec![0u8; len];
                let mut cached_out = vec![0u8; len];
                read_direct_range(
                    off,
                    &mut direct_out,
                    align,
                    scratch.as_mut_slice(),
                    |buf, at| direct_file.seek_read(buf, at),
                    || false,
                )
                .expect("direct unbuffered read");
                read_cached_from_state(&state, off, &mut cached_out).expect("cached read");
                assert_eq!(direct_out, cached_out, "direct and cached streams must match at offset {off} len {len}");
                assert_eq!(direct_out.as_slice(), &payload[off as usize..off as usize + len]);
            }
            state.return_direct_reader(direct_file);
        }
        drop(state);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn scratch_pool_drains_idle_after_transition_to_inactive_when_last_lease_drops() {
        let mode = DirectHysteresis::new();
        let pool = DirectScratchPool::new();

        // Enter active direct mode and acquire two leases.
        assert!(mode.update(Some(DIRECT_ENTER_FREE_BYTES - 1)));
        let lease1 = pool.acquire_with_mode(DIRECT_ALIGN, &mode).expect("lease 1");
        let lease2 = pool.acquire_with_mode(DIRECT_ALIGN, &mode).expect("lease 2");

        // Dropping lease1 while active parks its scratch buffer in `idle`.
        drop(lease1);
        assert_eq!(pool.idle.lock().unwrap().len(), 1);
        assert_eq!(pool.in_flight.load(Ordering::SeqCst), 1);

        // Transition to inactive while lease2 is still in flight: release_idle_if_quiescent
        // cannot drain yet because in_flight == 1.
        assert!(!mode.update(Some(DIRECT_EXIT_FREE_BYTES + 1)));
        assert!(!pool.release_idle_if_quiescent());
        assert_eq!(pool.idle.lock().unwrap().len(), 1);

        // Dropping the last lease sees remaining == 0 && !mode.is_active() and drains `idle`
        // so zero 1 MiB scratch buffers can strand across deactivation.
        drop(lease2);
        assert_eq!(pool.in_flight.load(Ordering::SeqCst), 0);
        assert!(pool.idle.lock().unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn return_direct_reader_drops_handle_when_disabled_concurrently() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-disable-toctou-{}.bin", std::process::id()));
        std::fs::write(&path, &[0x5Au8; 4096]).unwrap();

        let raw = std::fs::File::open(&path).unwrap();
        let state = File::new(raw, Some(false), None);
        // Simulate a pooled reader plus a second reader currently checked out by a worker.
        let r1 = std::fs::File::open(&path).unwrap();
        let r2 = std::fs::File::open(&path).unwrap();
        state.direct_readers.lock().unwrap().push(r1);

        // Drive `note_direct_error` to the disable threshold: marks disabled BEFORE draining `r1`.
        for _ in 0..DIRECT_MAX_ERRORS {
            state.note_direct_error();
        }
        assert!(state.direct_disabled.load(Ordering::Acquire));
        assert!(state.direct_readers.lock().unwrap().is_empty());

        // Returning the concurrently checked-out handle `r2` must recheck `direct_disabled`
        // and drop `r2` outside the lock without re-inserting it into `direct_readers`.
        state.return_direct_reader(r2);
        assert!(state.direct_readers.lock().unwrap().is_empty());

        drop(state);
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn direct_reader_honors_no_readers_on_seeking_drives() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-seeking-{}.bin", std::process::id()));
        std::fs::write(&path, &[0x3Cu8; 4096]).unwrap();

        let raw = std::fs::File::open(&path).unwrap();
        // `seeks = Some(true)` sets `no_readers = true`; `direct_reader()` must return `None`
        // so seek-penalty drives stay on the single cached handle (matching `reader()`).
        let seeking = File::new(raw, Some(true), None);
        assert!(seeking.no_readers.load(Ordering::Relaxed));
        assert!(seeking.direct_reader().is_none());
        assert!(seeking.reader().is_none());

        drop(seeking);
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn read_from_uses_read_with_direct_fallback_and_disables_after_8_errors() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-read-from-fallback-{}.bin", std::process::id()));
        let payload: Vec<u8> = (0..8192usize).map(|i| ((i * 73 + 11) & 0xFF) as u8).collect();
        std::fs::write(&path, &payload).unwrap();

        let raw = std::fs::File::open(&path).unwrap();
        let mut state = File::new(raw, Some(false), None);
        // Ensure direct path is testable regardless of host volume alignment quirks.
        state.direct_align = Some(DIRECT_ALIGN);
        state.direct_disabled.store(false, Ordering::Release);
        // Seed an extra pooled direct handle to verify drain-outside-lock on disable.
        let extra = std::fs::File::open(&path).unwrap();
        state.direct_readers.lock().unwrap().push(extra);

        let mut direct_attempts = 0usize;
        for i in 1..=DIRECT_MAX_ERRORS {
            let mut out = vec![0u8; 256];
            let res = read_from_state_with(&state, 123, &mut out, true, |_, _, _| {
                direct_attempts += 1;
                Err(std::io::Error::from_raw_os_error(5))
            });
            assert_eq!(res, Ok(()));
            assert_eq!(out.as_slice(), &payload[123..123 + 256]);
            assert_eq!(state.direct_errors.load(Ordering::Relaxed), i);
            if i < DIRECT_MAX_ERRORS {
                assert!(!state.direct_disabled.load(Ordering::Acquire));
            } else {
                assert!(state.direct_disabled.load(Ordering::Acquire));
                assert!(
                    state.direct_readers.lock().unwrap().is_empty(),
                    "pooled direct readers must be drained on transition to disabled"
                );
            }
        }
        assert_eq!(direct_attempts, DIRECT_MAX_ERRORS as usize);

        // 9th read goes straight to cached with ZERO direct attempts.
        let mut out9 = vec![0u8; 256];
        let res9 = read_from_state_with(&state, 512, &mut out9, true, |_, _, _| {
            direct_attempts += 1;
            Ok(4096)
        });
        assert_eq!(res9, Ok(()));
        assert_eq!(out9.as_slice(), &payload[512..512 + 256]);
        assert_eq!(direct_attempts, DIRECT_MAX_ERRORS as usize);

        drop(state);
        std::fs::remove_file(&path).unwrap();
    }
}
