//! Compiled host pipelines kept on disk, one cached blob each.
//!
//! Each host pipeline's own cache, `GetCachedBlob`, is kept in a file of
//! its own, named by a hash of all that its host description holds
//! ([`name`]: kind, root signature, the translated shaders' code, which
//! changes when a translation does, and the graphics state), and handed
//! back at creation as `D3D12_CACHED_PIPELINE_STATE`. A pipeline is
//! written once, when it is made, and nothing written is written again.
//!
//! The host's pipeline library, which this replaced, is written whole at
//! every save: 5.35 GB with the pipelines of earlier translations in it,
//! over 79 s under Proton, and a run that ended before a save did lost all
//! it had compiled (two runs compiled the same 2,500 one after
//! the other).
//!
//! - An entry's name is split into its first two hex digits and the rest.
//!   Native Windows uses a directory for the adapter, driver and PIX mode,
//!   or keeps blobs in process if that identity is unavailable.
//!   Each file has a header of ours (a tag, the blob's length and a hash
//!   of it), then the host's blob. A file that is short, of another tag or
//!   whose hash does not match is counted as damaged and taken as absent.
//! - Entries are written once, by one writer thread below normal priority
//!   fed by a channel, to a temporary name and renamed when complete: a
//!   file under an entry's name is always whole. The one lock shared with
//!   creation is the map of blobs still queued, held for a lookup, an
//!   insert or a removal and never over a disk call. What the queue holds
//!   when the process is killed is lost and compiled again by the next run.
//! - The host refuses a blob of another adapter, driver or vkd3d-proton
//!   build (`D3D12_ERROR_ADAPTER_NOT_FOUND`, `D3D12_ERROR_DRIVER_VERSION_MISMATCH`,
//!   also for a blob it finds damaged) or of another description
//!   (`E_INVALIDARG`): vkd3d-proton's `d3d12_cached_pipeline_state_validate`.
//!   The pipeline is then created without it, the code counted, and the
//!   entry replaced.
//!   Under vkd3d-proton each such host has a folder of its own
//!   ([`vkd3d_host`]), so only a blob it finds damaged is refused there.
//! - Under vkd3d-proton a pipeline made without a library has a
//!   `VkPipelineCache` of its own, and its blob holds that cache's data and
//!   the pipeline's SPIR-V, while vkd3d-proton keeps no cache of its own
//!   ([`prepare_host`]); with its own cache a blob holds no driver data.
//! - The list of the title's creations (`created`) is appended to by the
//!   writer (at most every 20 s, from the sweep), and at the end.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use super::make::{Stage, blob_state, stage};
use windows::Win32::Foundation::E_OUTOFMEMORY;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR,
};
use windows::core::HRESULT;

#[cfg(test)]
#[path = "blobs/hardware_test.rs"]
mod hardware_test;
#[cfg(test)]
#[path = "blobs/tests.rs"]
mod tests;

/// The cache's folder for pipelines: driver blob directories under it, the
/// lists of the title's creations (`super::created`) beside them.
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keeps compiled pipelines and the lists of the title's creations in
/// `dir` from now on.
pub fn use_pipeline_cache(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// The folder they are kept in, if any.
pub(crate) fn dir() -> Option<&'static PathBuf> {
    DIR.get()
}

/// The persistent properties of the device used to create native blobs.
#[derive(Clone, Copy)]
pub(crate) struct WindowsIdentity {
    pub(crate) adapter: [u8; 32],
    pub(crate) driver: u64,
    pub(crate) pix: bool,
}

static WINDOWS_IDENTITY: OnceLock<Option<WindowsIdentity>> = OnceLock::new();

/// Called once the native device and its capture mode have been selected.
pub(crate) fn set_windows_identity(identity: Option<WindowsIdentity>) {
    let _ = WINDOWS_IDENTITY.set(identity);
}

enum Scope<'a> {
    NativeWindows(Option<WindowsIdentity>),
    Wine { pix: bool, vkd3d: Option<&'a str> },
}

const PENDING_SHARDS: usize = 64;

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_pair(pair: &[u8; 2]) -> Option<u8> {
    Some((hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?)
}

fn lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn lower_hex_pair(pair: &[u8; 2]) -> Option<u8> {
    Some((lower_hex_nibble(pair[0])? << 4) | lower_hex_nibble(pair[1])?)
}

/// Decodes a canonical 32-lowercase-hex blob name into 16 raw bytes.
fn parse_blob_name(name: &str) -> Option<[u8; 16]> {
    let bytes = name.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (slot, pair) in out.iter_mut().zip(bytes.chunks_exact(2)) {
        *slot = lower_hex_pair(pair.try_into().ok()?)?;
    }
    Some(out)
}

/// Decodes a `<2-hex-bucket>/<30-hex-file>` directory entry pair into 16 raw bytes.
fn parse_blob_name_parts(prefix: &str, rest: &str) -> Option<[u8; 16]> {
    let p = prefix.as_bytes();
    let r = rest.as_bytes();
    if p.len() != 2 || r.len() != 30 {
        return None;
    }
    let mut out = [0u8; 16];
    out[0] = lower_hex_pair(p.try_into().ok()?)?;
    for (slot, pair) in out[1..].iter_mut().zip(r.chunks_exact(2)) {
        *slot = lower_hex_pair(pair.try_into().ok()?)?;
    }
    Some(out)
}

fn pending_shard_index(name: &str) -> usize {
    let prefix = name.as_bytes().first_chunk::<2>().and_then(hex_pair).unwrap_or(0);
    usize::from(prefix) % PENDING_SHARDS
}

/// 64-shard pending blob map keyed by first-byte name prefix so concurrent
/// workers and the writer never contend on one global mutex.
struct Pending {
    shards: [Mutex<HashMap<String, Arc<[u8]>>>; PENDING_SHARDS],
}

impl Pending {
    fn new() -> Self {
        Self { shards: std::array::from_fn(|_| Mutex::new(HashMap::new())) }
    }

    fn shard(&self, name: &str) -> &Mutex<HashMap<String, Arc<[u8]>>> {
        &self.shards[pending_shard_index(name)]
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.shards.iter().all(|s| s.lock().unwrap_or_else(|e| e.into_inner()).is_empty())
    }
}

impl Default for Pending {
    fn default() -> Self {
        Self::new()
    }
}

enum IndexState {
    Unscanned,
    Ready(HashSet<[u8; 16]>),
    Fallback,
}

/// In-memory index of canonical 32-hex blob files present on disk with
/// `len > HEADER`, populated lazily via `read_dir` over the 256 hex buckets
/// so `Store::on_disk` avoids ~100k per-file NTFS `metadata()` syscalls.
struct OnDiskIndex {
    state: RwLock<IndexState>,
}

fn metadata_on_disk(dir: &Path, name: &str) -> bool {
    std::fs::metadata(path_of(dir, name)).is_ok_and(|m| m.is_file() && m.len() > HEADER as u64)
}

fn scan_entries_dir(dir: &Path) -> Option<HashSet<[u8; 16]>> {
    let buckets = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(HashSet::new()),
        Err(_) => return None,
    };
    let mut present = HashSet::new();
    for bucket in buckets {
        let bucket = bucket.ok()?;
        let bucket_name = bucket.file_name();
        let Some(prefix) = bucket_name.to_str() else { continue };
        if prefix.len() != 2 || lower_hex_pair(prefix.as_bytes().try_into().ok()?).is_none() {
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
            let file_name = file.file_name();
            let Some(rest) = file_name.to_str() else { continue };
            let Some(key) = parse_blob_name_parts(prefix, rest) else { continue };
            if file.metadata().is_ok_and(|m| m.is_file() && m.len() > HEADER as u64) {
                present.insert(key);
            }
        }
    }
    Some(present)
}

impl OnDiskIndex {
    fn new() -> Self {
        Self { state: RwLock::new(IndexState::Unscanned) }
    }

    fn contains(&self, dir: &Path, name: &str) -> bool {
        let Some(key) = parse_blob_name(name) else {
            return metadata_on_disk(dir, name);
        };
        {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                IndexState::Ready(set) => return set.contains(&key),
                IndexState::Fallback => return metadata_on_disk(dir, name),
                IndexState::Unscanned => {}
            }
        }
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if matches!(&*guard, IndexState::Unscanned) {
            *guard = match scan_entries_dir(dir) {
                Some(set) => IndexState::Ready(set),
                None => IndexState::Fallback,
            };
        }
        match &*guard {
            IndexState::Ready(set) => set.contains(&key),
            IndexState::Fallback => {
                drop(guard);
                metadata_on_disk(dir, name)
            }
            IndexState::Unscanned => unreachable!(),
        }
    }

    fn insert(&self, name: &str) {
        let Some(key) = parse_blob_name(name) else { return };
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let IndexState::Ready(set) = &mut *guard {
            set.insert(key);
        }
    }

    fn remove(&self, name: &str) {
        let Some(key) = parse_blob_name(name) else { return };
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let IndexState::Ready(set) = &mut *guard {
            set.remove(&key);
        }
    }
}

struct Store {
    entries: Option<PathBuf>,
    /// Entries awaiting the writer, or retained for this process when the
    /// native device's identity could not be established.
    pending: Arc<Pending>,
    /// Lazy `read_dir`-backed existence index for `entries` (when `Some`).
    on_disk: Arc<OnDiskIndex>,
    /// What `pending` retains for this process, with no `entries`
    /// ([`retain`]): untouched while there is a writer. Always locked before
    /// any single `pending` shard (and never held across two shards at once).
    retained: Mutex<Retained>,
    /// The most bytes `retained` holds ([`retain`]): [`retained_cap_now`]
    /// for the run's store, given outright by tests so that none of them
    /// depends on `LARP_PIPELINE_BLOBS_MEMORY_MB` in the environment.
    retained_cap: u64,
}

/// The blobs retained in process with no folder for them ([`retain`]):
/// their names oldest first with their sizes, and the sum of those.
#[derive(Default)]
struct Retained {
    order: VecDeque<(String, usize)>,
    bytes: u64,
}

