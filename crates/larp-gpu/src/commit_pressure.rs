//! Windows commit-pressure level and commit/pagefile telemetry.
//!
//! One level ([`CommitPressure`]), read with one relaxed load ([`current`]) by
//! memory pools that can shed caches when Windows runs low on commit headroom.
//! The frame and draw threads never issue OS syscalls; the pipelines' progress
//! thread samples system commit every few seconds off-thread and feeds
//! [`note`].
//!
//! Active by default on native Windows, off under Wine/Proton (where
//! `SystemPageFileInformationEx` is unimplemented and `GlobalMemoryStatusEx`
//! reports Linux RAM + swap rather than a Windows commit limit).
//!
//! Low live headroom triggers [`CommitPressure::Tight`] only when pagefile
//! growth room is modest so a healthy growable Windows pagefile (`#2446`) does
//! not false-trigger pressure. Genuine exhaustion even after growable room
//! enters [`CommitPressure::Critical`]:
//! - [`CommitPressure::Normal`]: normal operation.
//! - [`CommitPressure::Tight`] (`< 3 GiB` headroom): kept mip ceiling halved
//!   (`crate::mips`), spare empty texture heaps trimmed toward floor
//!   (`crate::texheap`).
//! - [`CommitPressure::Critical`] (`< 1.5 GiB` headroom): `0` kept mips,
//!   mip-ahead paused, spare empty texture heaps, buffer heaps, upload staging
//!   arenas, and CPU snapshot buffers trimmed.
//!
//! Each level recovers only with hysteresis ([`TIGHT_FROM`], [`NORMAL_FROM`])
//! so readings near a boundary do not oscillate.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const GIB: u64 = 1 << 30;

/// Free space kept on a page-file drive before page-file growth counts into
/// Windows commit headroom (2 GiB).
pub(crate) const PAGE_FILE_DRIVE_RESERVE: u64 = 2 << 30;

/// Enter `Tight` below this much growable room, or live room with modest growth.
pub(crate) const TIGHT_BELOW: u64 = 3 << 30;
/// Live and growable headroom from which `Tight` or `Critical` recovers to `Normal`.
pub(crate) const NORMAL_FROM: u64 = 5 << 30;
/// A system-managed pagefile can keep live room low even with ample growth.
/// Only let low live room raise `Normal` to `Tight` below this growable room.
const LIVE_TIGHT_GROWABLE_BELOW: u64 = 8 * GIB;
/// At this much growable headroom low live room no longer holds `Tight`.
const LIVE_TIGHT_GROWABLE_FROM: u64 = 10 * GIB;
/// Growable headroom under which the level is `Critical` (1.5 GiB).
pub(crate) const CRITICAL_BELOW: u64 = 3 << 29;
/// Growable headroom from which `Critical` recovers to `Tight` (2.5 GiB).
pub(crate) const TIGHT_FROM: u64 = 5 << 29;
/// Physical free RAM under which the level is `Critical` (1.0 GiB).
const RAM_CRITICAL_BELOW: u64 = 1 << 30;
/// Physical free RAM under which `Normal` enters `Tight` (2.25 GiB).
const RAM_TIGHT_BELOW: u64 = 9 << 28;
/// Physical free RAM from which `Tight` / `Critical` may recover to `Normal` (3.0 GiB).
const RAM_NORMAL_FROM: u64 = 3 << 30;

/// Whether commit-pressure shedding is active: on by default on native
/// Windows, off under Wine/Proton.
pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let wine = crate::host::on_wine();
        let on = enabled_for(wine);
        if wine {
            tracing::info!(enabled = on, wine, "commit pressure: off under Wine");
        }
        on
    })
}

/// Pure decision for [`enabled`]: active on native Windows, off under Wine.
fn enabled_for(on_wine: bool) -> bool {
    !on_wine
}

/// How short the system is of Windows commit headroom.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommitPressure {
    Normal = 0,
    Tight = 1,
    Critical = 2,
}