/// What [`retain`] holds at most when `LARP_PIPELINE_BLOBS_MEMORY_MB` is not set.
const RETAINED_MB_DEFAULT: u64 = 1024;

/// What the blobs retained in process may take, in bytes
/// (`LARP_PIPELINE_BLOBS_MEMORY_MB`, [`RETAINED_MB_DEFAULT`] if unset or
/// not a number; 0 retains none). Unbounded, a run of 94,000 pipelines
/// kept 4.9 GB of blobs it would mostly never read again.
fn retained_cap(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(RETAINED_MB_DEFAULT)
        .saturating_mul(1 << 20)
}

fn retained_cap_now() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| retained_cap(std::env::var("LARP_PIPELINE_BLOBS_MEMORY_MB").ok().as_deref()))
}

fn retain_with<T: ?Sized>(
    target: &mut T,
    retained: &mut Retained,
    name: &str,
    blob: Arc<[u8]>,
    cap: u64,
    mut remove: impl FnMut(&mut T, &str) -> bool,
    mut insert: impl FnMut(&mut T, String, Arc<[u8]>),
) {
    if remove(target, name)
        && let Some(at) = retained.order.iter().position(|(n, _)| n == name)
        && let Some((_, len)) = retained.order.remove(at)
    {
        retained.bytes -= len as u64;
    }
    let len = blob.len();
    if cap == 0 || len as u64 > cap {
        return;
    }
    insert(target, name.to_owned(), blob);
    retained.order.push_back((name.to_owned(), len));
    retained.bytes += len as u64;
    while retained.bytes > cap {
        let Some((oldest, len)) = retained.order.pop_front() else { break };
        remove(target, &oldest);
        retained.bytes -= len as u64;
    }
}

/// Retains `blob` under `name` in `map` for this process, the oldest
/// evicted first to keep at most `cap` bytes of blobs; one already under
/// `name` (a refused blob replaced) leaves first, so each name is counted
/// once. A blob larger than `cap` is not retained (and with `cap` 0 none
/// is): it is made again when asked for.
#[cfg(test)]
fn retain(map: &mut HashMap<String, Arc<[u8]>>, retained: &mut Retained, name: &str, blob: Arc<[u8]>, cap: u64) {
    retain_with(
        map,
        retained,
        name,
        blob,
        cap,
        |m, k| m.remove(k).is_some(),
        |m, k, v| {
            m.insert(k, v);
        },
    );
}

impl Store {
    fn new(root: &Path, scope: Scope<'_>, retained_cap: u64) -> Self {
        let entries = match scope {
            Scope::NativeWindows(Some(identity)) => {
                let adapter = blake3::Hash::from_bytes(identity.adapter);
                let mode = if identity.pix { "pix" } else { "plain" };
                Some(root.join(format!("blobs-windows-v1-{adapter}-{:016x}-{mode}", identity.driver)))
            }
            Scope::NativeWindows(None) => None,
            Scope::Wine { pix: true, .. } => Some(root.join("blobs-pix")),
            Scope::Wine { pix: false, vkd3d: Some(host) } => Some(root.join(format!("blobs-{host}"))),
            Scope::Wine { pix: false, vkd3d: None } => Some(root.join("blobs")),
        };
        Self {
            entries,
            pending: Arc::default(),
            on_disk: Arc::new(OnDiskIndex::new()),
            retained: Mutex::default(),
            retained_cap,
        }
    }

    fn lock_pending(&self, name: &str) -> std::sync::MutexGuard<'_, HashMap<String, Arc<[u8]>>> {
        let _lock = stage(Stage::PendingLock);
        self.pending.shard(name).lock().unwrap_or_else(|e| e.into_inner())
    }

    fn on_disk(&self, name: &str) -> bool {
        let _lookup = stage(Stage::Lookup);
        if self.lock_pending(name).contains_key(name) {
            return true;
        }
        self.entries.as_ref().is_some_and(|dir| self.on_disk.contains(dir, name))
    }
}

fn store() -> Option<&'static Store> {
    static STORE: OnceLock<Store> = OnceLock::new();
    let dir = DIR.get()?;
    if !blobs_on() {
        return None;
    }
    let native = if crate::host::on_wine() { None } else { Some(WINDOWS_IDENTITY.get()?) };
    Some(STORE.get_or_init(|| {
        let scope = match native {
            Some(identity) => Scope::NativeWindows(*identity),
            None => {
                let pix = crate::pix::capturing();
                let vkd3d = if pix { None } else { vkd3d_host() };
                Scope::Wine { pix, vkd3d }
            }
        };
        let store = Store::new(dir, scope, retained_cap_now());
        if let Some(entries) = &store.entries {
            tracing::debug!(folder = %entries.display(), "pipeline blobs: scoped entries");
        } else {
            tracing::warn!("pipeline blobs: the native adapter or driver identity is unavailable, blobs are kept in this process");
        }
        store
    }))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BlobMode {
    All,
    ComputeOnly,
    Off,
}

impl BlobMode {
    pub(super) fn enabled_for(self, compute: bool) -> bool {
        match self {
            Self::All => true,
            Self::ComputeOnly => compute,
            Self::Off => false,
        }
    }
}

/// Read-only view of [`blobs_on`] for callers outside this module.
#[allow(dead_code)]
pub(crate) fn is_enabled() -> bool {
    blobs_on()
}

/// Whether compiled pipelines of this kind (`compute` vs graphics/mesh) read
/// and write disk/memory blobs under `LARP_PIPELINE_BLOBS`.
pub(crate) fn enabled_for(compute: bool) -> bool {
    blobs_mode().enabled_for(compute)
}

/// How `LARP_PIPELINE_BLOBS` scopes disk/memory blobs for this process.
fn blobs_mode() -> BlobMode {
    static MODE: OnceLock<BlobMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = blobs_mode_for(std::env::var("LARP_PIPELINE_BLOBS").ok().as_deref());
        match mode {
            BlobMode::All => {}
            BlobMode::ComputeOnly => {
                tracing::info!(
                    "pipeline blobs: compute only (LARP_PIPELINE_BLOBS=compute), graphics/mesh pipelines are made anew without CachedPSO"
                );
            }
            BlobMode::Off => {
                tracing::info!("pipeline blobs: off (LARP_PIPELINE_BLOBS=0), every pipeline is made anew");
            }
        }
        mode
    })
}

/// Whether compiled pipelines are kept on disk and loaded from there
/// (`LARP_PIPELINE_BLOBS=0` turns that off; `compute` keeps compute blobs only).
/// Off, every pipeline is made without a blob and none is kept, while the lists
/// of the title's creations are still read and written. Under Wine with Mesa
/// RADV on RDNA2, pipelines made from their blobs drew corrupted geometry and
/// hung the GPU where the same pipelines made anew did not (#732).
fn blobs_on() -> bool {
    blobs_mode() != BlobMode::Off
}

/// `LARP_PIPELINE_BLOBS`: `0` or `off` turns all blobs off; `compute` keeps
/// compute blobs on and makes graphics/mesh pipelines anew without `CachedPSO`;
/// unset or any other value keeps all blobs on.
pub(super) fn blobs_mode_for(value: Option<&str>) -> BlobMode {
    match value.map(str::trim) {
        Some(v) if v == "0" || v.eq_ignore_ascii_case("off") => BlobMode::Off,
        Some(v) if v.eq_ignore_ascii_case("compute") => BlobMode::ComputeOnly,
        _ => BlobMode::All,
    }
}

/// `LARP_PIPELINE_BLOBS`: `0` or `off` turns the blobs off; unset or any
/// other value keeps them.
#[cfg(test)]
fn blobs_switch(value: Option<&str>) -> bool {
    blobs_mode_for(value) != BlobMode::Off
}

/// Under vkd3d-proton, what it takes a cached blob by, as 16 hex digits:
/// a hash of the blob header's version, vendor and device, its build, its
/// shader interface key and the driver's cache UUID
/// (`struct vkd3d_pipeline_blob`, `d3d12_cached_pipeline_state_validate`:
/// a blob that differs in one of them is refused), read from the blob of
/// a pipeline of our own (`crate::indirect::own_pipeline`). `None` on
/// Windows, where a blob's layout is the driver's own, and if that
/// pipeline or its blob is not to be had.
///
/// The entries of each such host are in a folder of their own, so a run
/// of one neither is refused the other's nor writes its own over them:
/// the interface key differs by `VKD3D_CONFIG` (`fault`,
/// `descriptor_qa_checks`) and by the extensions left to vkd3d-proton
/// (`VKD3D_DISABLE_EXTENSIONS`), the UUID by driver version. In one folder,
/// 818 compute pipelines of one run were refused the blobs an earlier run
/// of another interface key had written under their names, and compiled
/// for 5 s each at the load.
fn vkd3d_host() -> Option<&'static str> {
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(|| {
        if !crate::host::on_wine() {
            return None;
        }
        let Some(pso) = crate::indirect::own_pipeline() else {
            tracing::warn!("pipeline blobs: no pipeline of ours to read the host from, the entries are in `blobs`");
            return None;
        };
        // SAFETY: a live pipeline; the header is copied out before the blob is let go.
        let header = unsafe { pso.GetCachedBlob() }.ok().and_then(|blob| {
            let bytes = blob_bytes(&blob);
            // Version, vendor, device (12 bytes), a checksum of the
            // contents (4), then build, interface key and UUID (32).
            (bytes.len() >= 48).then(|| [&bytes[..12], &bytes[16..48]].concat())
        });
        let Some(header) = header else {
            tracing::warn!("pipeline blobs: no cached blob of our own pipeline to read the host from, the entries are in `blobs`");
            return None;
        };
        // FNV-1a, 64 bits.
        let hash = header.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        let word = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap_or_default());
        let host = format!("{hash:016x}");
        tracing::info!(
            folder = %format!("blobs-{host}"),
            build = %format!("{:x}", word(12)),
            interface_key = %format!("{:x}", word(20)),
            cache_uuid = %header[28..44].iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "pipeline blobs: this host's entries (vkd3d-proton's build, its shader interface key and the driver's cache UUID)"
        );
        Some(host)
    })
    .as_deref()
}