impl CommitPressure {
    #[inline]
    pub(crate) const fn as_u8(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Tight => 1,
            Self::Critical => 2,
        }
    }

    fn from_stored(value: u8) -> Self {
        match value {
            1 => Self::Tight,
            2 => Self::Critical,
            _ => Self::Normal,
        }
    }

    /// The level after a single `headroom` reading, given the previous level `was`.
    pub(crate) fn after(was: Self, headroom: u64) -> Self {
        if headroom >= NORMAL_FROM {
            return Self::Normal;
        }
        if headroom < CRITICAL_BELOW {
            return Self::Critical;
        }
        match was {
            Self::Normal if headroom < TIGHT_BELOW => Self::Tight,
            Self::Normal => Self::Normal,
            Self::Tight => Self::Tight,
            Self::Critical if headroom >= TIGHT_FROM => Self::Tight,
            Self::Critical => Self::Critical,
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Normal => "kept mip textures and spare empty heaps back to their usual ceilings",
            Self::Tight => {
                "kept mip textures halved, upload-staging spares capped at 32 MiB, and spare empty texture heaps trimmed toward floor"
            }
            Self::Critical => {
                "kept mip textures emptied, mip-ahead paused, and spare empty heaps/upload staging trimmed"
            }
        }
    }
}

/// Current pressure level (`CommitPressure as u8`). Written only by [`note`].
/// `Relaxed` load: publishes no other data.
static LEVEL: AtomicU8 = AtomicU8::new(CommitPressure::Normal as u8);
/// Bitmask of pressure levels already logged at WARN.
static WARNED: AtomicU8 = AtomicU8::new(0);

/// Current commit-pressure level: one relaxed atomic load, zero syscalls.
#[inline]
pub fn current() -> CommitPressure {
    CommitPressure::from_stored(LEVEL.load(Ordering::Relaxed))
}

#[cfg(test)]
pub(crate) fn swap_level_for_test(level: CommitPressure) -> CommitPressure {
    CommitPressure::from_stored(LEVEL.swap(level as u8, Ordering::AcqRel))
}

/// One sample of Windows system commit and physical RAM, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reading {
    /// Commit currently in use across all processes.
    pub(crate) used: u64,
    /// Current commit limit (physical RAM + current pagefile size).
    pub(crate) limit: u64,
    /// Current limit plus usable remaining pagefile growth (`#2446`), sampled
    /// together so growth that later moves into `limit` is not double-counted.
    pub(crate) ceiling: u64,
    /// Total installed physical RAM (0 when unknown, disabling RAM hysteresis).
    pub(crate) ram_total: u64,
    /// Available physical RAM.
    pub(crate) ram_free: u64,
}

impl Reading {
    /// Growable headroom sets the baseline, including both `Critical`
    /// thresholds. Low live headroom raises `Normal -> Tight` or delays
    /// recovery to `Normal` only when growable headroom is modest.
    /// Physical RAM hysteresis also guards systems whose system-managed
    /// pagefile inflates `ceiling` well past installed RAM.
    pub(crate) fn level_after(self, was: CommitPressure) -> CommitPressure {
        use CommitPressure::{Critical, Normal, Tight};
        let room = self.growable_headroom();
        let mut level = CommitPressure::after(was, room);
        let (live_limit, room_limit) = match was {
            Normal => (TIGHT_BELOW, LIVE_TIGHT_GROWABLE_BELOW),
            Tight | Critical => (NORMAL_FROM, LIVE_TIGHT_GROWABLE_FROM),
        };
        if level == Normal && room < room_limit && self.live_headroom() < live_limit {
            level = Tight;
        }
        if self.ram_total != 0 {
            if self.ram_free < RAM_CRITICAL_BELOW {
                level = Critical;
            } else if level < Tight
                && (self.ram_free < RAM_TIGHT_BELOW
                    || (was >= Tight && self.ram_free < RAM_NORMAL_FROM))
            {
                level = Tight;
            }
        }
        level
    }

    /// Headroom available without waiting for Windows to grow a pagefile.
    pub(crate) fn live_headroom(self) -> u64 {
        self.limit.saturating_sub(self.used)
    }

    /// Remaining growth above the current commit limit.
    pub(crate) fn growable(self) -> u64 {
        self.ceiling.saturating_sub(self.limit)
    }

    /// Headroom including usable pagefile growth.
    pub(crate) fn growable_headroom(self) -> u64 {
        self.ceiling.max(self.limit).saturating_sub(self.used)
    }
}

/// Updates the pressure level from `reading` and sheds caches on a rise.
/// Must be called off-thread with no pool mutexes held.
pub(crate) fn note(reading: Reading) {
    if !enabled() {
        return;
    }
    let moved = LEVEL.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |stored| {
        let was = CommitPressure::from_stored(stored);
        let now = reading.level_after(was) as u8;
        (now != stored).then_some(now)
    });
    let Ok(stored) = moved else {
        return;
    };
    let was = CommitPressure::from_stored(stored);
    let now = reading.level_after(was);
    let bit = 1u8 << (now as u8);
    let first = now > was && WARNED.fetch_or(bit, Ordering::Relaxed) & bit == 0;
    if first {
        tracing::warn!(
            used_mib = reading.used >> 20,
            limit_mib = reading.limit >> 20,
            growth_mib = reading.growable() >> 20,
            live_headroom_mib = reading.live_headroom() >> 20,
            growable_headroom_mib = reading.growable_headroom() >> 20,
            ram_free_mib = reading.ram_free >> 20,
            "commit pressure: {was:?} to {now:?}: Windows commit headroom is low; {}. Close other apps or let \
             Windows grow the page file (said once per level)",
            now.action()
        );
    } else {
        tracing::info!(
            used_mib = reading.used >> 20,
            limit_mib = reading.limit >> 20,
            growth_mib = reading.growable() >> 20,
            live_headroom_mib = reading.live_headroom() >> 20,
            growable_headroom_mib = reading.growable_headroom() >> 20,
            ram_free_mib = reading.ram_free >> 20,
            "commit pressure: {was:?} to {now:?}; {}",
            now.action()
        );
    }
    if now > was {
        crate::mips::trim_kept(now);
        crate::texheap::trim_empty_for_pressure(now);
        let finished = crate::host::finished();
        let now_ms = crate::host::now_ms();
        if now == CommitPressure::Critical {
            let _ = crate::heaps::trim_empty_all();
            crate::shadow::trim_uploads_aggressive(finished, now_ms);
            crate::heapfeed::trim_uploads_aggressive(finished, now_ms);
            crate::scatter::trim_uploads_aggressive(finished, now_ms);
            let _ = crate::shadow::trim_snapshots();
        } else {
            // `Tight`: enforce the shared 32 MiB upload-staging spare cap immediately.
            let mut tight_budget = crate::staging::PRESSURE_SPARE_CAP_BYTES;
            crate::shadow::trim_uploads_with_budget(finished, now_ms, &mut tight_budget);
            crate::heapfeed::trim_uploads_with_budget(finished, now_ms, &mut tight_budget);
            crate::scatter::trim_uploads_with_budget(finished, now_ms, &mut tight_budget);
        }
    }
}

/// Converts `(ullTotalPageFile, ullAvailPageFile)` into `(used, limit)`.
fn from_pagefile_bytes(total: u64, avail: u64) -> Option<(u64, u64)> {
    (total != 0).then(|| (total.saturating_sub(avail), total))
}

/// System-wide commit `(used, limit)` in bytes via `GlobalMemoryStatusEx`
/// (~1 us, no allocation, no lock, no process/handle walk).
pub(crate) fn system_commit() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: `MEMORYSTATUSEX` is plain POD data; all-zero is valid.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `m` is a writable stack local with `dwLength` initialized.
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return None;
    }
    from_pagefile_bytes(m.ullTotalPageFile, m.ullAvailPageFile)
}

/// One Windows pagefile: drive letter, current size, and maximum growable size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageFile {
    pub(crate) drive: Option<u8>,
    pub(crate) size: u64,
    pub(crate) most: u64,
}

/// System-wide pagefile usage and usable growable ceiling across all pagefiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageFileUsage {
    /// Bytes currently in use across all pagefiles (`TotalInUse`).
    pub(crate) in_use: u64,
    /// Current total size of all pagefiles (`TotalSize`).
    pub(crate) size: u64,
    /// Total pagefile size Windows can grow to (`size + usable_growth`).
    pub(crate) growable_ceiling: u64,
    /// Number of pagefiles reported (0 when paging is disabled).
    pub(crate) count: usize,
}

/// Aggregates `(PageFile, in_use)` rows with `free_for` drive free-space lookup.
fn page_file_usage_of(
    rows: &[(PageFile, u64)],
    free_for: impl FnMut(u8) -> Option<u64>,
    reserve: u64,
) -> PageFileUsage {
    let mut in_use = 0u64;
    let mut size = 0u64;
    let mut files = Vec::with_capacity(rows.len());
    for &(pf, used) in rows {
        in_use = in_use.saturating_add(used);
        size = size.saturating_add(pf.size);
        files.push(pf);
    }
    let growth = usable_growth(&files, free_for, reserve);
    PageFileUsage {
        in_use,
        size,
        growable_ceiling: size.saturating_add(growth),
        count: rows.len(),
    }
}