/// Appends the title's creations the list on disk lacks
/// (`super::created::save`), and says so.
pub(crate) fn save_created() {
    match super::created::save() {
        Some(Ok((new, listed))) if new > 0 => {
            tracing::debug!(new, listed, "pipeline creations: listed for the next start")
        }
        Some(Err(e)) => tracing::warn!(error = %e, "pipeline creations: the list for the next start is not saved"),
        _ => {}
    }
    match super::manifest::flush() {
        Some(Ok(entries)) => tracing::debug!(entries, "pipeline warm manifest: saved for the next start"),
        Some(Err(e)) => tracing::warn!(error = %e, "pipeline warm manifest: not saved"),
        None => {}
    }
}

/// The option of vkd3d-proton's `VKD3D_CONFIG` that has it keep compiled
/// pipelines in the application's library.
const APP_CACHE: &str = "pipeline_library_app_cache";

/// Called before the host device is made: under Wine (vkd3d-proton), with
/// pipelines kept on disk, asks vkd3d-proton to keep no cache of its own,
/// so that a pipeline's cached blob holds what it is made from.
///
/// vkd3d-proton keeps a shader cache of its own (`vkd3d-proton.cache` in
/// the working folder) and then gives the application a library of names
/// only: it enforces `global_pipeline_cache` (`device_workarounds.c`,
/// "shader_cache is used, global_pipeline_cache is enforced"), with which
/// `CreatePipelineLibrary` stores neither the SPIR-V nor the driver's
/// compiled pipeline (`d3d12_device_CreatePipelineLibrary`). Its own cache
/// on an NVIDIA card holds shader module identifiers only (2,407 entries of
/// 200 bytes in one), which answer only while the driver's cache
/// still has the pipeline; else the DXIL is converted and compiled again.
/// Measured offline under Proton on the RTX 5090 with the driver's cache
/// off, 11 compute pipelines, made by one process and loaded by the next:
/// as before, a library of 1,816 bytes and every load as slow as a compile
/// (1.7-2.6 s for the 300 KB programs); with this option, 4.2 MB and each
/// load 1-23 ms. A pipeline made without a library then has a
/// `VkPipelineCache` of its own, and its cached blob holds that cache's
/// data and the pipeline's SPIR-V (`vkd3d_serialize_pipeline_state`).
/// vkd3d-proton reads `VKD3D_CONFIG` once, when the first
/// device is made, from this process's environment.
fn vkd3d_app_cache_config(has_dir: bool, on_wine: bool, blobs_enabled: bool, existing: &str) -> Option<String> {
    if !has_dir || !on_wine || !blobs_enabled {
        return None;
    }
    if existing.split([',', ';']).any(|o| o.trim() == APP_CACHE) {
        return None;
    }
    Some(if existing.trim().is_empty() { APP_CACHE.to_owned() } else { format!("{existing},{APP_CACHE}") })
}

pub(crate) fn prepare_host() {
    if DIR.get().is_none() || !crate::host::on_wine() {
        return;
    }
    let existing = std::env::var("VKD3D_CONFIG").unwrap_or_default();
    let Some(config) = vkd3d_app_cache_config(true, true, blobs_on(), &existing) else {
        return;
    };
    // SAFETY: on Windows the standard library sets the variable under its
    // own lock with SetEnvironmentVariableW, which is safe to call while
    // other threads run; nothing holds a pointer into the environment.
    unsafe { std::env::set_var("VKD3D_CONFIG", &config) };
    tracing::info!(
        config,
        "vkd3d-proton: keeps compiled pipelines in their cached blobs, not in a cache of its own"
    );
}

/// Host pipelines made, and created from their blobs, since the start.
pub(crate) static MADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);

/// The pipeline creations running now: thread, what (load, make), the
/// pipeline, and since when (`crate::host::now_us`).
static CALLS: Mutex<Vec<(u32, &'static str, String, u64)>> = Mutex::new(Vec::new());

thread_local! {
    /// The pipeline this thread is making (its shaders), for [`CALLS`].
    static LABEL: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Names the pipeline this thread makes next: its shaders.
pub(crate) fn label(text: String) {
    LABEL.with(|l| *l.borrow_mut() = text);
}

/// The pipeline this thread is making ([`label`]).
fn label_now() -> String {
    LABEL.with(|l| l.borrow().clone())
}

/// A creation of this thread, listed in [`CALLS`] until dropped.
struct Call(u32, u64, #[allow(dead_code)] larp_tracy::Zone);

fn call(what: &'static str, name: &str) -> Call {
    let (thread, since) = (crate::host::thread_id(), crate::host::now_us());
    let label = LABEL.with(|l| l.borrow().clone());
    let zone = larp_tracy::Zone::at(match what {
        "load" => larp_tracy::location!("pipeline: load"),
        _ => larp_tracy::location!("pipeline: create"),
    });
    zone.text(format_args!("{label}"));
    CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((thread, what, format!("{name} {label}"), since));
    Call(thread, since, zone)
}

impl Drop for Call {
    fn drop(&mut self) {
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|c| (c.0, c.3) != (self.0, self.1));
    }
}

/// For the report when the host device is removed: the pipeline creations
/// running at that moment.
pub(crate) fn removal_note() -> String {
    use std::fmt::Write;
    let now = crate::host::now_us();
    let mut text = String::from("pipelines: ");
    let calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
    if calls.is_empty() {
        text.push_str("no creation running");
    }
    for (i, (thread, what, name, since)) in calls.iter().enumerate() {
        let _ = write!(
            text,
            "{}{what} of {name} running for {:.1} ms on thread {thread}",
            if i == 0 { "" } else { ", " },
            now.saturating_sub(*since) as f64 / 1000.0
        );
    }
    text
}

/// A pipeline's name on disk: the hash of what its host
/// description holds.
pub(crate) fn name(kind: &str, root: &[u8], code: &[&[u8]], state: &str) -> String {
    let mut h = blake3::Hasher::new();
    for part in [kind.as_bytes(), root].into_iter().chain(code.iter().copied()).chain([state.as_bytes()]) {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex()[..32].to_owned()
}

/// The entry's file for the pipeline named `name` ([`name`], 32 hex
/// digits).
fn path_of(dir: &Path, name: &str) -> PathBuf {
    let split = name.len().min(2);
    dir.join(&name[..split]).join(&name[split..])
}

/// An entry's header: [`TAG`], the blob's length (u64, little-endian) and
/// the first 16 bytes of its blake3 hash; the blob follows.
const TAG: &[u8; 8] = b"VICBLOB1";
const HEADER: usize = 8 + 8 + 16;

fn header(blob: &[u8]) -> [u8; HEADER] {
    let mut header = [0u8; HEADER];
    header[..8].copy_from_slice(TAG);
    header[8..16].copy_from_slice(&(blob.len() as u64).to_le_bytes());
    header[16..].copy_from_slice(&blake3::hash(blob).as_bytes()[..16]);
    header
}

/// Which pipelines [`unless_on_disk`] / [`unless_on_disk_any`] pass over when
/// their blob is already on disk or queued for the writer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WarmScope {
    Off,
    /// Only non-compute pipelines (default `larp run` startup warmup).
    NonCompute,
    /// Every pipeline kind including compute (offline `larp warm`).
    All,
}

thread_local! {
    /// This thread makes a pipeline only for its blob ([`unless_on_disk`]),
    /// and whether [`pipeline`] passed one over because it had one.
    static WARMING: std::cell::Cell<(WarmScope, bool)> = const { std::cell::Cell::new((WarmScope::Off, false)) };
    /// This thread is making a pipeline a title thread waited for
    /// ([`in_play`]).
    static IN_PLAY_NOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The name of the pipeline [`pipeline`] was last asked for on this
    /// thread ([`take_last_name`]).
    static LAST_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The name on disk of the pipeline [`pipeline`] was last asked for on this
/// thread, made, loaded or passed over, taken (so `None` until it is asked
/// for another): what `super::manifest` keeps against a title pipeline's key.
pub(crate) fn take_last_name() -> Option<String> {
    LAST_NAME.with(|name| name.borrow_mut().take())
}

/// The folder this run's blobs are kept in: `None` with the blobs off
/// ([`blobs_on`]), without a cache folder, or with blobs kept in process.
pub(crate) fn entries_dir() -> Option<&'static Path> {
    store()?.entries.as_deref()
}

/// Whether the blob named `name` is queued for the writer or on disk
/// ([`Store::on_disk`]): what [`unless_on_disk`] passes a pipeline over for.
pub(crate) fn on_disk(name: &str) -> bool {
    store().is_some_and(|store| store.on_disk(name))
}

/// Restores a thread's prior `WARMING` state even if the wrapped closure unwinds.
struct Reset((WarmScope, bool));

impl Drop for Reset {
    fn drop(&mut self) {
        WARMING.set(self.0);
    }
}

/// `make`'s result and whether it was passed over: with `warming`, a
/// pipeline [`pipeline`] is asked for on this thread
/// meanwhile is not created if its entry is on disk or queued for the
/// writer ([`Store::on_disk`]); `make` then sees the creation fail, and says
/// nothing of it ([`passed_over`]). For a pipeline made at the menu for
/// its blob alone (`super::make`): at a start after the first, every one.
pub(crate) fn unless_on_disk<T>(warming: bool, make: impl FnOnce() -> T) -> (T, bool) {
    let scope = if warming { WarmScope::NonCompute } else { WarmScope::Off };
    let _reset = Reset(WARMING.replace((scope, false)));
    let made = make();
    let (_, passed) = WARMING.get();
    (made, passed)
}

/// Like [`unless_on_disk`], but also passes over compute pipelines when their
/// blob is already on disk or queued for the writer (offline `larp warm`, where
/// no pipeline stays resident in memory).
pub(crate) fn unless_on_disk_any<T>(make: impl FnOnce() -> T) -> (T, bool) {
    let _reset = Reset(WARMING.replace((WarmScope::All, false)));
    let made = make();
    let (_, passed) = WARMING.get();
    (made, passed)
}

/// Whether this thread is currently making a pipeline a title thread waited for
/// ([`in_play`]).
fn in_play_now() -> bool {
    IN_PLAY_NOW.with(std::cell::Cell::get)
}

/// Whether [`pipeline`] passed over the creation it was last asked for on
/// this thread ([`unless_on_disk`]): not a failure, and not to be tried
/// another way.
#[allow(dead_code)]
pub(crate) fn passed_over() -> bool {
    WARMING.get().1
}

/// Runs `f` counting the pipelines it creates as in play: made by a title
/// thread that waited for them ([`super::make::wait_for`]).
pub(crate) fn in_play<R>(f: impl FnOnce() -> R) -> R {
    /// Puts the thread's earlier state back, also if `f` unwinds.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            IN_PLAY_NOW.with(|now| now.set(self.0));
        }
    }
    let _restore = Restore(IN_PLAY_NOW.with(|now| now.replace(true)));
    f()
}