/// Extracts an upper-case ASCII drive letter from an NT pagefile path
/// (`\??\C:\pagefile.sys` or `C:\pagefile.sys`).
pub(crate) fn drive_of(nt_path: &str) -> Option<u8> {
    let path = nt_path.strip_prefix("\\??\\").unwrap_or(nt_path);
    match path.as_bytes() {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => Some(letter.to_ascii_uppercase()),
        _ => None,
    }
}

/// Usable pagefile growth across `files`, capped per drive by
/// `free_for(drive).saturating_sub(reserve)`.
pub(crate) fn usable_growth(
    files: &[PageFile],
    mut free_for: impl FnMut(u8) -> Option<u64>,
    reserve: u64,
) -> u64 {
    let mut per_drive: Vec<(u8, u64)> = Vec::new();
    for file in files {
        let Some(drive) = file.drive else { continue };
        let grows = file.most.saturating_sub(file.size);
        match per_drive.iter_mut().find(|d| d.0 == drive) {
            Some(d) => d.1 = d.1.saturating_add(grows),
            None => per_drive.push((drive, grows)),
        }
    }
    per_drive.into_iter().fold(0u64, |sum, (drive, grows)| {
        if grows == 0 {
            return sum;
        }
        let free = free_for(drive).unwrap_or(0);
        sum.saturating_add(grows.min(free.saturating_sub(reserve)))
    })
}

/// Free bytes available to this process on drive `drive` (ASCII letter).
pub(crate) fn drive_free(drive: u8) -> Option<u64> {
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            root: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let root = [u16::from(drive.to_ascii_uppercase()), u16::from(b':'), u16::from(b'\\'), 0];
    let mut free = 0u64;
    // SAFETY: `root` is a NUL-terminated UTF-16 drive root and `free` is a local u64.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            root.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// Usable remaining pagefile growth across all drives, reserving `reserve`
/// bytes of free disk space per drive. Returns `0` when unreadable.
pub(crate) fn page_file_growth(reserve: u64) -> u64 {
    query_page_files().map_or(0, |rows| {
        let files: Vec<PageFile> = rows.into_iter().map(|(pf, _)| pf).collect();
        usable_growth(&files, drive_free, reserve)
    })
}

/// Current pagefile usage and growable ceiling (`SystemPageFileInformationEx`);
/// `None` when unavailable (e.g. under Wine).
pub(crate) fn page_file_usage() -> Option<PageFileUsage> {
    if crate::host::on_wine() {
        return None;
    }
    let rows = query_page_files()?;
    Some(page_file_usage_of(&rows, drive_free, PAGE_FILE_DRIVE_RESERVE))
}

const LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        class: u32,
        info: *mut std::ffi::c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

fn system_page_size() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
    // SAFETY: `SYSTEM_INFO` is plain POD data filled by `GetSystemInfo`.
    let page = unsafe {
        let mut info: SYSTEM_INFO = std::mem::zeroed();
        GetSystemInfo(&mut info);
        u64::from(info.dwPageSize)
    };
    (page != 0).then_some(page)
}

fn entry_offsets(bytes: usize, entry: usize, next: impl Fn(usize) -> u32) -> Vec<usize> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at.checked_add(entry).is_some_and(|end| end <= bytes) {
        out.push(at);
        let step = next(at) as usize;
        if step < entry {
            break;
        }
        let Some(next_at) = at.checked_add(step) else {
            break;
        };
        at = next_at;
    }
    out
}

fn query_page_files() -> Option<Vec<(PageFile, u64)>> {
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }
    #[repr(C)]
    struct PageFileInformationEx {
        next_entry_offset: u32,
        total_size: u32,
        total_in_use: u32,
        peak_usage: u32,
        page_file_name: UnicodeString,
        minimum_size: u32,
        maximum_size: u32,
    }
    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<PageFileInformationEx>() == 40);
        assert!(std::mem::offset_of!(PageFileInformationEx, total_in_use) == 8);
        assert!(std::mem::offset_of!(PageFileInformationEx, page_file_name) == 16);
        assert!(std::mem::offset_of!(PageFileInformationEx, maximum_size) == 36);
    };
    const SYSTEM_PAGE_FILE_INFORMATION_EX: u32 = 144;
    static UNNAMED_SAID: AtomicBool = AtomicBool::new(false);

    let page = system_page_size()?;
    let mut buffer = vec![0u64; 512];
    let mut returned = 0u32;
    let mut status = LENGTH_MISMATCH;
    for _ in 0..3 {
        let length = buffer.len().checked_mul(8).and_then(|n| u32::try_from(n).ok())?;
        // SAFETY: `buffer` is writable aligned memory of `length` bytes and `returned` is a stack local.
        status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PAGE_FILE_INFORMATION_EX,
                buffer.as_mut_ptr().cast(),
                length,
                &mut returned,
            )
        };
        if status != LENGTH_MISMATCH {
            break;
        }
        let wanted = (returned as usize).div_ceil(8).max(buffer.len().saturating_mul(2));
        buffer = vec![0u64; wanted];
    }
    if status < 0 {
        tracing::debug!(
            status = format_args!("{status:#x}"),
            "commit pressure: page file sizes unreadable; counting zero page file growth"
        );
        return None;
    }
    let bytes = (returned as usize).min(buffer.len() * 8);
    let base = buffer.as_ptr().cast::<u8>();
    let start = base as usize;
    let end = start.checked_add(bytes)?;
    let entries = entry_offsets(bytes, size_of::<PageFileInformationEx>(), |at| {
        // SAFETY: `entry_offsets` guarantees a whole entry fits inside `bytes`.
        unsafe { base.add(at).cast::<u32>().read_unaligned() }
    });
    let mut files = Vec::with_capacity(entries.len());
    for at in entries {
        // SAFETY: `at` is bounds-checked by `entry_offsets`.
        let entry = unsafe { base.add(at).cast::<PageFileInformationEx>().read_unaligned() };
        let name_at = entry.page_file_name.buffer as usize;
        let name_len = usize::from(entry.page_file_name.length);
        let inside = name_at >= start
            && name_at.is_multiple_of(align_of::<u16>())
            && name_at.checked_add(name_len).is_some_and(|name_end| name_end <= end);
        let drive = if inside && name_len > 0 {
            // SAFETY: `name_at` is aligned for `u16` and `[name_at, name_at + name_len)` lies inside `buffer`.
            let name = unsafe { std::slice::from_raw_parts(entry.page_file_name.buffer, name_len / 2) };
            drive_of(&String::from_utf16_lossy(name))
        } else {
            None
        };
        if drive.is_none() && !UNNAMED_SAID.swap(true, Ordering::Relaxed) {
            tracing::debug!(
                "commit pressure: page file without a drive letter; its growth is not counted (said once)"
            );
        }
        files.push((
            PageFile {
                drive,
                size: u64::from(entry.total_size).saturating_mul(page),
                most: u64::from(entry.maximum_size).saturating_mul(page),
            },
            u64::from(entry.total_in_use).saturating_mul(page),
        ));
    }
    Some(files)
}

/// System-wide paging counters since boot from `SystemPerformanceInformation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SystemPaging {
    pub(crate) page_size: u64,
    pub(crate) pagefile_write_pages: u32,
    pub(crate) pagefile_write_ios: u32,
    pub(crate) hard_fault_read_pages: u32,
    pub(crate) hard_fault_read_ios: u32,
}

/// Wrapping delta between two [`SystemPaging`] samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SystemPagingDelta {
    pub(crate) pagefile_write_pages: u64,
    pub(crate) pagefile_write_ios: u64,
    pub(crate) hard_fault_read_pages: u64,
    pub(crate) hard_fault_read_ios: u64,
}

impl SystemPaging {
    pub(crate) const fn delta_since(self, earlier: SystemPaging) -> SystemPagingDelta {
        SystemPagingDelta {
            pagefile_write_pages: self.pagefile_write_pages.wrapping_sub(earlier.pagefile_write_pages) as u64,
            pagefile_write_ios: self.pagefile_write_ios.wrapping_sub(earlier.pagefile_write_ios) as u64,
            hard_fault_read_pages: self.hard_fault_read_pages.wrapping_sub(earlier.hard_fault_read_pages) as u64,
            hard_fault_read_ios: self.hard_fault_read_ios.wrapping_sub(earlier.hard_fault_read_ios) as u64,
        }
    }
}