/// Counts a creation towards the in-play split when this thread is in
/// [`in_play`]: with its blob or compiled without one, and the time in the
/// driver's creation call.
fn note_in_play(from_blob: bool, driver: Duration) {
    if in_play_now() {
        count_creation(from_blob, driver);
    } else {
        super::make::worker_creation(from_blob, driver);
    }
}

// A worker's successful creation is consumed once by its first overlapping waiter.
pub(super) fn count_creation(from_blob: bool, driver: Duration) {
    let counts = if from_blob {
        &COUNTS.in_play_from_blob
    } else {
        &COUNTS.in_play_compiled
    };
    counts.add(driver);
}

/// A validated cached blob payload: borrowed in place from a disk read's
/// `Vec<u8>` without a second copy, or shared from the in-memory pending map.
enum Blob {
    Shared(Arc<[u8]>),
    /// The complete validated file read from disk, including its [`HEADER`].
    Disk(Vec<u8>),
}

impl Blob {
    fn payload(&self) -> &[u8] {
        match self {
            Self::Shared(bytes) => bytes,
            Self::Disk(bytes) => &bytes[HEADER..],
        }
    }
}

fn validated_payload(bytes: &[u8]) -> Option<&[u8]> {
    let whole = bytes.len() > HEADER
        && &bytes[..8] == TAG
        && u64::from_le_bytes(bytes[8..16].try_into().unwrap_or_default()) == (bytes.len() - HEADER) as u64
        && bytes[16..HEADER] == blake3::hash(&bytes[HEADER..]).as_bytes()[..16];
    whole.then(|| &bytes[HEADER..])
}

/// What [`read`] found for a pipeline.
enum Found {
    /// The host's blob.
    Blob(Blob),
    /// No entry.
    Absent,
    /// An entry that is short, of another tag or whose hash does not match.
    Damaged,
}

impl Found {
    fn from_disk(bytes: Vec<u8>) -> Self {
        if validated_payload(&bytes).is_some() {
            Self::Blob(Blob::Disk(bytes))
        } else {
            Self::Damaged
        }
    }
}

/// The entry named `name`: still in the writer's queue, or on disk.
fn read(store: &Store, name: &str) -> Found {
    let _lookup = stage(Stage::Lookup);
    if let Some(blob) = store.lock_pending(name).get(name) {
        blob_state("pending", None);
        return Found::Blob(Blob::Shared(blob.clone()));
    }
    let Some(dir) = &store.entries else { return Found::Absent };
    let _zone = larp_tracy::zone!("pipeline blob: read");
    let began = Instant::now();
    let bytes = std::fs::read(path_of(dir, name));
    let found = match bytes {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            store.on_disk.remove(name);
            Found::Absent
        }
        Err(_) => {
            store.on_disk.remove(name);
            Found::Damaged
        }
        Ok(bytes) => {
            let verify = stage(Stage::Verify);
            let parsed = Found::from_disk(bytes);
            drop(verify);
            if matches!(parsed, Found::Blob(_)) {
                blob_state("disk", None);
            } else {
                store.on_disk.remove(name);
            }
            parsed
        }
    };
    COUNTS.read.add(began.elapsed());
    found
}

/// A time measured many times: how many, the total and the longest, in
/// microseconds.
struct Timed([AtomicU64; 3]);

impl Timed {
    const fn new() -> Timed {
        Timed([const { AtomicU64::new(0) }; 3])
    }

    fn add(&self, took: Duration) {
        let us = took.as_micros() as u64;
        self.0[0].fetch_add(1, Relaxed);
        self.0[1].fetch_add(us, Relaxed);
        self.0[2].fetch_max(us, Relaxed);
    }

    fn n(&self) -> u64 {
        self.0[0].load(Relaxed)
    }

    /// "<n> in <total> ms, longest <longest> ms".
    fn text(&self) -> String {
        let ms = |i: usize| self.0[i].load(Relaxed) as f64 / 1e3;
        format!("{} in {:.1} ms, longest {:.1} ms", self.n(), ms(1), ms(2))
    }
}

/// The kinds of pipeline [`pipeline`] is given.
const KINDS: [&str; 3] = ["compute", "graphics", "mesh"];

struct Counts {
    /// Pipelines whose entry was not on disk, was damaged, or was refused
    /// by the host (and created without it).
    absent: AtomicU64,
    damaged: AtomicU64,
    /// Entries written, and their bytes (header included); writes that
    /// failed; `GetCachedBlob` calls that failed.
    written: AtomicU64,
    written_bytes: AtomicU64,
    write_failed: AtomicU64,
    blob_failed: AtomicU64,
    /// Entries in the writer's queue now, and the most at once.
    queue: AtomicU64,
    queue_peak: AtomicU64,
    write: Timed,
    get_blob: Timed,
    read: Timed,
    /// Creation by kind ([`KINDS`]): with a blob (accepted), and without.
    with_blob: [Timed; 3],
    without: [Timed; 3],
    /// Creation a title thread waited for, including workers: with its
    /// blob, and compiled without one.
    in_play_from_blob: Timed,
    in_play_compiled: Timed,
    /// The bytes of the blobs pipelines were created with, by kind: what a
    /// pipeline kept alive holds on the host's side is about its blob.
    blob_bytes: [AtomicU64; 3],
}

static COUNTS: Counts = Counts {
    absent: AtomicU64::new(0),
    damaged: AtomicU64::new(0),
    written: AtomicU64::new(0),
    written_bytes: AtomicU64::new(0),
    write_failed: AtomicU64::new(0),
    blob_failed: AtomicU64::new(0),
    queue: AtomicU64::new(0),
    queue_peak: AtomicU64::new(0),
    write: Timed::new(),
    get_blob: Timed::new(),
    read: Timed::new(),
    with_blob: [const { Timed::new() }; 3],
    without: [const { Timed::new() }; 3],
    in_play_from_blob: Timed::new(),
    in_play_compiled: Timed::new(),
    blob_bytes: [const { AtomicU64::new(0) }; 3],
};

/// In-play creations of one kind (with a blob or compiled without one), with
/// the time in the driver's creation call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InPlay {
    pub(crate) n: u64,
    pub(crate) total_ms: f64,
    pub(crate) longest_ms: f64,
}

/// In-play creations from their blob and compiled without one ([`in_play`]).
pub(crate) fn in_play_counts() -> (InPlay, InPlay) {
    let one = |timed: &Timed| InPlay {
        n: timed.n(),
        total_ms: timed.0[1].load(Relaxed) as f64 / 1e3,
        longest_ms: timed.0[2].load(Relaxed) as f64 / 1e3,
    };
    (one(&COUNTS.in_play_from_blob), one(&COUNTS.in_play_compiled))
}

/// Blobs the host refused at creation, by result code.
static REFUSED: Mutex<BTreeMap<i32, u64>> = Mutex::new(BTreeMap::new());

/// Pipelines not created because their entry was there ([`unless_on_disk`])
/// and nothing asked for them: counted by `super::make` once released, so one
/// a draw asked for meanwhile, and that is made after all, is not counted.
pub(crate) static PASSED_OVER: AtomicU64 = AtomicU64::new(0);

/// Minimum free physical RAM (2.5 GiB) before background Intel IGC compiles wait.
const IGC_MIN_FREE_BYTES: u64 = 2560 << 20;

/// Leaf gate limiting concurrent Intel Windows driver (`igc-default64.dll`)
/// pipeline compilations. Never nested with `QUEUE_GATE`, `store.pending`, or `WRITER`.
static IGC_GATE: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// Number of threads currently waiting to acquire an Intel IGC permit on [`IGC_GATE`].
static IGC_WAITERS: AtomicUsize = AtomicUsize::new(0);

/// Monotonic sequence bumped on every Intel IGC permit grant or release so the
/// offline warm watchdog can distinguish live permit handoffs from a genuine hang.
static IGC_GATE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns how many threads are currently blocked waiting on [`IGC_GATE`].
#[cfg(test)]
pub(crate) fn igc_waiters() -> usize {
    IGC_WAITERS.load(Acquire)
}

/// Returns the current [`IGC_GATE`] permit grant/release sequence counter.
pub(crate) fn igc_gate_seq() -> u64 {
    IGC_GATE_SEQ.load(Acquire)
}

/// Wakes threads waiting on [`IGC_GATE`] so cancelled offline warm workers can exit cleanly.
pub(crate) fn wake_igc_waiters() {
    let (lock, cvar) = &IGC_GATE;
    let _active = lock.lock().unwrap_or_else(|e| e.into_inner());
    cvar.notify_all();
}

/// Concurrent Intel IGC compile cap scaled by installed physical RAM (GiB).
fn intel_igc_limit_for(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(0..=16) => 3,
        Some(17..=24) => 4,
        _ => 6,
    }
}

/// Installed physical RAM in GiB (rounded down), or `None` if unavailable.
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a zeroed MEMORYSTATUSEX with `dwLength` initialized to its exact size.
    let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `mem` lives through the call.
    if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 && mem.ullTotalPhys > 0 {
        Some(mem.ullTotalPhys >> 30)
    } else {
        None
    }
}