/// Leading 312-byte layout of `SYSTEM_PERFORMANCE_INFORMATION`
/// (`SystemPerformanceInformation = 2`). Verified against Windows SDK `10.0.22621.0`.
#[repr(C)]
#[derive(Clone, Copy)]
struct SystemPerformanceInfo {
    _timers_and_io_bytes: [u64; 4],
    _io_ops_commit_and_faults: [u32; 12],
    page_read_count: u32,
    page_read_io_count: u32,
    _cache_reads: [u32; 2],
    dirty_pages_write_count: u32,
    dirty_write_io_count: u32,
    _rest: [u32; 52],
}

const _: () = {
    assert!(size_of::<SystemPerformanceInfo>() == 312);
    assert!(std::mem::offset_of!(SystemPerformanceInfo, page_read_count) == 0x50);
    assert!(std::mem::offset_of!(SystemPerformanceInfo, page_read_io_count) == 0x54);
    assert!(std::mem::offset_of!(SystemPerformanceInfo, dirty_pages_write_count) == 0x60);
    assert!(std::mem::offset_of!(SystemPerformanceInfo, dirty_write_io_count) == 0x64);
};

const PAGING_REQUIRED_BYTES: usize =
    std::mem::offset_of!(SystemPerformanceInfo, dirty_write_io_count) + size_of::<u32>();

fn decode_system_paging(bytes: &[u8], page_size: u64) -> Option<SystemPaging> {
    if page_size == 0 || bytes.len() < PAGING_REQUIRED_BYTES {
        return None;
    }
    let u32_at = |offset: usize| -> u32 {
        let slice: [u8; 4] = bytes[offset..offset + 4].try_into().expect("bounds checked above");
        u32::from_ne_bytes(slice)
    };
    Some(SystemPaging {
        page_size,
        pagefile_write_pages: u32_at(std::mem::offset_of!(SystemPerformanceInfo, dirty_pages_write_count)),
        pagefile_write_ios: u32_at(std::mem::offset_of!(SystemPerformanceInfo, dirty_write_io_count)),
        hard_fault_read_pages: u32_at(std::mem::offset_of!(SystemPerformanceInfo, page_read_count)),
        hard_fault_read_ios: u32_at(std::mem::offset_of!(SystemPerformanceInfo, page_read_io_count)),
    })
}

/// System-wide pagefile write and hard-fault read counters; `None` under Wine
/// (where Wine leaves all four counters at zero).
pub(crate) fn system_paging() -> Option<SystemPaging> {
    if crate::host::on_wine() {
        return None;
    }
    const SYSTEM_PERFORMANCE_INFORMATION: u32 = 2;
    let page_size = system_page_size()?;
    let mut stack = [0u64; 64];
    let mut returned = 0u32;
    // SAFETY: `stack` is 512 bytes of writable aligned memory and `returned` is a local u32.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_PERFORMANCE_INFORMATION,
            stack.as_mut_ptr().cast(),
            (stack.len() * size_of::<u64>()) as u32,
            &mut returned,
        )
    };
    if status >= 0 {
        let len = (returned as usize).min(stack.len() * size_of::<u64>());
        // SAFETY: `stack` is initialized `u64`s and `len <= 512`.
        let raw = unsafe { std::slice::from_raw_parts(stack.as_ptr().cast::<u8>(), len) };
        return decode_system_paging(raw, page_size);
    }
    if status != LENGTH_MISMATCH {
        return None;
    }
    let words = (returned as usize).div_ceil(size_of::<u64>()).clamp(64, 4096);
    let mut heap = vec![0u64; words];
    let length = u32::try_from(heap.len().checked_mul(size_of::<u64>())?).ok()?;
    let mut returned2 = 0u32;
    // SAFETY: `heap` is writable aligned memory of `length` bytes.
    let status2 = unsafe {
        NtQuerySystemInformation(
            SYSTEM_PERFORMANCE_INFORMATION,
            heap.as_mut_ptr().cast(),
            length,
            &mut returned2,
        )
    };
    if status2 < 0 {
        return None;
    }
    let len = (returned2 as usize).min(heap.len() * size_of::<u64>());
    // SAFETY: `heap` is initialized `u64`s and `len <= heap.len() * 8`.
    let raw = unsafe { std::slice::from_raw_parts(heap.as_ptr().cast::<u8>(), len) };
    decode_system_paging(raw, page_size)
}

#[cfg(test)]
mod tests {
    use super::CommitPressure::{self, Critical, Normal, Tight};
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn growable_vs_fixed_pagefile_transitions_and_hysteresis() {
        // Growable pagefile (#2446): low live headroom with ample growable ceiling stays Normal;
        // modest growth enters Tight; genuine exhaustion enters Critical and recovers with hysteresis.
        let mut level = Normal;
        for (live, total, expected) in [
            (12 * GIB / 5, 38 * GIB, Normal),
            (12 * GIB / 5, 8 * GIB, Normal),
            (12 * GIB / 5, 7 * GIB, Tight),
            (4 * GIB, 9 * GIB, Tight),
            (4 * GIB, 10 * GIB, Normal),
            (0, 8 * GIB - 1, Tight),
            (5 * GIB, 9 * GIB, Normal),
            (0, CRITICAL_BELOW - 1, Critical),
            (0, 10 * GIB, Normal),
            (0, CRITICAL_BELOW - 1, Critical),
            (4 * GIB, 9 * GIB, Tight),
            (0, CRITICAL_BELOW - 1, Critical),
            (NORMAL_FROM, 6 * GIB, Normal),
            (0, 6 * GIB, Tight),
            (0, CRITICAL_BELOW, Tight),
            (0, CRITICAL_BELOW - 1, Critical),
            (0, TIGHT_FROM - 1, Critical),
            (0, TIGHT_FROM, Tight),
            (NORMAL_FROM - 1, 6 * GIB, Tight),
            (NORMAL_FROM, 6 * GIB, Normal),
        ] {
            let reading = Reading {
                used: 32 * GIB,
                limit: 32 * GIB + live,
                ceiling: 32 * GIB + total,
                ram_total: 0,
                ram_free: 0,
            };
            level = reading.level_after(level);
            assert_eq!(level, expected, "{reading:?}");
        }
    }

    #[test]
    fn fixed_pagefile_uses_single_headroom_thresholds() {
        for was in [Normal, Tight, Critical] {
            for threshold in [CRITICAL_BELOW, TIGHT_FROM, TIGHT_BELOW, NORMAL_FROM] {
                for room in [threshold - 1, threshold] {
                    let reading = Reading {
                        used: 0,
                        limit: room,
                        ceiling: room,
                        ram_total: 0,
                        ram_free: 0,
                    };
                    assert_eq!(reading.level_after(was), CommitPressure::after(was, room));
                }
            }
        }
    }

    #[test]
    fn physical_ram_hysteresis_raises_and_recovers_pressure() {
        let base = |ram_free| Reading {
            used: 10 * GIB,
            limit: 20 * GIB,
            ceiling: 40 * GIB,
            ram_total: 16 * GIB,
            ram_free,
        };
        assert_eq!(base(6 * GIB).level_after(Normal), Normal);
        assert_eq!(base(RAM_TIGHT_BELOW).level_after(Normal), Normal);
        assert_eq!(base(RAM_TIGHT_BELOW - 1).level_after(Normal), Tight);
        assert_eq!(base(RAM_NORMAL_FROM - 1).level_after(Tight), Tight);
        assert_eq!(base(RAM_NORMAL_FROM).level_after(Tight), Normal);
        assert_eq!(base(RAM_CRITICAL_BELOW - 1).level_after(Normal), Critical);
        assert_eq!(base(RAM_CRITICAL_BELOW).level_after(Critical), Tight);
        assert_eq!(base(RAM_NORMAL_FROM).level_after(Critical), Normal);
    }

    #[test]
    fn thresholds_and_hysteresis_prevent_oscillation() {
        assert_eq!(TIGHT_BELOW, 3 * GIB);
        assert_eq!(NORMAL_FROM, 5 * GIB);
        assert_eq!(CRITICAL_BELOW, 3 * GIB / 2);
        assert_eq!(TIGHT_FROM, 5 * GIB / 2);

        // Normal -> Tight under 3 GiB, Normal -> Critical under 1.5 GiB.
        assert_eq!(CommitPressure::after(Normal, 3 * GIB), Normal);
        assert_eq!(CommitPressure::after(Normal, 3 * GIB - 1), Tight);
        assert_eq!(CommitPressure::after(Normal, CRITICAL_BELOW), Tight);
        assert_eq!(CommitPressure::after(Normal, CRITICAL_BELOW - 1), Critical);

        // Critical holds until 2.5 GiB, then Tight until 5 GiB, then Normal.
        assert_eq!(CommitPressure::after(Critical, TIGHT_FROM - 1), Critical);
        assert_eq!(CommitPressure::after(Critical, TIGHT_FROM), Tight);
        assert_eq!(CommitPressure::after(Tight, NORMAL_FROM - 1), Tight);
        assert_eq!(CommitPressure::after(Tight, NORMAL_FROM), Normal);

        // Swinging readings around 3 GiB switch level once and hold.
        let mut level = Normal;
        let mut changes = 0;
        for headroom in [3_100, 2_950, 3_400, 2_990, 4_900, 3_000, 2_900].map(|mib: u64| mib << 20) {
            let next = CommitPressure::after(level, headroom);
            changes += usize::from(next != level);
            level = next;
        }
        assert_eq!((level, changes), (Tight, 1));
    }