/// Effective IGC compile cap (`0` = unlimited on AMD/NVIDIA/Wine).
fn intel_igc_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        if !crate::host::is_intel() {
            return 0;
        }
        let ram_gib = total_ram_gib();
        let limit = intel_igc_limit_for(ram_gib);
        tracing::info!(
            limit,
            ram_gib = ?ram_gib,
            min_free_mb = IGC_MIN_FREE_BYTES >> 20,
            "pipeline blobs: Intel IGC compile gate enabled"
        );
        limit
    })
}

fn igc_policy(limit: usize, offline: bool) -> (usize, u64) {
    if offline && limit != 0 {
        (usize::MAX, 1536 << 20)
    } else {
        (limit, IGC_MIN_FREE_BYTES)
    }
}

#[test]
fn offline_workers_only_back_off_under_pressure() {
    for limit in [3, 4, 6] {
        assert_eq!(igc_policy(limit, false), (limit, IGC_MIN_FREE_BYTES));
        assert_eq!(igc_policy(limit, true), (usize::MAX, 1536 << 20));
    }
    assert_eq!(igc_policy(0, true).0, 0);
}

/// Whether pipeline creation should stop because offline warm was cancelled,
/// process shutdown began, or fatal device removal was latched.
pub(crate) fn create_cancelled() -> bool {
    super::warm::offline_cancelled()
        || crate::host::ending_latched()
        || crate::host::is_shutting_down()
}

/// RAII permit acquired around `Create*PipelineState` on Intel GPUs.
///
/// Forward-progress invariant: background compiles only wait on memory pressure
/// while `active > 0`, so an in-flight `Drop` always decrements and wakes waiters.
/// Waiters also observe offline warm cancellation, process shutdown, and fatal
/// device removal, and wake via [`wake_igc_waiters`].
pub(super) struct IgcPermit(bool);

fn acquire_gate(
    gate: &(Mutex<usize>, Condvar),
    waiters: &AtomicUsize,
    seq: &AtomicU64,
    limit: usize,
    foreground: bool,
    memory_short: impl Fn() -> bool,
    cancelled: impl Fn() -> bool,
) -> bool {
    if cancelled() {
        return false;
    }
    if limit == 0 {
        return true;
    }
    let _wait_slot = super::warm::enter_permit_wait();
    struct WaiterGuard<'a>(&'a AtomicUsize, bool);
    impl Drop for WaiterGuard<'_> {
        fn drop(&mut self) {
            if self.1 {
                self.0.fetch_sub(1, Release);
            }
        }
    }
    let (lock, cvar) = gate;
    let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut waiting = WaiterGuard(waiters, false);
    while *active >= limit || (!foreground && *active > 0 && memory_short()) {
        if cancelled() {
            return false;
        }
        if !waiting.1 {
            waiting.0.fetch_add(1, Release);
            waiting.1 = true;
        }
        active = cvar.wait(active).unwrap_or_else(|e| e.into_inner());
    }
    drop(waiting);
    if cancelled() {
        return false;
    }
    *active += 1;
    seq.fetch_add(1, Release);
    drop(active);
    drop(_wait_slot);
    true
}

fn release_gate(gate: &(Mutex<usize>, Condvar), seq: &AtomicU64) {
    let (lock, cvar) = gate;
    let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
    *active = active.saturating_sub(1);
    seq.fetch_add(1, Release);
    drop(active);
    cvar.notify_all();
}

impl IgcPermit {
    fn acquire() -> Option<Self> {
        // Only offline warm uses unless_on_disk_any (WarmScope::All).
        let offline = matches!(WARMING.get().0, WarmScope::All);
        let (limit, minimum) = igc_policy(intel_igc_limit(), offline);
        Self::acquire_with(
            limit,
            !offline && in_play_now(),
            || crate::host::available_physical_ram().is_some_and(|avail| avail < minimum),
            create_cancelled,
        )
    }

    fn acquire_with(
        limit: usize,
        foreground: bool,
        memory_short: impl Fn() -> bool,
        cancelled: impl Fn() -> bool,
    ) -> Option<Self> {
        if !acquire_gate(
            &IGC_GATE,
            &IGC_WAITERS,
            &IGC_GATE_SEQ,
            limit,
            foreground,
            memory_short,
            cancelled,
        ) {
            return None;
        }
        Some(Self(limit != 0))
    }

    #[cfg(test)]
    pub(super) fn acquire_for_test(
        limit: usize,
        foreground: bool,
        memory_short: impl Fn() -> bool,
    ) -> Option<Self> {
        Self::acquire_with(limit, foreground, memory_short, super::warm::offline_cancelled)
    }
}

impl Drop for IgcPermit {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        release_gate(&IGC_GATE, &IGC_GATE_SEQ);
    }
}

/// `HRESULT_FROM_WIN32(ERROR_COMMITMENT_LIMIT)` (`0x800705AF`, Win32 error 1455).
pub(crate) const ERROR_COMMITMENT_LIMIT_HR: HRESULT = HRESULT(0x8007_05AFu32 as i32);

/// Whether an HRESULT directly indicates D3D12 device loss / removal.
pub(crate) fn is_device_lost_code(code: HRESULT) -> bool {
    matches!(
        code,
        DXGI_ERROR_DEVICE_REMOVED
            | DXGI_ERROR_DEVICE_HUNG
            | DXGI_ERROR_DEVICE_RESET
            | DXGI_ERROR_DRIVER_INTERNAL_ERROR
    )
}

/// Whether an HRESULT indicates transient/host memory or pagefile commitment exhaustion.
pub(crate) fn is_oom_code(code: HRESULT) -> bool {
    code == E_OUTOFMEMORY || code == ERROR_COMMITMENT_LIMIT_HR
}

/// Typed pipeline creation outcome separating cancellation, device loss, and OOM from generic refusal.
#[derive(Debug)]
pub(crate) enum CreateOutcome<T> {
    Ok(T),
    PassedOver,
    Cancelled,
    DeviceRemoved(windows::core::Error),
    OutOfMemory(windows::core::Error),
    OtherError(windows::core::Error),
}

/// Classifies a D3D12 pipeline / root-signature creation error using `GetDeviceRemovedReason()`.
/// On a removed device (`removed_reason() != S_OK`), even `E_OUTOFMEMORY` classifies as
/// [`CreateOutcome::DeviceRemoved`] so callers never reclaim or retry on a dead device.
pub(crate) fn classify_create_error<T>(
    error: windows::core::Error,
    removed_reason: impl FnOnce() -> windows::core::Result<()>,
) -> CreateOutcome<T> {
    if is_device_lost_code(error.code()) {
        return CreateOutcome::DeviceRemoved(error);
    }
    match removed_reason() {
        Ok(()) => {
            if is_oom_code(error.code()) {
                CreateOutcome::OutOfMemory(error)
            } else {
                CreateOutcome::OtherError(error)
            }
        }
        Err(reason) if is_device_lost_code(reason.code()) => CreateOutcome::DeviceRemoved(reason),
        Err(reason) => {
            tracing::debug!(
                creation_error = %error,
                removal_reason = %reason,
                "pipeline creation: reporting non-S_OK device removal reason as DXGI_ERROR_DEVICE_REMOVED"
            );
            CreateOutcome::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED.into())
        }
    }
}

thread_local! {
    static IN_RECLAIM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct ReclaimGuard;

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        IN_RECLAIM.with(|in_reclaim| in_reclaim.set(false));
    }
}

/// Runs `reclaim` only when this thread is not already inside a reclaim pass.
fn run_non_reentrant_reclaim(reclaim: impl FnOnce() -> u64) -> Option<u64> {
    let entered = IN_RECLAIM.with(|in_reclaim| {
        if in_reclaim.get() {
            false
        } else {
            in_reclaim.set(true);
            true
        }
    });
    if !entered {
        return None;
    }
    let _guard = ReclaimGuard;
    Some(reclaim())
}

/// Non-reentrant emergency reclaim pass executed at most once per creation
/// request after healthy-device OOM (`0x8007000E` / `0x800705AF`).
/// Trims empty card heaps, drains already-completed retired resources (`#2246`
/// in-flight items untouched), reaps evicted held resources, and trims idle
/// upload staging arenas. Never touches `keep_command_memory` or holds any pool
/// mutex across drops.
fn emergency_reclaim() {
    static RECLAIM_LOCK: Mutex<Option<Instant>> = Mutex::new(None);
    const MIN_GAP: Duration = Duration::from_millis(50);
    let _ = run_non_reentrant_reclaim(|| {
        let mut last = RECLAIM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|at| at.elapsed() < MIN_GAP) {
            return 0;
        }
        let heaps = crate::heaps::trim_for_watch();
        crate::host::drain_retired();
        crate::resource::reap_evicted_held();
        let finished = crate::host::finished();
        let now = crate::host::now_ms();
        crate::shadow::trim_uploads(finished, now);
        crate::heapfeed::trim_uploads(finished, now);
        *last = Some(Instant::now());
        tracing::warn!(
            freed_empty_heaps = heaps,
            "pipeline blobs: emergency OOM reclaim completed before bounded retry"
        );
        heaps
    });
}

/// The pipeline named `name`, of `kind`: by `create` with its cached blob
/// if there is one, else (or if the host refuses it) by `create(None)`,
/// carrying typed creation outcomes (`Ok` / `PassedOver` / `Cancelled` /
/// `DeviceRemoved` / `OutOfMemory` / `OtherError`) and sharing at most one
/// bounded OOM reclaim + retry across the entire creation request (`reclaimed`).
pub(crate) fn pipeline_outcome(
    name: &str,
    kind: &str,
    device: &ID3D12Device,
    reclaimed: &mut bool,
    create: impl Fn(Option<&[u8]>) -> windows::core::Result<ID3D12PipelineState>,
) -> CreateOutcome<ID3D12PipelineState> {
    pipeline_in_outcome_with(
        if enabled_for(kind == "compute") { store() } else { None },
        name,
        kind,
        reclaimed,
        create_cancelled,
        IgcPermit::acquire,
        |cached| super::warm::driver_call(|| create(cached)),
        cached_blob,
        // SAFETY: plain query on a live D3D12 device.
        || unsafe { device.GetDeviceRemovedReason() },
        emergency_reclaim,
    )
}