    #[test]
    fn enabled_only_on_native_windows_and_stored_values_are_clamped() {
        assert!(enabled_for(false));
        assert!(!enabled_for(true));
        for level in [Normal, Tight, Critical] {
            assert_eq!(CommitPressure::from_stored(level as u8), level);
        }
        assert_eq!(CommitPressure::from_stored(3), Normal);
        assert_eq!(CommitPressure::from_stored(u8::MAX), Normal);
    }

    #[test]
    fn usable_growth_and_page_file_usage_respect_drive_reserve() {
        let pf_c = PageFile { drive: Some(b'C'), size: 8 * GIB, most: 24 * GIB };
        let pf_d = PageFile { drive: Some(b'D'), size: 4 * GIB, most: 4 * GIB };
        let pf_unnamed = PageFile { drive: None, size: 2 * GIB, most: 10 * GIB };
        let usage = page_file_usage_of(
            &[(pf_c, 3 * GIB), (pf_d, GIB), (pf_unnamed, 0)],
            |drive| match drive {
                b'C' => Some(12 * GIB), // 12 - 2 GiB reserve = 10 GiB usable (< 16 GiB max growth)
                _ => None,
            },
            PAGE_FILE_DRIVE_RESERVE,
        );
        assert_eq!(usage.count, 3);
        assert_eq!(usage.in_use, 4 * GIB);
        assert_eq!(usage.size, 14 * GIB);
        assert_eq!(usage.growable_ceiling, 24 * GIB);
        assert_eq!(drive_of("\\??\\c:\\pagefile.sys"), Some(b'C'));
        assert_eq!(drive_of("D:\\pagefile.sys"), Some(b'D'));
        assert_eq!(drive_of("\\Device\\HarddiskVolume1\\pagefile.sys"), None);
    }

    #[test]
    fn decode_system_paging_and_wraparound_delta() {
        let mut raw = [0u8; size_of::<SystemPerformanceInfo>()];
        let write_u32 = |buf: &mut [u8], off: usize, val: u32| {
            buf[off..off + 4].copy_from_slice(&val.to_ne_bytes());
        };
        write_u32(&mut raw, std::mem::offset_of!(SystemPerformanceInfo, page_read_count), 111);
        write_u32(&mut raw, std::mem::offset_of!(SystemPerformanceInfo, page_read_io_count), 222);
        write_u32(&mut raw, std::mem::offset_of!(SystemPerformanceInfo, dirty_pages_write_count), 333);
        write_u32(&mut raw, std::mem::offset_of!(SystemPerformanceInfo, dirty_write_io_count), 444);

        let decoded = decode_system_paging(&raw, 4096).expect("full buffer decodes");
        assert_eq!(
            decoded,
            SystemPaging {
                page_size: 4096,
                pagefile_write_pages: 333,
                pagefile_write_ios: 444,
                hard_fault_read_pages: 111,
                hard_fault_read_ios: 222,
            }
        );
        assert_eq!(decode_system_paging(&raw[..PAGING_REQUIRED_BYTES - 1], 4096), None);
        assert_eq!(decode_system_paging(&raw, 0), None);

        let earlier = SystemPaging {
            page_size: 4096,
            pagefile_write_pages: u32::MAX - 9,
            pagefile_write_ios: u32::MAX,
            hard_fault_read_pages: 100,
            hard_fault_read_ios: u32::MAX - 2,
        };
        let later = SystemPaging {
            page_size: 4096,
            pagefile_write_pages: 5,
            pagefile_write_ios: 3,
            hard_fault_read_pages: 150,
            hard_fault_read_ios: 1,
        };
        assert_eq!(
            later.delta_since(earlier),
            SystemPagingDelta {
                pagefile_write_pages: 15,
                pagefile_write_ios: 4,
                hard_fault_read_pages: 50,
                hard_fault_read_ios: 4,
            }
        );
    }
}