/// Legacy `Result` adapter over [`pipeline_in_outcome`] used by existing tests.
#[cfg(test)]
fn pipeline_in<T>(
    store: Option<&Store>,
    name: &str,
    kind: &str,
    create: impl Fn(Option<&[u8]>) -> windows::core::Result<T>,
    cached_blob: impl FnOnce(&T) -> windows::core::Result<Arc<[u8]>>,
) -> windows::core::Result<T> {
    let mut reclaimed = false;
    match pipeline_in_outcome(
        store,
        name,
        kind,
        &mut reclaimed,
        create,
        cached_blob,
        || Ok(()),
        || {},
    ) {
        CreateOutcome::Ok(pso) => Ok(pso),
        CreateOutcome::PassedOver | CreateOutcome::Cancelled => {
            Err(windows::Win32::Foundation::E_ABORT.into())
        }
        CreateOutcome::DeviceRemoved(e)
        | CreateOutcome::OutOfMemory(e)
        | CreateOutcome::OtherError(e) => Err(e),
    }
}

#[cfg(test)]
fn pipeline_in_outcome<T>(
    store: Option<&Store>,
    name: &str,
    kind: &str,
    reclaimed: &mut bool,
    create: impl Fn(Option<&[u8]>) -> windows::core::Result<T>,
    cached_blob: impl FnOnce(&T) -> windows::core::Result<Arc<[u8]>>,
    removed_reason: impl Fn() -> windows::core::Result<()>,
    reclaim: impl FnMut(),
) -> CreateOutcome<T> {
    pipeline_in_outcome_with(
        store,
        name,
        kind,
        reclaimed,
        || false,
        || Some(()),
        create,
        cached_blob,
        removed_reason,
        reclaim,
    )
}

#[allow(clippy::too_many_arguments)]
fn pipeline_in_outcome_with<T, P>(
    store: Option<&Store>,
    name: &str,
    kind: &str,
    reclaimed: &mut bool,
    cancelled: impl Fn() -> bool,
    acquire_permit: impl Fn() -> Option<P>,
    create: impl Fn(Option<&[u8]>) -> windows::core::Result<T>,
    cached_blob: impl FnOnce(&T) -> windows::core::Result<Arc<[u8]>>,
    removed_reason: impl Fn() -> windows::core::Result<()>,
    mut reclaim: impl FnMut(),
) -> CreateOutcome<T> {
    if cancelled() {
        return CreateOutcome::Cancelled;
    }
    LAST_NAME.with(|last| *last.borrow_mut() = Some(name.to_owned()));
    let scope = WARMING.get().0;
    let skip_on_disk = match scope {
        WarmScope::Off => false,
        WarmScope::NonCompute => kind != "compute",
        WarmScope::All => true,
    };
    if skip_on_disk && store.is_some_and(|store| store.on_disk(name)) {
        WARMING.set((scope, true));
        return CreateOutcome::PassedOver;
    }
    let kind = KINDS.iter().position(|&k| k == kind).unwrap_or(KINDS.len() - 1);
    let began = Instant::now();
    let record_loaded = |driver: Duration, blob_len: usize| {
        COUNTS.with_blob[kind].add(driver);
        note_in_play(true, driver);
        COUNTS.blob_bytes[kind].fetch_add(blob_len as u64, Relaxed);
        LOADED.fetch_add(1, Relaxed);
        crate::host::trail(|| {
            format!(
                "pipeline blobs: created {} from its blob in {:.1} ms",
                label_now(),
                began.elapsed().as_secs_f64() * 1e3
            )
        });
    };
    let record_refused = |e: &windows::core::Error| {
        blob_state("refused", Some(e.code().0));
        let first = {
            let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
            let first = refused.is_empty();
            *refused.entry(e.code().0).or_default() += 1;
            first
        };
        if first {
            tracing::debug!(
                error = %e,
                "pipeline blobs: the host refused a cached blob (another driver, adapter or vkd3d-proton \
                 build, or a damaged blob), the pipeline is made without it and its entry replaced; the \
                 counts line has them by code"
            );
        }
        (format!("its blob refused: {e}"), true)
    };
    let run_driver = |stage_kind: Stage, call_kind: &'static str, cached: Option<&[u8]>| -> Result<(T, Duration), CreateOutcome<T>> {
        if cancelled() {
            return Err(CreateOutcome::Cancelled);
        }
        let Some(_permit) = acquire_permit() else {
            return Err(CreateOutcome::Cancelled);
        };
        if cancelled() {
            return Err(CreateOutcome::Cancelled);
        }
        let _stage = stage(stage_kind);
        let _call = call(call_kind, name);
        let created = Instant::now();
        match create(cached) {
            Ok(pso) => Ok((pso, created.elapsed())),
            Err(e) => {
                let classified = classify_create_error::<T>(e, &removed_reason);
                Err(match classified {
                    CreateOutcome::DeviceRemoved(err) => CreateOutcome::DeviceRemoved(err),
                    _ if cancelled() => CreateOutcome::Cancelled,
                    other => other,
                })
            }
        }
    };
    let (found, replace) = match store.map_or(Found::Absent, |store| read(store, name)) {
        Found::Blob(source) => {
            let blob = source.payload();
            match run_driver(Stage::Cached, "load", Some(blob)) {
                Ok((pso, driver)) => {
                    record_loaded(driver, blob.len());
                    return CreateOutcome::Ok(pso);
                }
                Err(CreateOutcome::Cancelled) => return CreateOutcome::Cancelled,
                Err(CreateOutcome::DeviceRemoved(err)) => {
                    // Device lost: blob is not at fault; preserve it and never retry.
                    return CreateOutcome::DeviceRemoved(err);
                }
                Err(CreateOutcome::OutOfMemory(err)) => {
                    if cancelled() {
                        return CreateOutcome::Cancelled;
                    }
                    // Healthy-device OOM: preserve valid cached disk blob (do not count
                    // refused or overwrite) and allow at most ONE shared reclaim+retry.
                    if *reclaimed {
                        return CreateOutcome::OutOfMemory(err);
                    }
                    *reclaimed = true;
                    reclaim();
                    if cancelled() {
                        return CreateOutcome::Cancelled;
                    }
                    match run_driver(Stage::Cached, "load", Some(blob)) {
                        Ok((pso, driver)) => {
                            record_loaded(driver, blob.len());
                            return CreateOutcome::Ok(pso);
                        }
                        Err(CreateOutcome::Cancelled) => return CreateOutcome::Cancelled,
                        Err(CreateOutcome::DeviceRemoved(err2)) => return CreateOutcome::DeviceRemoved(err2),
                        Err(CreateOutcome::OutOfMemory(err2)) => return CreateOutcome::OutOfMemory(err2),
                        Err(CreateOutcome::OtherError(err2)) => {
                            if cancelled() {
                                return CreateOutcome::Cancelled;
                            }
                            record_refused(&err2)
                        }
                        Err(CreateOutcome::Ok(_) | CreateOutcome::PassedOver) => unreachable!(),
                    }
                }
                Err(CreateOutcome::OtherError(err)) => {
                    if cancelled() {
                        return CreateOutcome::Cancelled;
                    }
                    record_refused(&err)
                }
                Err(CreateOutcome::Ok(_) | CreateOutcome::PassedOver) => unreachable!(),
            }
        }
        Found::Absent => {
            blob_state("absent", None);
            COUNTS.absent.fetch_add(1, Relaxed);
            ("no blob".to_owned(), false)
        }
        Found::Damaged => {
            blob_state("damaged", None);
            COUNTS.damaged.fetch_add(1, Relaxed);
            ("its blob damaged".to_owned(), true)
        }
    };
    let (pso, driver) = match run_driver(Stage::Uncached, "make", None) {
        Ok(made) => made,
        Err(CreateOutcome::Cancelled) => return CreateOutcome::Cancelled,
        Err(CreateOutcome::DeviceRemoved(err)) => return CreateOutcome::DeviceRemoved(err),
        Err(CreateOutcome::OutOfMemory(err)) => {
            if cancelled() {
                return CreateOutcome::Cancelled;
            }
            if *reclaimed {
                return CreateOutcome::OutOfMemory(err);
            }
            *reclaimed = true;
            reclaim();
            if cancelled() {
                return CreateOutcome::Cancelled;
            }
            match run_driver(Stage::Uncached, "make", None) {
                Ok(made) => made,
                Err(other) => return other,
            }
        }
        Err(CreateOutcome::OtherError(err)) => return CreateOutcome::OtherError(err),
        Err(CreateOutcome::Ok(_) | CreateOutcome::PassedOver) => unreachable!(),
    };
    COUNTS.without[kind].add(driver);
    note_in_play(false, driver);
    MADE.fetch_add(1, Relaxed);
    crate::host::trail(|| {
        format!(
            "pipeline blobs: made {} in {:.1} ms ({found})",
            label_now(),
            began.elapsed().as_secs_f64() * 1e3
        )
    });
    let Some(store) = store else { return CreateOutcome::Ok(pso) };
    if cancelled() {
        return CreateOutcome::Ok(pso);
    }
    let _persist = stage(Stage::Persist);
    let asked = Instant::now();
    let getting = larp_tracy::zone!("pipeline blob: get from the host");
    let blob = cached_blob(&pso);
    drop(getting);
    COUNTS.get_blob.add(asked.elapsed());
    match blob {
        Ok(blob) if !blob.is_empty() => keep(store, name, blob, replace),
        Ok(_) => {
            COUNTS.blob_failed.fetch_add(1, Relaxed);
        }
        Err(e) => {
            if COUNTS.blob_failed.fetch_add(1, Relaxed) == 0 {
                tracing::warn!(error = %e, "pipeline blobs: the host gave none for a pipeline, it is compiled again by the next run");
            }
        }
    }
    CreateOutcome::Ok(pso)
}

#[cfg(test)]
pub(super) fn simulate_creation(refuse: bool, delay: Duration) {
    let store = Store::new(Path::new(""), Scope::NativeWindows(None), 1024);
    keep(&store, "test", Arc::from([1u8]), false);
    pipeline_in(
        Some(&store),
        "test",
        "graphics",
        |blob| {
            std::thread::sleep(delay);
            if refuse && blob.is_some() {
                Err(windows::Win32::Foundation::E_FAIL.into())
            } else {
                Ok(())
            }
        },
        |_| Ok(Arc::from([2u8])),
    )
    .unwrap();
}

/// Converts a raw `ID3DBlob` pointer/length pair to a byte slice without UB.
///
/// Returns `&[]` when `ptr` is null, `len` is zero, or `len > isize::MAX as usize`.
///
/// # Safety
/// When `ptr` is non-null and `0 < len <= isize::MAX as usize`, `ptr` must be
/// valid for reads of `len` initialized bytes for the lifetime `'a`.
unsafe fn raw_blob_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 || len > isize::MAX as usize {
        return &[];
    }
    // SAFETY: checked non-null, non-zero, and within `isize::MAX`; caller
    // guarantees `ptr` points to `len` initialized bytes alive for `'a`.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: a live `ID3DBlob` owns its buffer bytes until it is released.
    unsafe { raw_blob_bytes(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }
}

fn cached_blob(pso: &ID3D12PipelineState) -> windows::core::Result<Arc<[u8]>> {
    // SAFETY: a live pipeline; the blob is copied out before it is released.
    let blob = unsafe { pso.GetCachedBlob()? };
    Ok(Arc::from(blob_bytes(&blob)))
}

/// Maximum unwritten blobs buffered ahead of the writer thread for background producers.
const MAX_QUEUED_BLOBS: usize = 256;
/// Maximum unwritten blob bytes (128 MiB) buffered ahead of the writer thread for background producers.
const MAX_QUEUED_BYTES: usize = 128 << 20;

/// Outstanding unwritten jobs reserved against [`QUEUE_GATE`].
struct QueueBudget {
    count: usize,
    bytes: usize,
}

/// Disjoint leaf lock bounding unwritten blobs queued for the writer thread.
/// Never nested with `store.pending`, `WRITER`, or `IGC_GATE`.
static QUEUE_GATE: (Mutex<QueueBudget>, Condvar) = (
    Mutex::new(QueueBudget { count: 0, bytes: 0 }),
    Condvar::new(),
);
static QUEUED_BYTES: AtomicU64 = AtomicU64::new(0);
static WRITER_NORMAL_PRIORITY: AtomicBool = AtomicBool::new(false);
static WRITER_ALIVE: AtomicBool = AtomicBool::new(false);
static WRITER: OnceLock<Option<Mutex<Sender<Job>>>> = OnceLock::new();

/// What the writer is given.
enum Job {
    /// An entry: written unless one is there already, or over it
    /// (`replace`: the one there was refused or damaged).
    Entry {
        dir: PathBuf,
        pending: Arc<Pending>,
        on_disk: Arc<OnDiskIndex>,
        name: String,
        blob: Arc<[u8]>,
        replace: bool,
        bytes: usize,
    },
    /// The list of the title's creations, and the counts' line after it.
    Created,
    /// Adjust the writer thread's Win32 priority (e.g. normal during offline warm).
    SetPriority(i32),
    /// Signals once every preceding job on the FIFO channel has finished.
    Flush(Arc<(Mutex<bool>, Condvar)>),
}

struct DeferredWrite {
    dir: PathBuf,
    pending: Arc<Pending>,
    on_disk: Arc<OnDiskIndex>,
    name: String,
    blob: Arc<[u8]>,
    replace: bool,
}

enum WriterWait {
    Normal,
    AfterDraw,
    Watching(Arc<super::make::Pending>),
    Held(DeferredWrite),
}

thread_local! {
    static WRITER_WAIT: RefCell<WriterWait> = const { RefCell::new(WriterWait::Normal) };
}

/// Runs a worker's pipeline creation so that if a draw/dispatch is waiting on
/// `p` (either popped as `requested` or asked while compiling) and the blob
/// writer queue is full, the worker holds the blob in thread-local storage,
/// lets `Pending::make` publish the PSO and wake waiters FIRST, and only THEN
/// waits for writer-queue space to persist the blob.
pub(super) fn publish_before_wait(p: &Arc<super::make::Pending>, requested: bool, make: impl FnOnce()) {
    let wait = if requested { WriterWait::AfterDraw } else { WriterWait::Watching(Arc::clone(p)) };
    publish_with(wait, make, |held| {
        enqueue_to_writer(
            &held.dir,
            &held.pending,
            &held.on_disk,
            &held.name,
            held.blob,
            held.replace,
            false,
        );
    });
}

/// Whether a draw/dispatch is currently waiting on the pipeline this worker
/// thread is compiling.
pub(super) fn draw_waiting() -> bool {
    WRITER_WAIT.with_borrow(|wait| match wait {
        WriterWait::AfterDraw => true,
        WriterWait::Watching(p) => p.first_request_frame().is_some(),
        WriterWait::Normal | WriterWait::Held(_) => false,
    })
}

fn publish_with(wait: WriterWait, make: impl FnOnce(), save: impl FnOnce(DeferredWrite)) {
    struct Restore(WriterWait);
    impl Drop for Restore {
        fn drop(&mut self) {
            WRITER_WAIT.replace(std::mem::replace(&mut self.0, WriterWait::Normal));
        }
    }
    let _restore = Restore(WRITER_WAIT.replace(wait));
    make();
    if let WriterWait::Held(held) = WRITER_WAIT.replace(WriterWait::Normal) {
        save(held);
    }
}

/// Attempts to reserve queue budget on `gate`.
/// Returns `true` if reserved (immediately or after waiting), or `false` if
/// `defer_if_full` is set and the queue is currently full while the writer is alive.
#[allow(clippy::too_many_arguments)]
fn admit_queue_budget(
    gate: &(Mutex<QueueBudget>, Condvar),
    queued_bytes: &AtomicU64,
    blob_bytes: usize,
    foreground: bool,
    defer_if_full: bool,
    max_count: usize,
    max_bytes: usize,
    writer_dead: impl Fn() -> bool,
) -> bool {
    let (lock, cvar) = gate;
    let mut budget = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !foreground {
        while budget.count >= max_count
            || (budget.count > 0 && budget.bytes.saturating_add(blob_bytes) > max_bytes)
        {
            if writer_dead() {
                break;
            }
            if defer_if_full {
                return false;
            }
            budget = cvar.wait(budget).unwrap_or_else(|e| e.into_inner());
        }
    }
    budget.count = budget.count.saturating_add(1);
    budget.bytes = budget.bytes.saturating_add(blob_bytes);
    queued_bytes.store(budget.bytes as u64, Relaxed);
    true
}

#[cfg(test)]
fn reserve_queue_budget(
    gate: &(Mutex<QueueBudget>, Condvar),
    queued_bytes: &AtomicU64,
    blob_bytes: usize,
    foreground: bool,
    max_count: usize,
    max_bytes: usize,
    writer_dead: impl Fn() -> bool,
) {
    let _ = admit_queue_budget(
        gate,
        queued_bytes,
        blob_bytes,
        foreground,
        false,
        max_count,
        max_bytes,
        writer_dead,
    );
}

fn writer_stopped(gate: &(Mutex<QueueBudget>, Condvar), alive: &AtomicBool) {
    let guard = gate.0.lock().unwrap_or_else(|e| e.into_inner());
    alive.store(false, Release);
    drop(guard);
    gate.1.notify_all();
}

fn release_queue_budget(
    gate: &(Mutex<QueueBudget>, Condvar),
    queued_bytes: &AtomicU64,
    blob_bytes: usize,
) {
    let (lock, cvar) = gate;
    let mut budget = lock.lock().unwrap_or_else(|e| e.into_inner());
    budget.count = budget.count.saturating_sub(1);
    budget.bytes = budget.bytes.saturating_sub(blob_bytes);
    queued_bytes.store(budget.bytes as u64, Relaxed);
    drop(budget);
    cvar.notify_all();
}

fn enqueue_to_writer(
    dir: &Path,
    pending: &Arc<Pending>,
    on_disk: &Arc<OnDiskIndex>,
    name: &str,
    blob: Arc<[u8]>,
    replace: bool,
    allow_defer: bool,
) {
    let blob_bytes = blob.len();
    let foreground = in_play_now();
    let defer_if_full = allow_defer && !foreground && draw_waiting();
    // Strict lock order: acquire and drop QUEUE_GATE BEFORE locking a pending
    // shard so a blocked producer can never deadlock with the writer's `forget()`.
    if !admit_queue_budget(
        &QUEUE_GATE,
        &QUEUED_BYTES,
        blob_bytes,
        foreground,
        defer_if_full,
        MAX_QUEUED_BLOBS,
        MAX_QUEUED_BYTES,
        || WRITER.get().is_some() && !WRITER_ALIVE.load(Acquire),
    ) {
        WRITER_WAIT.replace(WriterWait::Held(DeferredWrite {
            dir: dir.to_path_buf(),
            pending: Arc::clone(pending),
            on_disk: Arc::clone(on_disk),
            name: name.to_owned(),
            blob,
            replace,
        }));
        return;
    }
    {
        let _lock = stage(Stage::PendingLock);
        let mut shard = pending.shard(name).lock().unwrap_or_else(|e| e.into_inner());
        shard.insert(name.to_owned(), blob.clone());
    }
    COUNTS.queue_peak.fetch_max(COUNTS.queue.fetch_add(1, Relaxed) + 1, Relaxed);
    let sent_blob = blob.clone();
    if !send(Job::Entry {
        dir: dir.to_path_buf(),
        pending: Arc::clone(pending),
        on_disk: Arc::clone(on_disk),
        name: name.to_owned(),
        blob,
        replace,
        bytes: blob_bytes,
    }) {
        {
            let _lock = stage(Stage::PendingLock);
            let mut shard = pending.shard(name).lock().unwrap_or_else(|e| e.into_inner());
            if shard.get(name).is_some_and(|entry| Arc::ptr_eq(entry, &sent_blob)) {
                shard.remove(name);
            }
        }
        COUNTS.queue.fetch_sub(1, Relaxed);
        release_queue_budget(&QUEUE_GATE, &QUEUED_BYTES, blob_bytes);
    }
}

/// Publishes the blob for this process and, when scoped, for later runs;
/// with no folder for them, retained in process within a cap ([`retain`]).
fn keep(store: &Store, name: &str, blob: Arc<[u8]>, replace: bool) {
    let Some(dir) = &store.entries else {
        let mut retained = store.retained.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = store;
        retain_with(
            &mut s,
            &mut retained,
            name,
            blob,
            store.retained_cap,
            |s, k| s.lock_pending(k).remove(k).is_some(),
            |s, k, v| {
                s.lock_pending(&k).insert(k, v);
            },
        );
        return;
    };
    enqueue_to_writer(dir, &store.pending, &store.on_disk, name, blob, replace, true);
}

/// The entries given to the writer and not written yet.
pub(crate) fn queued_writes() -> u64 {
    COUNTS.queue.load(Relaxed)
}

/// Total unwritten blob bytes currently buffered ahead of the writer thread.
pub(crate) fn queued_bytes() -> u64 {
    QUEUED_BYTES.load(Relaxed)
}

/// Sets whether the blob writer thread runs at normal priority (during offline
/// `larp warm`) or below-normal priority (during gameplay).
pub(crate) fn set_writer_normal_priority(normal: bool) {
    WRITER_NORMAL_PRIORITY.store(normal, Relaxed);
    let priority = if normal {
        windows::Win32::System::Threading::THREAD_PRIORITY_NORMAL.0
    } else {
        windows::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL.0
    };
    if let Some(writer) = WRITER.get().and_then(Option::as_ref) {
        let _ = writer.lock().unwrap_or_else(|e| e.into_inner()).send(Job::SetPriority(priority));
    }
}

/// The most entries given to the writer and not written yet at once, since
/// the start.
pub(crate) fn queue_peak() -> u64 {
    COUNTS.queue_peak.load(Relaxed)
}

/// Removes a completed job's blob if a later job has not replaced it.
fn forget(pending: &Pending, name: &str, blob: &Arc<[u8]>) {
    let mut shard = pending.shard(name).lock().unwrap_or_else(|e| e.into_inner());
    if shard.get(name).is_some_and(|entry| Arc::ptr_eq(entry, blob)) {
        shard.remove(name);
    }
    COUNTS.queue.fetch_sub(1, Relaxed);
}

fn apply_writer_priority(priority: i32) {
    // SAFETY: a plain call on our own thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(priority));
    }
}

/// Sends `job` to the writer, started on first use; whether it went.
fn send(job: Job) -> bool {
    let writer = WRITER.get_or_init(|| {
        let (sender, jobs) = channel::<Job>();
        WRITER_ALIVE.store(true, Release);
        let spawned = std::thread::Builder::new().name("larp-pipeline-blobs".into()).spawn(move || {
            struct AliveGuard;
            impl Drop for AliveGuard {
                fn drop(&mut self) {
                    writer_stopped(&QUEUE_GATE, &WRITER_ALIVE);
                }
            }
            let _alive = AliveGuard;
            let initial_priority = if WRITER_NORMAL_PRIORITY.load(Relaxed) {
                windows::Win32::System::Threading::THREAD_PRIORITY_NORMAL.0
            } else {
                windows::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL.0
            };
            apply_writer_priority(initial_priority);
            for job in jobs {
                match job {
                    Job::Entry { dir, pending, on_disk, name, blob, replace, bytes } => {
                        if write(&dir, &name, &blob, replace) {
                            on_disk.insert(&name);
                        }
                        forget(&pending, &name, &blob);
                        release_queue_budget(&QUEUE_GATE, &QUEUED_BYTES, bytes);
                    }
                    Job::Created => {
                        save_created();
                        say("a save of the list");
                    }
                    Job::SetPriority(priority) => apply_writer_priority(priority),
                    Job::Flush(done) => {
                        let (lock, cvar) = &*done;
                        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        cvar.notify_all();
                    }
                }
            }
        });
        match spawned {
            Ok(_) => Some(Mutex::new(sender)),
            Err(e) => {
                WRITER_ALIVE.store(false, Release);
                tracing::warn!(error = %e, "pipeline blobs: no thread to write them, pipelines are not kept");
                None
            }
        }
    });
    writer
        .as_ref()
        .is_some_and(|sender| sender.lock().unwrap_or_else(|e| e.into_inner()).send(job).is_ok())
}

/// Writes the entry named `name` (the writer's thread): to a temporary
/// name beside it, renamed over it when whole. Returns whether a valid-sized
/// file is now present on disk at `path`.
fn write(dir: &Path, name: &str, blob: &[u8], replace: bool) -> bool {
    let _zone = larp_tracy::zone!("pipeline blob: write");
    let path = path_of(dir, name);
    if !replace && path.is_file() {
        return path.metadata().is_ok_and(|m| m.is_file() && m.len() > HEADER as u64);
    }
    let began = Instant::now();
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&header(blob))?;
            file.write_all(blob)
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    COUNTS.write.add(began.elapsed());
    match written {
        Ok(()) => {
            COUNTS.written.fetch_add(1, Relaxed);
            COUNTS.written_bytes.fetch_add((HEADER + blob.len()) as u64, Relaxed);
            true
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            if COUNTS.write_failed.fetch_add(1, Relaxed) == 0 {
                tracing::warn!(error = %e, path = %path.display(), "pipeline blobs: an entry was not written");
            }
            false
        }
    }
}

/// Called once a second by the host's sweep: at most
/// every 20 s, when the title created pipelines the list lacks or
/// entries were written since the last time, the writer appends to the
/// list and says the counts.
pub(crate) fn save_soon() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    if now < LAST.load(Relaxed) + 20_000 {
        return;
    }
    let written = COUNTS.written.load(Relaxed);
    if !super::created::waiting() && WRITTEN.load(Relaxed) == written {
        return;
    }
    LAST.store(now, Relaxed);
    WRITTEN.store(written, Relaxed);
    send(Job::Created);
}

/// At the end (`end_title`): waits up to 2 s for the
/// writer's queue to be written, then says the counts.
pub(crate) fn end() {
    let began = Instant::now();
    while COUNTS.queue.load(Relaxed) > 0 && began.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    say("the end");
}

/// Waits until every blob queued for the writer thread has been persisted to
/// disk (atomic temp write + rename), then logs the counts. Used by offline
/// `larp warm` so no compiled blob is lost at process exit. Returns promptly
/// if the writer thread is absent or exited/panicked.
pub(crate) fn flush_writes() {
    if WRITER.get().is_none() && COUNTS.queue.load(Relaxed) == 0 {
        say("offline warm");
        return;
    }
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    if !send(Job::Flush(done.clone())) {
        say("offline warm");
        return;
    }
    let (lock, cvar) = &*done;
    let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*finished && WRITER_ALIVE.load(Acquire) {
        let (guard, _) = cvar
            .wait_timeout(finished, Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner());
        finished = guard;
    }
    drop(finished);
    say("offline warm");
}

/// The counts' line, said `at` a save of the list, the end, or the
/// diagnostics report.
fn say(at: &str) {
    let refused = {
        let refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
        let n: u64 = refused.values().sum();
        let codes: Vec<String> = refused.iter().map(|(code, n)| format!("{n} with {:#x}", *code as u32)).collect();
        if codes.is_empty() { "0".to_owned() } else { format!("{n} ({})", codes.join(", ")) }
    };
    let by_kind = |timed: &[Timed; 3]| {
        KINDS.iter().zip(timed).map(|(kind, t)| format!("{kind} {}", t.text())).collect::<Vec<_>>().join("; ")
    };
    let blob_mb = KINDS
        .iter()
        .zip(&COUNTS.blob_bytes)
        .map(|(kind, b)| format!("{kind} {:.0}", b.load(Relaxed) as f64 / 1e6))
        .collect::<Vec<_>>()
        .join("; ");
    let loaded: u64 = COUNTS.with_blob.iter().map(Timed::n).sum();
    let made: u64 = COUNTS.without.iter().map(Timed::n).sum();
    tracing::debug!(
        at,
        loaded_with_blob = loaded,
        made_without = made,
        no_entry = COUNTS.absent.load(Relaxed),
        damaged = COUNTS.damaged.load(Relaxed),
        refused = %refused,
        written = COUNTS.written.load(Relaxed),
        written_mb = format_args!("{:.1}", COUNTS.written_bytes.load(Relaxed) as f64 / 1e6),
        write_failed = COUNTS.write_failed.load(Relaxed),
        no_blob_from_host = COUNTS.blob_failed.load(Relaxed),
        queue_now = COUNTS.queue.load(Relaxed),
        queue_peak = COUNTS.queue_peak.load(Relaxed),
        writes = %COUNTS.write.text(),
        get_cached_blob = %COUNTS.get_blob.text(),
        reads = %COUNTS.read.text(),
        create_with_blob = %by_kind(&COUNTS.with_blob),
        create_without = %by_kind(&COUNTS.without),
        blob_mb = %blob_mb,
        "pipeline blobs since the start: pipelines created with their blob and made without one (no entry \
         on disk, a damaged entry, or a blob the host refused, by result code), entries written by the writer \
         thread and their MB, its queue now and at most, and the times: writes, GetCachedBlob, reads, creation \
         with a blob and without by kind, and the MB of the blobs created with by kind"
    );
}

/// The diagnostics report's line (`copystat`).
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    say("the diagnostics report");
}
