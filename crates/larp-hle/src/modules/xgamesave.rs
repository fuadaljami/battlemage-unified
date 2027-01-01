//! XGameSave: the user's game saves, kept on the host under the title's
//! data directory, next to persistent local storage (`runtime::Title::
//! saves`), never in the cache. A provider is a folder per user and
//! service configuration, a container a folder in it.
//!
//! An update is all or nothing, as documented: each one writes a complete
//! new version of the container (`v<N>.new/`, unchanged blobs hard-linked
//! from the previous version), flushed to disk, and one directory rename
//! commits it (`v<N>`); the highest committed version is the container.
//! A crash leaves the old version or the new one, never a mix; leftovers
//! are removed on sight. Deleting a container renames it away first.
//!
//! Names are exact: a version's `manifest` holds the container's name, its
//! display name and the blob names (blob `i` is the file `i`), so case,
//! characters the host forbids, reserved device names and length never
//! reach a file name. Beside it, `blobs` holds the number of blob names
//! (u32 LE): a manifest that lost its tail can still parse, with fewer
//! names, and the count tells it from a whole one. Versions written before
//! the count have no `blobs` file and are read as before. A container's
//! folder is its name made safe (and shortened) plus a hash of the exact
//! name, so names differing only in case get different folders. Offline there is no cloud copy, so nothing
//! ever needs a sync.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CString, c_char, c_void};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use super::xasync::{self, AsyncBlock, E_INVALIDARG};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, text,
};
use super::{storage, xuser};
use crate::runtime;

mod layout;
mod order;
use layout::{
    BLOB_COUNT, MANIFEST, QUOTA, container_dir, file_name, legacy_name, linked, manifest,
    version_number,
};

pub const PROVIDER: Guid = Guid::new(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2],
);
/// As the title (2026) asks for it; every slot it calls takes
/// the public API's arguments in the same order as under the provider's
/// own id (older titles).
pub const IID_2026: Guid = Guid::new(
    0x1bff_f3af,
    0xf14a,
    0x40a3,
    [0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9],
);

pub static OBJECT: Object = Object::new("game save", &VTABLE);
pub const INTERFACES: &[Interface] =
    &[(PROVIDER, PROVIDER, &OBJECT), (PROVIDER, IID_2026, &OBJECT)];

// The public API's error codes.
pub const INVALID_CONTAINER_NAME: HRESULT = 0x8083_0001_u32 as i32;
pub const NO_ACCESS: HRESULT = 0x8083_0002_u32 as i32;
pub const OUT_OF_LOCAL_STORAGE: HRESULT = 0x8083_0003_u32 as i32;
pub const UPDATE_TOO_BIG: HRESULT = 0x8083_0005_u32 as i32;
pub const QUOTA_EXCEEDED: HRESULT = 0x8083_0006_u32 as i32;
pub const BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
pub const BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

/// Internal classification for Win32 `ERROR_ACCESS_DENIED` (5) and
/// `ERROR_SHARING_VIOLATION` (32): never returned across the public ABI;
/// always mapped to [`NO_ACCESS`] via [`public_hr`].
const OUT_OF_REACH: HRESULT = 0x8083_7FFF_u32 as i32;
const _: () = {
    assert!(OUT_OF_REACH != INVALID_CONTAINER_NAME);
    assert!(OUT_OF_REACH != NO_ACCESS);
    assert!(OUT_OF_REACH != OUT_OF_LOCAL_STORAGE);
    assert!(OUT_OF_REACH != UPDATE_TOO_BIG);
    assert!(OUT_OF_REACH != QUOTA_EXCEEDED);
    assert!(OUT_OF_REACH != BUFFER_TOO_SMALL);
    assert!(OUT_OF_REACH != BLOB_NOT_FOUND);
    assert!(OUT_OF_REACH != S_OK);
};
const WIN32_ERROR_ACCESS_DENIED: i32 = 5;
const WIN32_ERROR_SHARING_VIOLATION: i32 = 32;

fn is_out_of_reach_io(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(
            e.raw_os_error(),
            Some(WIN32_ERROR_ACCESS_DENIED | WIN32_ERROR_SHARING_VIOLATION)
        )
}

fn classify_io_hr(e: &std::io::Error) -> HRESULT {
    if e.kind() == std::io::ErrorKind::StorageFull {
        OUT_OF_LOCAL_STORAGE
    } else if is_out_of_reach_io(e) {
        OUT_OF_REACH
    } else {
        NO_ACCESS
    }
}

/// Maps internal error classifications (such as [`OUT_OF_REACH`]) to the
/// public XGameSave ABI error code ([`NO_ACCESS`]).
fn public_hr(hr: HRESULT) -> HRESULT {
    if hr == OUT_OF_REACH { NO_ACCESS } else { hr }
}

/// What one update may write in all, as documented.
const MAX_UPDATE: usize = 16 << 20;

/// One FIFO for synchronous access and accepted background commits.
/// The mutex protects admission and turn changes only, never disk I/O.
static SAVES: LazyLock<Arc<order::Order>> = LazyLock::new(Arc::default);

fn saves_lock() -> order::Turn<'static> {
    SAVES.enter()
}

/// Documented: the path part (up to the last `/`) letters, digits, `_` and
/// `/`; the file part letters, digits, `_`, `.` and `-`, not empty, not
/// ending in `.`, no `..`; 256 characters at most.
fn valid_container(name: &str) -> bool {
    let (path, file) = name.rsplit_once('/').unwrap_or(("", name));
    name.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
        && !file.is_empty()
        && !file.ends_with('.')
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A committed version of a container.
struct Version {
    dir: PathBuf,
    /// Includes occupied newer numbers whose version could not be read.
    highest: u64,
    name: String,
    display: String,
    /// Blob names; blob `i` is the file `i`.
    blobs: Vec<String>,
    /// Discovered sizes captured during manifest validation, in manifest order.
    blob_sizes: Vec<u64>,
}

impl Version {
    fn blob(&self, i: usize) -> PathBuf {
        self.dir.join(i.to_string())
    }

    fn sizes(&self) -> Vec<(String, u64)> {
        self.blobs
            .iter()
            .cloned()
            .zip(self.blob_sizes.iter().copied())
            .collect()
    }

    fn sizes_checked(&self) -> Result<Vec<(String, u64)>, HRESULT> {
        Ok(self.sizes())
    }
}

/// VIctory's recovery rule: establish a readable version before pruning
/// any older one. A broken newer directory keeps its number, not its priority.
/// Complete staged `v<N>.new` containers strictly newer than committed
/// versions (with absent `v<N>` target) are rescued only while holding
/// [`saves_lock`].
fn current(dir: &Path, saves: &order::Turn<'_>) -> std::io::Result<Option<Version>> {
    current_with_rename(dir, saves, |from, to| std::fs::rename(from, to))
}

fn current_with_rename<F>(
    dir: &Path,
    _saves: &order::Turn<'_>,
    mut rename_rescue: F,
) -> std::io::Result<Option<Version>>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let root = dir.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "save container has no root")
    })?;
    layout::validate_container_path(root, dir, false)?;
    let mut committed = Vec::new();
    let mut staged = Vec::new();
    let mut highest = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        let file = entry.file_name();
        let file = file.to_string_lossy();
        let meta = match std::fs::symlink_metadata(&entry_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if linked(&meta) {
            continue;
        }
        if let Some(n) = version_number(&file) {
            highest = highest.max(n);
            if meta.is_dir() {
                committed.push(n);
            }
        } else if let Some(n) = file.strip_suffix(".new").and_then(version_number)
            && meta.is_dir()
        {
            staged.push(n);
        }
    }
    staged.sort_unstable_by(|a, b| b.cmp(a));
    let mut failed_rescues: Vec<u64> = Vec::new();
    let mut rescue_err: Option<std::io::Error> = None;
    for &number in &staged {
        if number <= highest {
            continue;
        }
        let staged_path = dir.join(format!("v{number}.new"));
        let target_path = dir.join(format!("v{number}"));
        if layout::validate_container_path(root, &staged_path, false).is_err()
            || layout::validate_container_path(root, &target_path, true).is_err()
        {
            continue;
        }
        // Never overwrite an existing committed target (defense-in-depth beyond `number > highest`).
        match std::fs::symlink_metadata(&target_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => continue,
            Err(e) => return Err(e),
        }
        match layout::complete_manifest(&staged_path) {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(e) if is_out_of_reach_io(&e) => return Err(e),
            Err(_) => continue,
        }
        match rename_rescue(&staged_path, &target_path) {
            Ok(()) => {
                tracing::info!(
                    from = %staged_path.display(),
                    to = %target_path.display(),
                    "game save: rescued complete staged container"
                );
                highest = highest.max(number);
                committed.push(number);
                break;
            }
            Err(e) => {
                tracing::warn!(
                    from = %staged_path.display(),
                    to = %target_path.display(),
                    %e,
                    "game save: failed to rescue complete staged container; keeping earlier committed versions intact"
                );
                failed_rescues.push(number);
                if rescue_err.is_none()
                    || (!rescue_err.as_ref().is_some_and(is_out_of_reach_io) && is_out_of_reach_io(&e))
                {
                    rescue_err = Some(e);
                }
                continue;
            }
        }
    }
    committed.sort_unstable_by(|a, b| b.cmp(a));
    for (i, number) in committed.iter().enumerate() {
        let path = dir.join(format!("v{number}"));
        layout::validate_container_path(root, &path, false)?;
        let Some(layout::Manifest {
            name,
            display,
            blobs,
            blob_sizes,
        }) = layout::complete_manifest(&path)?
        else {
            continue;
        };
        for old in &committed[i + 1..] {
            let old_path = dir.join(format!("v{old}"));
            if layout::validate_container_path(root, &old_path, false).is_ok() {
                let _ = std::fs::remove_dir_all(&old_path);
            }
        }
        for &s in &staged {
            if failed_rescues.contains(&s) {
                continue;
            }
            let staged_path = dir.join(format!("v{s}.new"));
            if layout::validate_container_path(root, &staged_path, false).is_ok() {
                let _ = std::fs::remove_dir_all(&staged_path);
            }
        }
        // Account for preserved failed rescues so a subsequent `ApplyUpdate` stages past them
        // instead of colliding with or deleting an unrescued complete `.new` directory.
        let highest = failed_rescues.iter().copied().fold(highest, u64::max);
        return Ok(Some(Version {
            dir: path,
            highest,
            name,
            display,
            blobs,
            blob_sizes,
        }));
    }
    if let Some(err) = rescue_err {
        return Err(err);
    }
    if highest == 0 {
        for &s in &staged {
            let staged_path = dir.join(format!("v{s}.new"));
            if layout::validate_container_path(root, &staged_path, false).is_ok() {
                let _ = std::fs::remove_dir_all(&staged_path);
            }
        }
        Ok(None)
    } else {
        Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "no complete committed save version"))
    }
}

/// The version of container `name` in `dir`; none for a missing container
/// or another name that hashes alike.
fn current_named(
    dir: &Path,
    name: &str,
    saves: &order::Turn<'_>,
) -> std::io::Result<Option<Version>> {
    match current(dir, saves) {
        Ok(v) => Ok(v.filter(|v| v.name == name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Where a crash test stops the process (test builds only).
fn step() {
    #[cfg(test)]
    crash_tests::crash_point();
}

/// A blob of a new version: new data, or the previous version's file.
enum Source<'a> {
    Data(&'a [u8]),
    Kept(PathBuf),
}

/// Writes version `number` of the container in `dir` and commits it.
fn commit(
    dir: &Path,
    number: u64,
    name: &str,
    display: &str,
    blobs: &[(&str, Source<'_>)],
) -> std::io::Result<()> {
    let root = dir.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "save container has no root")
    })?;
    layout::validate_container_path(root, dir, true)?;
    let staged = dir.join(format!("v{number}.new"));
    let target = dir.join(format!("v{number}"));
    layout::validate_container_path(root, &staged, true)?;
    layout::validate_container_path(root, &target, true)?;
    if std::fs::symlink_metadata(&staged).is_ok() {
        std::fs::remove_dir_all(&staged)?;
    }
    std::fs::create_dir_all(&staged)?;
    layout::validate_container_path(root, &staged, false)?;
    let write = |path: PathBuf, data: &[u8]| -> std::io::Result<()> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(data)?;
        file.sync_all()
    };
    for (i, (_, source)) in blobs.iter().enumerate() {
        let path = staged.join(i.to_string());
        match source {
            Source::Data(data) => write(path, data)?,
            // Files are never changed in place, so sharing one is safe.
            Source::Kept(from) => std::fs::hard_link(from, &path)
                .or_else(|_| std::fs::copy(from, &path).map(drop))?,
        }
        step();
    }
    let names: Vec<&str> = blobs.iter().map(|(n, _)| *n).collect();
    write(staged.join(BLOB_COUNT), &(names.len() as u32).to_le_bytes())?;
    write(staged.join(MANIFEST), &manifest(name, display, &names))?;
    step();
    layout::validate_container_path(root, &target, true)?;
    std::fs::rename(&staged, &target)?;
    step();
    Ok(())
}

/// The containers under a provider's root, by exact name; containers in
/// the old one-file-per-blob layout are converted first.
/// Propagates inaccessible/sharing-violation errors instead of silently
/// returning an empty list.
fn containers_checked(
    root: &Path,
    saves: &order::Turn<'_>,
) -> Result<Vec<(String, PathBuf)>, HRESULT> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(classify_io_hr(&e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| classify_io_hr(&e))?;
        let path = entry.path();
        let file = entry.file_name().to_string_lossy().into_owned();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && !linked(&m)) {
            continue;
        }
        if file.ends_with(".gone") {
            let _ = std::fs::remove_dir_all(&path);
        } else if file.contains('~') {
            match current(&path, saves) {
                Ok(Some(v)) => out.push((v.name, path)),
                Ok(None) => {}
                Err(e) if is_out_of_reach_io(&e) => return Err(OUT_OF_REACH),
                Err(_) => {}
            }
        } else if let Some(name) = legacy_name(&file) {
            match migrate_checked(root, &name, &path, saves) {
                Ok(Some(dir)) => out.push((name, dir)),
                Ok(None) => {}
                Err(hr) => return Err(hr),
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

#[cfg(test)]
fn containers(root: &Path) -> Vec<(String, PathBuf)> {
    let saves = saves_lock();
    containers_checked(root, &saves).unwrap_or_default()
}

/// Checks that every blob inside a legacy directory can be opened for reading
/// before allowing post-commit cleanup to delete the legacy directory.
fn ensure_legacy_dir_accessible(old: &Path) -> Result<(), HRESULT> {
    for entry in std::fs::read_dir(old).map_err(|e| classify_io_hr(&e))? {
        let entry = entry.map_err(|e| classify_io_hr(&e))?;
        if entry.file_type().map_err(|e| classify_io_hr(&e))?.is_dir() {
            continue;
        }
        let path = entry.path();
        let _ = std::fs::File::open(&path).map_err(|e| classify_io_hr(&e))?;
    }
    Ok(())
}

/// Moves a container of the old layout (blob files named by encoded name,
/// a `.display` file) into a committed version, then removes it.
/// Pre-commit (`!done`) fails closed ([`OUT_OF_REACH`]) and keeps `old` intact
/// if any blob cannot be read. Once committed, legacy cleanup is best-effort
/// so an AV delete-lock or post-commit share lock never hides the saved container.
fn migrate_checked(
    root: &Path,
    name: &str,
    old: &Path,
    saves: &order::Turn<'_>,
) -> Result<Option<PathBuf>, HRESULT> {
    let dir = container_dir(root, name);
    let done = current_named(&dir, name, saves)
        .map_err(|e| classify_io_hr(&e))?
        .is_some(); // a crash after the commit
    if !done {
        // Every blob is read or nothing is moved: a blob left out here would
        // be deleted with the old folder below, now or at a later open. What
        // cannot be read now (another program holds it) stays where it is.
        let refused = |what: &Path, e: std::io::Error| -> HRESULT {
            let hr = classify_io_hr(&e);
            tracing::warn!(
                container = name,
                file = %what.display(),
                out_of_reach = hr == OUT_OF_REACH,
                %e,
                "game save: not moved to the versioned layout yet"
            );
            hr
        };
        let legacy = layout::legacy_contents(old).map_err(|e| refused(old, e))?;
        let display = legacy.display.unwrap_or_default();
        let mut blobs: Vec<(String, Vec<u8>)> = Vec::with_capacity(legacy.blobs.len());
        for (blob, path, expected_size) in legacy.blobs {
            match std::fs::read(&path) {
                Ok(data) if data.len() as u64 == expected_size => blobs.push((blob, data)),
                Ok(_) => {
                    let err = std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "legacy blob changed while reading",
                    );
                    return Err(refused(&path, err));
                }
                Err(e) => return Err(refused(&path, e)),
            }
        }
        let sources: Vec<_> = blobs
            .iter()
            .map(|(n, d)| (n.as_str(), Source::Data(d)))
            .collect();
        commit(&dir, 1, name, &display, &sources).map_err(|e| classify_io_hr(&e))?;
    }
    // Post-commit cleanup is best-effort: the versioned container is already
    // committed, so an AV delete-lock (`FILE_SHARE_READ`) or post-commit share
    // lock must never hide it. Leave `old` intact for retry on a future open.
    if let Err(hr) = ensure_legacy_dir_accessible(old) {
        tracing::warn!(
            container = name,
            dir = %old.display(),
            hresult = format_args!("0x{hr:08X}"),
            "game save: legacy directory locked after commit; deferring cleanup"
        );
    } else if let Err(e) = std::fs::remove_dir_all(old) {
        let hr = classify_io_hr(&e);
        tracing::warn!(
            container = name,
            dir = %old.display(),
            hresult = format_args!("0x{hr:08X}"),
            %e,
            "game save: failed to remove legacy directory after commit; deferring cleanup"
        );
    } else {
        tracing::debug!(container = name, "game save: moved to the versioned layout");
    }
    Ok(Some(dir))
}

#[cfg(test)]
fn migrate(root: &Path, name: &str, old: &Path) -> Option<PathBuf> {
    let saves = saves_lock();
    migrate_checked(root, name, old, &saves).ok().flatten()
}

fn used_bytes_checked(root: &Path, saves: &order::Turn<'_>) -> Result<u64, HRESULT> {
    let mut total = 0u64;
    for (name, dir) in containers_checked(root, saves)? {
        let Some(v) = (match current_named(&dir, &name, saves) {
            Ok(v) => v,
            Err(e) if is_out_of_reach_io(&e) => return Err(OUT_OF_REACH),
            Err(_) => continue,
        }) else {
            continue;
        };
        let sizes = v.sizes_checked()?;
        total = total.saturating_add(sizes.iter().map(|(_, size)| *size).sum::<u64>());
    }
    Ok(total)
}

#[cfg(test)]
fn used_bytes(root: &Path) -> u64 {
    let saves = saves_lock();
    used_bytes_checked(root, &saves).unwrap_or_default()
}

struct Provider {
    root: PathBuf,
}
struct Container {
    name: String,
    dir: PathBuf,
}
#[derive(Clone)]
struct Update {
    name: String,
    dir: PathBuf,
    display: Option<String>,
    /// Blob writes (`Some`) and deletions (`None`), in order.
    changes: Vec<(String, Option<Vec<u8>>)>,
}

/// A handle we gave out.
fn get<'a, T>(handle: *const T) -> Option<&'a T> {
    // SAFETY: handles are boxes we created and the title has not closed.
    unsafe { handle.as_ref() }
}
fn give<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}
fn take<T>(handle: *mut T) {
    if !handle.is_null() {
        // SAFETY: as in `get`; closing ends the handle.
        drop(unsafe { Box::from_raw(handle) });
    }
}

impl Provider {
    /// The provider for the only user and `config` (the service
    /// configuration id), under `saves`. An empty id names no
    /// configuration, like none: as a folder name it would be the user's
    /// folder itself, where the other configurations' folders are.
    fn open(saves: &Path, config: Option<&str>) -> Result<Provider, HRESULT> {
        let config = config.filter(|c| !c.is_empty()).unwrap_or("default");
        let root = saves
            .join(format!("{:016X}", xuser::XUID))
            .join(file_name(config));
        std::fs::create_dir_all(&root).map_err(|_| NO_ACCESS)?;
        let saves = saves_lock();
        if let Err(hr) = containers_checked(&root, &saves) {
            if hr == OUT_OF_REACH {
                tracing::warn!(root = %root.display(), "game save: inaccessible container(s) detected during provider open");
            } else {
                return Err(public_hr(hr));
            }
        }
        Ok(Provider { root })
    }

    fn remaining(&self) -> Result<u64, HRESULT> {
        let saves = saves_lock();
        let used = used_bytes_checked(&self.root, &saves).map_err(public_hr)?;
        Ok(remaining(used, disk_free(&self.root)))
    }

    fn container(&self, name: &str) -> Container {
        Container {
            name: name.to_owned(),
            dir: container_dir(&self.root, name),
        }
    }
}

/// Quota left under a provider's root, or less if the host disk is fuller.
fn remaining(used: u64, free: Option<u64>) -> u64 {
    let quota = QUOTA.saturating_sub(used);
    free.map_or(quota, |bytes| quota.min(bytes))
}

fn disk_free(root: &Path) -> Option<u64> {
    let free = storage::disk_free(root);
    if free.is_none() {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| {
            tracing::warn!(root = %root.display(), "game save: disk space unknown, relying on provider quota and write errors");
        });
    }
    free
}

/// Why an update writing `written` bytes, `replaced` of them over blobs it
/// replaces, does not fit: past the per-user quota (`used` bytes kept), or
/// past the host disk's `free` bytes, which is not the user's quota (the
/// new version is written before the old one goes, so nothing it replaces
/// counts there).
fn no_room(written: u64, replaced: u64, used: u64, free: Option<u64>) -> Option<HRESULT> {
    if used.saturating_sub(replaced).saturating_add(written) > QUOTA {
        Some(QUOTA_EXCEEDED)
    } else if free.is_some_and(|bytes| written > bytes) {
        Some(OUT_OF_LOCAL_STORAGE)
    } else {
        None
    }
}

fn save_status(op: &str, container: &str, hr: HRESULT, cause: impl std::fmt::Display) -> HRESULT {
    if hr != S_OK {
        tracing::warn!(op, container, hresult = format_args!("0x{hr:08X}"), %cause, "game save failed");
    }
    hr
}

fn io_error(op: &str, name: &str, dir: &Path, e: &std::io::Error) -> HRESULT {
    let hr = public_hr(classify_io_hr(e));
    save_status(op, name, hr, format_args!("{}: {e}", dir.display()))
}

impl Update {
    /// Applies the update as one new version of the container under an acquired turn.
    fn apply(&self, turn: order::Turn<'_>) -> HRESULT {
        self.apply_with_space(turn, |root, saves| Ok((used_bytes_checked(root, saves)?, disk_free(root))))
    }

    #[cfg(test)]
    fn submit(&self) -> HRESULT {
        self.apply(saves_lock())
    }

    #[cfg(test)]
    fn submit_with_space(
        &self,
        space: impl FnOnce(&Path, &order::Turn<'_>) -> Result<(u64, Option<u64>), HRESULT>,
    ) -> HRESULT {
        self.apply_with_space(saves_lock(), space)
    }

    fn apply_with_space(
        &self,
        turn: order::Turn<'_>,
        space: impl FnOnce(&Path, &order::Turn<'_>) -> Result<(u64, Option<u64>), HRESULT>,
    ) -> HRESULT {
        let Some(root) = self.dir.parent() else {
            return save_status("submit", &self.name, NO_ACCESS, "save container has no root");
        };
        if let Err(e) = layout::validate_container_path(root, &self.dir, true) {
            return io_error("submit", &self.name, &self.dir, &e);
        }
        let current = match current(&self.dir, &turn) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return io_error("submit", &self.name, &self.dir, &e),
        };
        if current.as_ref().is_some_and(|v| v.name != self.name) {
            // Another container's name hashes alike: never mix the two.
            return save_status("submit", &self.name, NO_ACCESS, "container name hash collision");
        }
        // The blobs after the update: name → new data or the kept file.
        let mut blobs: Vec<(&str, Source<'_>)> = current
            .iter()
            .flat_map(|v| {
                let kept = v.blobs.iter().enumerate();
                kept.map(|(i, n)| (n.as_str(), Source::Kept(v.blob(i))))
            })
            .collect();
        for (name, data) in &self.changes {
            blobs.retain(|(n, _)| n != name);
            if let Some(data) = data {
                blobs.push((name, Source::Data(data)));
            }
        }
        blobs.sort_by(|a, b| a.0.cmp(b.0));
        let written: usize = blobs
            .iter()
            .map(|(_, s)| match s {
                Source::Data(d) => d.len(),
                Source::Kept(_) => 0,
            })
            .sum();
        if written > MAX_UPDATE {
            return save_status("submit", &self.name, UPDATE_TOO_BIG, "update exceeds 16 MiB");
        }
        let replaced: u64 = current.as_ref().map_or(0, |v| {
            let sizes = v.sizes();
            let changed = sizes.iter().filter(|(n, _)| self.changes.iter().any(|(c, _)| c == n));
            changed.map(|(_, size)| size).sum()
        });
        let root = self.dir.parent().unwrap_or(&self.dir);
        let (used, free) = match space(root, &turn) {
            Ok(space) => space,
            Err(hr) => {
                return save_status(
                    "submit",
                    &self.name,
                    public_hr(hr),
                    format_args!("unable to measure save usage under {}", root.display()),
                );
            }
        };
        if let Some(hr) = no_room(written as u64, replaced, used, free) {
            let reason = if hr == QUOTA_EXCEEDED { "provider quota exceeded" } else { "insufficient disk space" };
            return save_status(
                "submit",
                &self.name,
                hr,
                format_args!("{reason}: written={written} replaced={replaced} used={used} free={free:?}"),
            );
        }
        let display = self.display.as_deref();
        let display = display.or(current.as_ref().map(|v| v.display.as_str()));
        let Some(number) = current.as_ref().map_or(Some(1), |v| v.highest.checked_add(1)) else {
            return save_status("submit", &self.name, NO_ACCESS, "version number overflow");
        };
        if let Err(e) = commit(&self.dir, number, &self.name, display.unwrap_or(""), &blobs) {
            return io_error("submit", &self.name, &self.dir, &e);
        }
        // A game save committed: the weather fix counts them (`crate::weather`).
        crate::weather::saved(&self.name);
        // The old version is garbage now; a crash here leaves it for later.
        if let Some(old) = &current
            && layout::validate_container_path(root, &old.dir, false).is_ok()
        {
            let _ = std::fs::remove_dir_all(&old.dir);
            step();
        }
        S_OK
    }
}

#[cfg(test)]
#[test]
fn a_bad_newer_version_does_not_displace_the_last_complete_save() {
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-recover-{}-{unique}", std::process::id()));
    let dir = container_dir(&root, "test");
    commit(&dir, 1, "test", "", &[("checkpoint", Source::Data(b"last good"))]).unwrap();
    std::fs::create_dir(dir.join("v2")).unwrap();
    std::fs::write(dir.join("v2/manifest"), b"torn").unwrap();
    std::fs::create_dir(dir.join("v3")).unwrap();
    std::fs::write(dir.join("v3/manifest"), manifest("test", "", &["missing"])).unwrap();
    commit(&dir, 4, "another slot", "", &[("checkpoint", Source::Data(b"wrong slot"))]).unwrap();
    std::fs::create_dir(dir.join("v09")).unwrap();
    let c = Container { dir: dir.clone(), name: "test".into() };
    assert_eq!(read(&c, None).unwrap()[0].1, b"last good");
    let update = Update { dir: dir.clone(), name: "test".into(), display: None,
        changes: vec![("checkpoint".into(), Some(b"next".to_vec()))] };
    assert_eq!(update.submit(), S_OK);
    assert!(dir.join("v5/manifest").is_file());
    assert_eq!(read(&c, None).unwrap()[0].1, b"next");
    assert!(dir.join("v09").is_dir());
    std::fs::remove_dir_all(root).unwrap();
}

/// A newer version whose manifest lost its tail (#5210) does not displace
/// the last complete save. Cut at a string boundary, the manifest still
/// parses, with fewer blob names (or none) whose files the version holds,
/// and before the count it was read as the whole save, pruning the older one.
#[cfg(test)]
#[test]
fn a_newer_version_with_a_torn_manifest_does_not_displace_the_last_complete_save() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("larp-torn-{}-{unique}", std::process::id()));
    let full = manifest("slot", "Slot", &["a", "b", "c"]);
    let mut displaced = Vec::new();
    for cut in 0..full.len() {
        let root = base.join(cut.to_string());
        let dir = container_dir(&root, "slot");
        let old = [
            ("a", Source::Data(b"old a")),
            ("b", Source::Data(b"old b")),
            ("c", Source::Data(b"old c")),
        ];
        commit(&dir, 1, "slot", "Slot", &old).unwrap();
        let new = [
            ("a", Source::Data(b"new a")),
            ("b", Source::Data(b"new b")),
            ("c", Source::Data(b"new c")),
        ];
        commit(&dir, 2, "slot", "Slot", &new).unwrap();
        std::fs::write(dir.join("v2").join(MANIFEST), &full[..cut]).unwrap();
        let c = Container {
            dir: dir.clone(),
            name: "slot".into(),
        };
        let read = read(&c, None);
        if !dir.join("v1").is_dir()
            || read
                .as_ref()
                .map_or(true, |b| b.len() != 3 || b[0].1 != b"old a")
        {
            displaced.push(cut);
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(
        displaced,
        [0_usize; 0],
        "cuts of {} bytes that displaced v1",
        full.len()
    );
}

/// The count sits beside the manifest, which keeps its bytes, so a build
/// without the count still reads the saves this one writes. A version from
/// before the count (no `blobs` file) and an empty save still load; a count
/// that does not match, or was itself cut short, is skipped.
#[cfg(test)]
#[test]
fn the_blob_count_keeps_old_and_empty_saves_readable() {
    assert_eq!(
        manifest("s", "", &["ab"]),
        b"\x01\0\0\0s\0\0\0\0\x02\0\0\0ab"
    );
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("larp-count-{}-{unique}", std::process::id()));
    let names = |dir: &Path, name: &str| {
        let c = Container {
            dir: dir.to_owned(),
            name: name.into(),
        };
        read(&c, None)
            .unwrap()
            .into_iter()
            .map(|(n, d)| (n, String::from_utf8(d).unwrap()))
            .collect::<Vec<_>>()
    };

    // Written before the count.
    let dir = container_dir(&root, "old");
    commit(&dir, 1, "old", "", &[("a", Source::Data(b"kept"))]).unwrap();
    assert_eq!(
        std::fs::read(dir.join("v1").join(BLOB_COUNT)).unwrap(),
        1_u32.to_le_bytes()
    );
    std::fs::remove_file(dir.join("v1").join(BLOB_COUNT)).unwrap();
    assert_eq!(names(&dir, "old"), [("a".to_owned(), "kept".to_owned())]);

    // An empty save is a whole one.
    let dir = container_dir(&root, "empty");
    commit(&dir, 1, "empty", "", &[("a", Source::Data(b"first"))]).unwrap();
    commit(&dir, 2, "empty", "", &[]).unwrap();
    assert!(names(&dir, "empty").is_empty());
    assert!(!dir.join("v1").exists());

    // A count that does not match the manifest, or is cut short.
    for count in [&2_u32.to_le_bytes()[..], &[1, 0][..], &[][..]] {
        let dir = container_dir(&root.join(count.len().to_string()), "bad");
        commit(&dir, 1, "bad", "", &[("a", Source::Data(b"good"))]).unwrap();
        commit(&dir, 2, "bad", "", &[("a", Source::Data(b"newer"))]).unwrap();
        std::fs::write(dir.join("v2").join(BLOB_COUNT), count).unwrap();
        assert_eq!(
            names(&dir, "bad"),
            [("a".to_owned(), "good".to_owned())],
            "count {count:?}"
        );
        assert!(dir.join("v1").is_dir());
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// A blob of the old layout that cannot be read now (another program
/// holds it open) stops the move: the old folder stays as it is, and the
/// move is made whole at a later open. Before, the blob was left out of the
/// new version, and the next open deleted the old folder with it.
#[cfg(all(test, windows))]
#[test]
fn a_blob_that_cannot_be_read_is_not_lost_when_the_old_layout_is_moved() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-migrate-{}-{unique}", std::process::id()));
    let old = root.join(file_name("slot"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(file_name("a")), b"first").unwrap();
    std::fs::write(old.join(file_name("b")), b"second").unwrap();
    std::fs::write(old.join(".display"), b"Slot").unwrap();
    {
        // Open with no sharing, as a scanner or a backup tool may hold it.
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(old.join(file_name("b")));
        let _held = held.unwrap();
        let _ = migrate(&root, "slot", &old);
    }
    let found = containers(&root);
    let c = Container { dir: container_dir(&root, "slot"), name: "slot".into() };
    let blobs = read(&c, None);
    let _ = std::fs::remove_dir_all(&root);
    let blobs = blobs.expect("the container is there");
    let names: Vec<&str> = blobs.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(blobs[1].1, b"second");
    assert_eq!(found.len(), 1, "{found:?}");
}

/// If a crash happens after `migrate` commits `v1` to the new folder and before
/// it removes the old one, `containers` sees both folders on the next scan and
/// must still report the container once (not double-count it in `used_bytes` or
/// emit duplicate entries during enumeration).
#[cfg(test)]
#[test]
fn crash_after_migration_commit_does_not_duplicate_container() {
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("larp-mig-dedup-{}-{unique}", std::process::id()));
    let old = root.join(file_name("slot"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(file_name("a")), b"data").unwrap();
    let dir = container_dir(&root, "slot");
    commit(&dir, 1, "slot", "", &[("a", Source::Data(b"data"))]).unwrap();

    let found = containers(&root);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0], ("slot".to_owned(), dir.clone()));
    assert!(!old.exists(), "old folder should be removed during recovery");

    // Re-create the crash-after-commit state to verify `used_bytes` does not double-count.
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(file_name("a")), b"data").unwrap();
    let used = used_bytes(&root);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(used, 4);
}

#[cfg(test)]
#[test]
fn out_of_reach_classifies_win32_access_denied_and_sharing_violation() {
    let denied = std::io::Error::from_raw_os_error(WIN32_ERROR_ACCESS_DENIED);
    let sharing = std::io::Error::from_raw_os_error(WIN32_ERROR_SHARING_VIOLATION);
    let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);

    assert!(is_out_of_reach_io(&denied));
    assert!(is_out_of_reach_io(&sharing));
    assert!(!is_out_of_reach_io(&not_found));

    assert_eq!(classify_io_hr(&denied), OUT_OF_REACH);
    assert_eq!(classify_io_hr(&sharing), OUT_OF_REACH);
    assert_eq!(public_hr(OUT_OF_REACH), NO_ACCESS);
    assert_eq!(public_hr(OUT_OF_LOCAL_STORAGE), OUT_OF_LOCAL_STORAGE);
    assert_eq!(public_hr(BLOB_NOT_FOUND), BLOB_NOT_FOUND);
}

#[cfg(all(test, windows))]
#[test]
fn sharing_violation_propagates_through_migration_and_enumeration() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("larp-oor-{}-{unique}", std::process::id()));
    let old = root.join(file_name("slot"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join(file_name("a")), b"first").unwrap();
    let locked_blob = old.join(file_name("b"));
    std::fs::write(&locked_blob, b"second").unwrap();

    // 1. Pre-commit migration refuses replacement & preserves legacy dir.
    {
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_blob)
            .unwrap();
        assert_eq!(migrate_checked(&root, "slot", &old, &saves_lock()), Err(OUT_OF_REACH));
        assert!(old.is_dir(), "legacy directory must not be deleted while locked");
        assert_eq!(containers_checked(&root, &saves_lock()), Err(OUT_OF_REACH));

        extern "system" fn never_called(_: *const ContainerInfo, _: *mut c_void) -> bool {
            panic!("callback must not run on OUT_OF_REACH");
        }
        let hr = report(&root, |_| true, std::ptr::null_mut(), never_called);
        assert_eq!(hr, NO_ACCESS, "public enumeration must map OUT_OF_REACH to NO_ACCESS");
    }

    // 2. Post-commit recovery leaves the legacy directory on disk while locked or
    //    delete-denied, but STILL returns Ok(Some(dir)) so committed saves stay visible.
    const FILE_SHARE_READ: u32 = 1;
    let dir = container_dir(&root, "slot");
    commit(&dir, 1, "slot", "", &[("a", Source::Data(b"first")), ("b", Source::Data(b"second"))]).unwrap();
    {
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_blob)
            .unwrap();
        assert_eq!(migrate_checked(&root, "slot", &old, &saves_lock()), Ok(Some(dir.clone())));
        assert!(old.is_dir(), "post-commit recovery must leave legacy directory intact while share_mode(0) locked");
        assert_eq!(containers_checked(&root, &saves_lock()), Ok(vec![("slot".to_owned(), dir.clone())]));
    }
    {
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&locked_blob)
            .unwrap();
        assert_eq!(migrate_checked(&root, "slot", &old, &saves_lock()), Ok(Some(dir.clone())));
        assert!(old.is_dir(), "post-commit recovery must leave legacy directory on disk while AV delete-locked");
        assert_eq!(containers_checked(&root, &saves_lock()), Ok(vec![("slot".to_owned(), dir.clone())]));
    }

    // 3. Once unlocked, recovery completes and removes the legacy directory.
    assert_eq!(migrate_checked(&root, "slot", &old, &saves_lock()), Ok(Some(dir)));
    assert!(!old.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(all(test, windows))]
#[test]
fn locked_precommit_container_fails_closed_for_quota_and_submit() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("larp-quota-oor-{}-{unique}", std::process::id()));
    let good_dir = container_dir(&root, "good");
    commit(&good_dir, 1, "good", "", &[("blob", Source::Data(b"existing save data"))]).unwrap();
    assert_eq!(used_bytes_checked(&root, &saves_lock()), Ok(18));

    let old = root.join(file_name("locked"));
    std::fs::create_dir_all(&old).unwrap();
    let locked_blob = old.join(file_name("b"));
    std::fs::write(&locked_blob, b"pending").unwrap();

    let provider = Provider { root: root.clone() };
    let new_dir = container_dir(&root, "new_slot");
    let update = Update {
        name: "new_slot".into(),
        dir: new_dir.clone(),
        display: None,
        changes: vec![("save".into(), Some(b"payload".to_vec()))],
    };

    {
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_blob)
            .unwrap();
        assert_eq!(used_bytes_checked(&root, &saves_lock()), Err(OUT_OF_REACH));
        assert_eq!(provider.remaining(), Err(NO_ACCESS));
        assert_eq!(update.submit(), NO_ACCESS);
        assert!(!new_dir.exists(), "submit must fail closed before writing when usage cannot be measured");
    }

    assert_eq!(used_bytes_checked(&root, &saves_lock()), Ok(18 + 7));
    assert!(provider.remaining().is_ok());
    assert_eq!(update.submit(), S_OK);
    assert!(new_dir.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(all(test, windows))]
#[test]
fn direct_read_submit_and_delete_reject_reparse_linked_container_leaving_outside_sentinel_untouched() {
    use std::process::Command;

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("larp-h2-reparse-{}-{unique}", std::process::id()));
    let root = base.join("saves");
    let outside = base.join("outside_target");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    // Populate `outside` with a valid committed version and an untouched sentinel file.
    commit(
        &outside,
        1,
        "linked_slot",
        "Linked",
        &[("checkpoint", Source::Data(b"outside-secret"))],
    )
    .unwrap();
    let sentinel = outside.join("sentinel.txt");
    std::fs::write(&sentinel, b"do-not-touch").unwrap();

    // Create a Windows directory junction inside `root` pointing to `outside`.
    let link_dir = container_dir(&root, "linked_slot");
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link_dir)
        .arg(&outside)
        .status()
        .expect("spawn cmd mklink /J");
    assert!(status.success(), "mklink /J must succeed on Windows temp dir");

    let provider = Provider { root: root.clone() };
    let container = provider.container("linked_slot");

    // Direct read must reject the linked container.
    assert_eq!(read(&container, None), Err(NO_ACCESS));

    // Direct update/submit must reject the linked container and never stage or write inside `outside`.
    let update = Update {
        name: container.name.clone(),
        dir: container.dir.clone(),
        display: Some("Overwritten".into()),
        changes: vec![("checkpoint".into(), Some(b"new-data".to_vec()))],
    };
    assert_eq!(update.submit(), NO_ACCESS);
    assert!(!outside.join("v2").exists(), "submit must not create v2 in linked target");
    assert!(!outside.join("v2.new").exists(), "submit must not stage in linked target");

    // Direct delete must reject the linked container and preserve `outside`.
    assert_eq!(delete(&root, "linked_slot"), NO_ACCESS);
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"do-not-touch");

    // A genuinely absent new container under the same root still creates and reads cleanly.
    let fresh = provider.container("fresh_slot");
    let fresh_update = Update {
        name: fresh.name.clone(),
        dir: fresh.dir.clone(),
        display: Some("Fresh".into()),
        changes: vec![("blob".into(), Some(b"ok".to_vec()))],
    };
    assert_eq!(fresh_update.submit(), S_OK);
    assert_eq!(read(&fresh, None).unwrap(), vec![("blob".into(), b"ok".to_vec())]);

    let _ = std::fs::remove_dir(&link_dir);
    let _ = std::fs::remove_dir_all(&base);
}

/// Deletes a container: renamed away (one step), then removed.
fn delete(root: &Path, name: &str) -> HRESULT {
    let saves = saves_lock();
    let dir = container_dir(root, name);
    match layout::validate_container_path(root, &dir, false) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return S_OK,
        Err(e) => return io_error("delete", name, &dir, &e),
    }
    match current_named(&dir, name, &saves) {
        Ok(Some(_)) => {}
        Ok(None) => return S_OK,
        Err(e) => return io_error("delete", name, &dir, &e),
    }
    let gone = dir.with_extension("gone");
    if let Err(e) = layout::validate_container_path(root, &gone, true) {
        return io_error("delete", name, &gone, &e);
    }
    if std::fs::symlink_metadata(&gone).is_ok() {
        let _ = std::fs::remove_dir_all(&gone);
    }
    step();
    if let Err(e) = std::fs::rename(&dir, &gone) {
        return io_error("delete", name, &dir, &e);
    }
    step();
    if layout::validate_container_path(root, &gone, false).is_ok() {
        let _ = std::fs::remove_dir_all(&gone);
    }
    S_OK
}

/// The public blob records have a 32-bit size even on a 64-bit host.
fn blob_size(bytes: u64) -> Result<u32, HRESULT> {
    u32::try_from(bytes).map_err(|_| NO_ACCESS)
}

fn read_payload(path: &Path, expected: u64) -> Result<Vec<u8>, HRESULT> {
    use std::io::Read;

    let size = blob_size(expected)?;
    let meta = std::fs::symlink_metadata(path).map_err(|e| public_hr(classify_io_hr(&e)))?;
    if !meta.is_file() || linked(&meta) {
        return Err(NO_ACCESS);
    }
    let file = std::fs::File::open(path).map_err(|e| public_hr(classify_io_hr(&e)))?;
    // Discovery and the read share the save turn, but an external writer can
    // still modify the file. Probe one extra byte to detect growth/shrink.
    let mut data = Vec::new();
    data.try_reserve_exact(size as usize + 1)
        .map_err(|_| NO_ACCESS)?;
    file.take(expected + 1)
        .read_to_end(&mut data)
        .map_err(|e| public_hr(classify_io_hr(&e)))?;
    if data.len() != size as usize {
        return Err(NO_ACCESS);
    }
    Ok(data)
}

/// Reads the named blobs (all of them for `None`) of a container.
fn read(c: &Container, names: Option<Vec<String>>) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let saves = saves_lock();
    let version = current_named(&c.dir, &c.name, &saves)
        .map_err(|e| io_error("read", &c.name, &c.dir, &e))?
        .ok_or_else(|| save_status("read", &c.name, BLOB_NOT_FOUND, "container missing"))?;
    read_version(&version, names)
}

fn read_version(
    version: &Version,
    names: Option<Vec<String>>,
) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let read_at = |i, name| {
        let data = read_payload(&version.blob(i), version.blob_sizes[i])?;
        Ok((name, data))
    };
    match names {
        None => version
            .blobs
            .iter()
            .enumerate()
            .map(|(i, name)| read_at(i, name.clone()))
            .collect(),
        Some(names) => names
            .into_iter()
            .map(|name| {
                let i = version.blobs.iter().position(|b| *b == name).ok_or_else(|| {
                    save_status(
                        "read",
                        &version.name,
                        BLOB_NOT_FOUND,
                        format_args!("missing blob {name:?}"),
                    )
                })?;
                read_at(i, name)
            })
            .collect(),
    }
}

/// One blob as the public API lays it out: name, size, data.
const BLOB: usize = 24;

/// Blobs laid out as the title reads them: the blob array, then each name
/// (NUL-terminated) and its data, with pointers `base` plus offset.
fn layout(blobs: &[(String, Vec<u8>)], base: usize) -> Result<Vec<u8>, HRESULT> {
    let headers = blobs.len().checked_mul(BLOB).ok_or(NO_ACCESS)?;
    let total = blobs
        .iter()
        .try_fold(headers, |len, (name, data)| {
            len.checked_add(name.len() + 1)?.checked_add(data.len())
        })
        .ok_or(NO_ACCESS)?;
    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|_| NO_ACCESS)?;
    out.resize(headers, 0);
    for (i, (name, data)) in blobs.iter().enumerate() {
        let size = blob_size(data.len() as u64)?;
        let name_at = base + out.len();
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        let data_at = base + out.len();
        out.extend_from_slice(data);
        let entry = &mut out[i * BLOB..(i + 1) * BLOB];
        entry[..8].copy_from_slice(&name_at.to_le_bytes());
        entry[8..12].copy_from_slice(&size.to_le_bytes());
        entry[16..].copy_from_slice(&data_at.to_le_bytes());
    }
    Ok(out)
}

/// The names a title passes (`count` strings, or all blobs if null).
fn names(names: *const *const c_char, count: u32) -> Option<Vec<String>> {
    if names.is_null() {
        return None;
    }
    // SAFETY: the title passes `count` strings.
    let names = unsafe { std::slice::from_raw_parts(names, count as usize) };
    Some(names.iter().map(|&n| text(n).unwrap_or_default()).collect())
}

type This = *const Object;
type ContainerCallback = extern "system" fn(*const ContainerInfo, *mut c_void) -> bool;
type BlobCallback = extern "system" fn(*const BlobInfo, *mut c_void) -> bool;

#[repr(C)]
pub struct ContainerInfo {
    pub name: *const c_char,
    pub display_name: *const c_char,
    pub blob_count: u32,
    pub total_size: u64,
    pub last_modified: i64,
    pub needs_sync: bool,
}

#[repr(C)]
pub struct BlobInfo {
    pub name: *const c_char,
    pub size: u32,
}

/// Calls `callback` with the information of each container that passes
/// `keep` until it returns false; never under our lock (it may call us).
/// Propagates inaccessible/sharing-violation errors as [`NO_ACCESS`] (internal
/// [`OUT_OF_REACH`]) instead of silently returning an empty list.
fn report(root: &Path, keep: impl Fn(&str) -> bool, context: *mut c_void, callback: ContainerCallback) -> HRESULT {
    let infos: Vec<(CString, CString, u32, u64, i64)> = {
        let saves = saves_lock();
        let found = match containers_checked(root, &saves) {
            Ok(found) => found,
            Err(hr) => {
                return save_status("enumerate_containers", "<root>", public_hr(hr), "inaccessible save root or container");
            }
        };
        let mut out = Vec::new();
        for (name, dir) in found.into_iter().filter(|(name, _)| keep(name)) {
            let v = match current_named(&dir, &name, &saves) {
                Ok(Some(v)) => v,
                Ok(None) => continue,
                Err(e) => return io_error("enumerate_containers", &name, &dir, &e),
            };
            let modified = match std::fs::metadata(v.dir.join(MANIFEST)) {
                Ok(m) => m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64),
                Err(e) if is_out_of_reach_io(&e) => {
                    return io_error("enumerate_containers", &name, &v.dir, &e);
                }
                Err(_) => 0,
            };
            let sizes = match v.sizes_checked() {
                Ok(s) => s,
                Err(hr) => {
                    return save_status(
                        "enumerate_containers",
                        &name,
                        public_hr(hr),
                        format_args!("blob metadata unreadable in {}", v.dir.display()),
                    );
                }
            };
            let size = sizes.iter().map(|(_, s)| s).sum();
            let count = v.blobs.len() as u32;
            out.push((cstring(&v.name), cstring(&v.display), count, size, modified));
        }
        out
    };
    for (name, display, blob_count, total_size, last_modified) in &infos {
        let info = ContainerInfo {
            name: name.as_ptr(),
            display_name: display.as_ptr(),
            blob_count: *blob_count,
            total_size: *total_size,
            last_modified: *last_modified,
            needs_sync: false,
        };
        if !callback(&info, context) {
            break;
        }
    }
    S_OK
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

static INIT: u8 = 0;
static QUOTA_CALL: u8 = 0;
static DELETE: u8 = 0;
static READ: u8 = 0;
static SUBMIT: u8 = 0;

extern "system" fn initialize_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    _sync_on_demand: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let saves = runtime::title().saves();
    let result = if saves.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        Err(NO_ACCESS)
    } else {
        Provider::open(&saves, text(config).as_deref()).map(|p| xasync::bytes(give(p)))
    };
    xasync::finished_with(block, (&raw const INIT).cast(), result)
}
extern "system" fn initialize_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *mut Provider,
) -> HRESULT {
    xasync::result(block, (&raw const INIT).cast(), out)
}
extern "system" fn close_provider(_: This, provider: *mut Provider) {
    take(provider);
}

extern "system" fn quota_async(
    _: This,
    provider: *const Provider,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = get(provider)
        .ok_or(E_INVALIDARG)
        .and_then(|p| p.remaining().map(|bytes| xasync::bytes(bytes as i64)));
    xasync::finished_with(block, (&raw const QUOTA_CALL).cast(), result)
}
extern "system" fn quota_result(_: This, block: *mut AsyncBlock, out: *mut i64) -> HRESULT {
    xasync::result(block, (&raw const QUOTA_CALL).cast(), out)
}

extern "system" fn delete_async(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let name = text(name);
    let hr = match (get(provider), name.as_deref()) {
        (Some(p), Some(n)) if valid_container(n) => delete(&p.root, n),
        (Some(_), Some(n)) => save_status("delete", n, INVALID_CONTAINER_NAME, "invalid container name"),
        (_, n) => save_status("delete", n.unwrap_or("<unknown>"), E_INVALIDARG, "invalid provider or name"),
    };
    let started = xasync::finished(block, (&raw const DELETE).cast(), hr);
    save_status("delete", name.as_deref().unwrap_or("<unknown>"), started, "XAsyncBegin failed")
}

// Result calls only receive the async block. Operation failures were logged
// with their container before completion; report new XAsync errors here.
fn result_status(op: &str, block: *mut AsyncBlock, hr: HRESULT) -> HRESULT {
    match hr {
        S_OK | NO_ACCESS | OUT_OF_LOCAL_STORAGE | QUOTA_EXCEEDED | UPDATE_TOO_BIG
        | BLOB_NOT_FOUND | INVALID_CONTAINER_NAME => hr,
        _ => save_status(op, "<unknown>", hr, format_args!("XAsyncGetResult failed for block {block:p}")),
    }
}

extern "system" fn delete_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    let hr = xasync::XAsyncGetResult(block, (&raw const DELETE).cast(), 0, none, none.cast());
    result_status("delete result", block, hr)
}

/// Reports the container if it exists; a missing one is no error, the
/// callback just does not run.
extern "system" fn container_info(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(name), Some(callback)) = (get(provider), text(name), callback) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    report(&p.root, |n| n == name, context, callback)
}

extern "system" fn enumerate_containers(
    _: This,
    provider: *const Provider,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    report(&p.root, |_| true, context, callback)
}

/// The container exists once an update to it is submitted.
extern "system" fn create_container(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    out: *mut *mut Container,
) -> HRESULT {
    let (Some(p), Some(name)) = (get(provider), text(name)) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    put(out, give(p.container(&name)))
}
extern "system" fn close_container(_: This, container: *mut Container) {
    take(container);
}

extern "system" fn enumerate_blobs(
    _: This,
    container: *const Container,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    let (Some(c), Some(callback)) = (get(container), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    let version = {
        let saves = saves_lock();
        match current_named(&c.dir, &c.name, &saves) {
            Ok(Some(v)) => v,
            Ok(None) => return S_OK,
            Err(e) => return io_error("enumerate_blobs", &c.name, &c.dir, &e),
        }
    };
    report_blobs(version, &prefix, context, callback)
}

fn report_blobs(
    version: Version,
    prefix: &str,
    context: *mut c_void,
    callback: BlobCallback,
) -> HRESULT {
    let matches = version
        .blobs
        .into_iter()
        .zip(version.blob_sizes)
        .filter(|(name, _)| name.starts_with(prefix))
        .map(|(name, size)| Ok((name, blob_size(size)?)))
        .collect::<Result<Vec<_>, HRESULT>>();
    let blobs = match matches {
        Ok(blobs) => blobs,
        Err(hr) => return hr,
    };
    for (name, size) in blobs {
        let name = cstring(&name);
        let info = BlobInfo {
            name: name.as_ptr(),
            size,
        };
        if !callback(&info, context) {
            break;
        }
    }
    S_OK
}

extern "system" fn read_blobs(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut u8,
) -> HRESULT {
    let Some(c) = get(container) else {
        return save_status("read", "<unknown>", E_INVALIDARG, "invalid container handle");
    };
    // SAFETY: the title passes its count.
    let wanted = unsafe { count.as_ref() }.copied().unwrap_or(0);
    let blobs = match read(c, names(blob_names, wanted)) {
        Ok(blobs) => blobs,
        Err(hr) => return hr,
    };
    let bytes = match layout(&blobs, out as usize) {
        Ok(bytes) => bytes,
        Err(hr) => return hr,
    };
    if out.is_null() || size < bytes.len() {
        return save_status("read", &c.name, BUFFER_TOO_SMALL, "null or undersized blob buffer");
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe { out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    save_status("read", &c.name, put(count, blobs.len() as u32), "invalid count pointer")
}

/// Read at once; the result holds the layout with pointers relative to the
/// title's buffer, fixed up when the title takes it.
extern "system" fn read_async(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    let container = get(container);
    let result = match container {
        Some(c) => read(c, names(blob_names, count)).and_then(|blobs| layout(&blobs, 0)),
        None => Err(save_status("read", "<unknown>", E_INVALIDARG, "invalid container handle")),
    };
    // Completion may close the handle before finished_with returns.
    let name = container.map(|c| c.name.clone());
    let started = xasync::finished_with(block, (&raw const READ).cast(), result);
    save_status("read", name.as_deref().unwrap_or("<unknown>"), started, "XAsyncBegin failed")
}
extern "system" fn read_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    out: *mut u8,
    count: *mut u32,
) -> HRESULT {
    let mut used = 0;
    let hr = xasync::XAsyncGetResult(block, (&raw const READ).cast(), size, out.cast(), &mut used);
    // The documented error for a small buffer; the result stays for a
    // retry with a larger one.
    if hr == xasync::E_NOT_SUFFICIENT_BUFFER {
        return save_status("read result", "<unknown>", BUFFER_TOO_SMALL, "null or undersized blob buffer");
    }
    if hr < 0 {
        return result_status("read result", block, hr);
    }
    // The first name follows the blob array, so its offset gives the count.
    let blobs = if used == 0 {
        0
    } else {
        // SAFETY: the result holds at least one blob entry.
        unsafe { out.cast::<usize>().read_unaligned() / BLOB }
    };
    for i in 0..blobs {
        for field in [0, 16] {
            // SAFETY: within the blob array just written.
            unsafe {
                let p = out.add(i * BLOB + field).cast::<usize>();
                p.write_unaligned(p.read_unaligned() + out as usize);
            }
        }
    }
    save_status("read result", "<unknown>", put(count, blobs as u32), "invalid count pointer")
}

extern "system" fn create_update(
    _: This,
    container: *const Container,
    display: *const c_char,
    out: *mut *mut Arc<Update>,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    put(
        out,
        give(Arc::new(Update {
            name: c.name.clone(),
            dir: c.dir.clone(),
            display: text(display),
            changes: Vec::new(),
        })),
    )
}
extern "system" fn close_update(_: This, update: *mut Arc<Update>) {
    take(update);
}

extern "system" fn write_blob(
    _: This,
    update: *mut Arc<Update>,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    // SAFETY: a handle we gave out; the title does not use it concurrently.
    let (Some(update), Some(name)) = (unsafe { update.as_mut() }, text(name)) else {
        return E_INVALIDARG;
    };
    if name.is_empty() || (data.is_null() && size > 0) {
        return E_INVALIDARG;
    }
    if size > MAX_UPDATE {
        return UPDATE_TOO_BIG;
    }
    let data = if size == 0 {
        Vec::new()
    } else {
        // SAFETY: the title passes `size` bytes.
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    };
    Arc::make_mut(update).changes.push((name, Some(data)));
    S_OK
}

extern "system" fn delete_blob(_: This, update: *mut Arc<Update>, name: *const c_char) -> HRESULT {
    // SAFETY: as in `write_blob`.
    match (unsafe { update.as_mut() }, text(name)) {
        (Some(update), Some(name)) if !name.is_empty() => {
            Arc::make_mut(update).changes.push((name, None));
            S_OK
        }
        (update, _) => save_status(
            "delete blob",
            update.map_or("<unknown>", |u| u.name.as_str()),
            E_INVALIDARG,
            "invalid update handle or blob name",
        ),
    }
}

extern "system" fn submit_async(
    _: This,
    update: *const Arc<Update>,
    block: *mut AsyncBlock,
) -> HRESULT {
    let identity = (&raw const SUBMIT).cast();
    let Some(snapshot) = get(update).cloned() else {
        return xasync::finished(block, identity, E_INVALIDARG);
    };
    // Cancellation ends the wait, not the accepted commit. A callback
    // entering the FIFO must already be behind this snapshot.
    SAVES.schedule(
        || xasync::pending_status(block, identity),
        move |turn| snapshot.apply(turn),
    )
}
extern "system" fn submit_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    let hr = xasync::XAsyncGetResult(block, (&raw const SUBMIT).cast(), 0, none, none.cast());
    result_status("submit result", block, hr)
}

static VTABLE: Methods<30> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),         // 0x18 initialize (blocking)
    initialize_async as *const (),     // 0x20
    initialize_result as *const (),    // 0x28
    close_provider as *const (),       // 0x30
    missing::<7> as *const (),         // 0x38 remaining quota (blocking)
    quota_async as *const (),          // 0x40
    quota_result as *const (),         // 0x48
    missing::<10> as *const (),        // 0x50 delete (blocking)
    delete_async as *const (),         // 0x58
    delete_result as *const (),        // 0x60
    container_info as *const (),       // 0x68
    enumerate_containers as *const (), // 0x70
    missing::<15> as *const (),        // 0x78 by name prefix
    create_container as *const (),     // 0x80
    close_container as *const (),      // 0x88
    missing::<18> as *const (),        // 0x90 all blob info
    enumerate_blobs as *const (),      // 0x98 by name prefix
    read_blobs as *const (),           // 0xa0
    read_async as *const (),           // 0xa8
    read_result as *const (),          // 0xb0
    create_update as *const (),        // 0xb8
    close_update as *const (),         // 0xc0
    write_blob as *const (),           // 0xc8
    delete_blob as *const (),          // 0xd0
    missing::<27> as *const (),        // 0xd8 submit (blocking)
    submit_async as *const (),         // 0xe0
    submit_result as *const (),        // 0xe8
]);

/// A process killed in the middle of a save leaves the old container or
/// the new one, whole. The test runs the save in a child process (this test
/// binary, `crash_child`) that stops for good at the n-th step ([`step`]),
/// for every n until the save finishes, and reads what is left.
/// (Ported from VIctory, GPL-3.0-or-later.)
#[cfg(test)]
mod crash_tests {
    use std::io::BufRead as _;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    static STEPS: AtomicU32 = AtomicU32::new(0);

    /// In a child process of the crash test, stops for good at the step
    /// `XGAMESAVE_TEST_STOP` names and says so.
    pub(super) fn crash_point() {
        let Ok(stop) = std::env::var("XGAMESAVE_TEST_STOP") else {
            return;
        };
        if stop.parse() == Ok(STEPS.fetch_add(1, Ordering::SeqCst) + 1) {
            larp_core::out::println!("STOPPED");
            let _ = std::io::stdout().flush();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
    }

    /// A folder of its own under the temp folder.
    fn scratch(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-save-{name}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn update(root: &Path, display: &str, changes: &[(&str, Option<&str>)]) -> HRESULT {
        Update {
            name: "Slot".into(),
            dir: container_dir(root, "Slot"),
            display: Some(display.into()),
            changes: changes
                .iter()
                .map(|(n, d)| (n.to_string(), d.map(|d| d.as_bytes().to_vec())))
                .collect(),
        }
        .submit()
    }

    #[test]
    fn xgamesave_submit_and_remaining_succeed_under_quota_when_disk_free_is_unknown_and_fail_over_quota() {
        let root = scratch("quota");
        let mut update = Update {
            name: "Slot".into(),
            dir: container_dir(&root, "Slot"),
            display: None,
            changes: vec![("a".into(), Some(b"save".to_vec()))],
        };
        assert_eq!(update.submit_with_space(|root, saves| Ok((used_bytes_checked(root, saves)?, None))), S_OK);
        assert_eq!(remaining(used_bytes(&root), None), QUOTA - 4);
        assert_eq!(remaining(used_bytes(&root), Some(3)), 3);
        update.changes = vec![("b".into(), Some(b"more".to_vec()))];
        assert_eq!(update.submit_with_space(|_, _| Ok((QUOTA - 3, None))), QUOTA_EXCEEDED);
        assert_eq!(update.submit_with_space(|_, _| Ok((4, Some(3)))), OUT_OF_LOCAL_STORAGE);
        update.changes = vec![("b".into(), Some(vec![0; MAX_UPDATE + 1]))];
        assert_eq!(update.submit_with_space(|_, _| Ok((4, None))), UPDATE_TOO_BIG);
        assert_eq!(state(&root).unwrap().1, vec![("a".into(), "save".into())]);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The container `Slot`: display name and blobs.
    fn state(root: &Path) -> Option<(String, Vec<(String, String)>)> {
        let c = Provider { root: root.into() }.container("Slot");
        let display = {
            let saves = saves_lock();
            current_named(&c.dir, "Slot", &saves).unwrap()?.display
        };
        let blobs = read(&c, None).unwrap();
        let text = |(n, d): (String, Vec<u8>)| (n, String::from_utf8(d).unwrap());
        Some((display, blobs.into_iter().map(text).collect()))
    }

    fn old_state() -> Option<(String, Vec<(String, String)>)> {
        Some(("one".into(), vec![("a".into(), "old a".into()), ("b".into(), "old b".into())]))
    }

    /// Run by the crash test in a child process; does nothing otherwise.
    #[test]
    fn crash_child() {
        let (Ok(root), Ok(op)) = (std::env::var("XGAMESAVE_TEST_CHILD"), std::env::var("XGAMESAVE_TEST_OP")) else {
            return;
        };
        let root = PathBuf::from(root);
        let hr = if op == "update" {
            update(&root, "two", &[("a", Some("new a")), ("b", None), ("c", Some("new c"))])
        } else {
            delete(&root, "Slot")
        };
        assert_eq!(hr, S_OK);
        larp_core::out::println!("FINISHED");
    }

    /// Kills a process in the middle of an update (and of a deletion) at
    /// every step: what is left is the whole old container or the whole
    /// new one.
    #[test]
    fn a_kill_at_any_step_leaves_old_or_new() {
        let new = Some(("two".into(), vec![("a".into(), "new a".into()), ("c".into(), "new c".into())]));
        for (op, after) in [("update", new), ("delete", None)] {
            let mut seen = (0, 0);
            for stop in 1.. {
                assert!(stop < 100, "{op}: never finished");
                let root = scratch("crash");
                assert_eq!(update(&root, "one", &[("a", Some("old a")), ("b", Some("old b"))]), S_OK);
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "modules::xgamesave::crash_tests::crash_child", "--nocapture"])
                    .args(["--test-threads=1"])
                    .env("XGAMESAVE_TEST_CHILD", &root)
                    .env("XGAMESAVE_TEST_OP", op)
                    .env("XGAMESAVE_TEST_STOP", stop.to_string())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let out = std::io::BufReader::new(child.stdout.take().unwrap());
                let mut finished = false;
                for line in out.lines() {
                    let line = line.unwrap();
                    if line.contains("STOPPED") {
                        break;
                    }
                    finished |= line.contains("FINISHED");
                }
                let _ = child.kill();
                child.wait().unwrap();
                let left = state(&root);
                let _ = std::fs::remove_dir_all(&root);
                if left == old_state() {
                    seen.0 += 1;
                } else {
                    assert_eq!(left, after, "{op}, killed at step {stop}");
                    seen.1 += 1;
                }
                if finished {
                    break;
                }
            }
            assert!(seen.0 > 0 && seen.1 > 1, "{op}: {seen:?}");
        }
    }

    /// A kept blob that cannot be hard-linked (NTFS allows 1024 links to a
    /// file) is copied into the new version with its exact bytes.
    #[cfg(windows)]
    #[test]
    fn a_kept_blob_past_the_link_limit_is_copied() {
        let root = scratch("links-root");
        let links = scratch("links");
        assert_eq!(update(&root, "one", &[("a", Some("old a")), ("b", Some("old b"))]), S_OK);
        const NTFS: &str = "the temp folder must be on NTFS, which allows 1024 links to a file";
        let old_b = container_dir(&root, "Slot").join("v1").join("1");
        for i in 0..1023 {
            std::fs::hard_link(&old_b, links.join(i.to_string())).expect(NTFS);
        }
        let full = std::fs::hard_link(&old_b, links.join("full")).expect_err(NTFS);
        assert_eq!(full.kind(), std::io::ErrorKind::TooManyLinks, "{NTFS}");

        assert_eq!(update(&root, "two", &[("a", Some("new a"))]), S_OK);

        let new = ("two".into(), vec![("a".into(), "new a".into()), ("b".into(), "old b".into())]);
        let left = state(&root);
        let old_gone = !old_b.exists();
        let kept = std::fs::read(links.join("0")).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&links);
        assert_eq!(left, Some(new));
        assert!(old_gone);
        assert_eq!(kept, b"old b");
    }

    #[test]
    fn blob_sizes_cannot_wrap_at_four_gib_and_toctou_size_changes_fail() {
        let max = u64::from(u32::MAX);
        assert_eq!(blob_size(0), Ok(0));
        assert_eq!(blob_size(max), Ok(u32::MAX));
        assert_eq!(blob_size(max + 1), Err(NO_ACCESS));
        assert_eq!(blob_size(u64::MAX), Err(NO_ACCESS));

        let root = scratch("toctou");
        let path = root.join("payload");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(read_payload(&path, 3).unwrap(), b"abc");
        std::fs::write(&path, b"abcd").unwrap();
        assert_eq!(read_payload(&path, 3), Err(NO_ACCESS));
        std::fs::write(&path, b"ab").unwrap();
        assert_eq!(read_payload(&path, 3), Err(NO_ACCESS));
        assert_eq!(read_payload(&path, 1 << 32), Err(NO_ACCESS));
        let _ = std::fs::remove_dir_all(&root);

        extern "system" fn record(info: *const BlobInfo, context: *mut c_void) -> bool {
            unsafe { (*context.cast::<Vec<u32>>()).push((*info).size) };
            true
        }
        let version = || Version {
            dir: PathBuf::new(),
            highest: 1,
            name: "slot".into(),
            display: String::new(),
            blobs: vec!["ok-a".into(), "large".into(), "ok-b".into()],
            blob_sizes: vec![3, 1 << 32, 0],
        };
        let mut sizes = Vec::<u32>::new();
        let ctx = (&raw mut sizes).cast();
        assert_eq!(report_blobs(version(), "", ctx, record), NO_ACCESS);
        assert!(sizes.is_empty());
        assert_eq!(report_blobs(version(), "ok-", ctx, record), S_OK);
        assert_eq!(sizes, [3, 0]);
    }

    #[test]
    fn async_submit_runs_in_fifo_order_without_holding_mutex_during_disk_io() {
        let root = scratch("fifo");
        let slot = Provider { root: root.clone() }.container("slot");
        let mut q = std::ptr::null();
        assert_eq!(xasync::XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut first = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let mut second = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let mut u1 = std::ptr::null_mut();
        assert_eq!(create_update(std::ptr::null(), &slot, c"Slot".as_ptr(), &mut u1), S_OK);
        assert_eq!(write_blob(std::ptr::null(), u1, c"v".as_ptr(), b"old".as_ptr(), 3), S_OK);
        assert_eq!(submit_async(std::ptr::null(), u1, &mut first), S_OK);
        close_update(std::ptr::null(), u1);

        let mut u2 = std::ptr::null_mut();
        assert_eq!(create_update(std::ptr::null(), &slot, c"Slot".as_ptr(), &mut u2), S_OK);
        assert_eq!(write_blob(std::ptr::null(), u2, c"v".as_ptr(), b"new".as_ptr(), 3), S_OK);
        assert_eq!(submit_async(std::ptr::null(), u2, &mut second), S_OK);
        close_update(std::ptr::null(), u2);

        // Synchronous read joins the FIFO behind both async commits.
        assert_eq!(read(&slot, None).unwrap(), [("v".into(), b"new".to_vec())]);
        assert_eq!(xasync::XAsyncGetStatus(&mut first, true), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut second, true), S_OK);
        xasync::XTaskQueueCloseHandle(q);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_staged_version(dir: &Path, number: u64, name: &str, display: &str, blobs: &[(&str, &[u8])]) -> PathBuf {
        let staged = dir.join(format!("v{number}.new"));
        std::fs::create_dir_all(&staged).unwrap();
        for (i, (_, data)) in blobs.iter().enumerate() {
            std::fs::write(staged.join(i.to_string()), data).unwrap();
        }
        let names: Vec<&str> = blobs.iter().map(|(n, _)| *n).collect();
        std::fs::write(staged.join(BLOB_COUNT), &(names.len() as u32).to_le_bytes()).unwrap();
        std::fs::write(staged.join(MANIFEST), manifest(name, display, &names)).unwrap();
        staged
    }

    #[test]
    fn rescue_staged_transitions_rescuing_only_complete_newer_versions() {
        let root = scratch("rescue-steps");
        let dir = container_dir(&root, "Slot");
        let c = Container { dir: dir.clone(), name: "Slot".into() };

        // 1. Initial save crashed after writing manifest (before rename): complete v1.new is rescued.
        write_staged_version(&dir, 1, "Slot", "init", &[("a", b"first")]);
        assert_eq!(read(&c, None).unwrap(), [("a".into(), b"first".to_vec())]);
        assert!(dir.join("v1").is_dir());
        assert!(!dir.join("v1.new").exists());

        // 2. Crash after writing blobs only (before BLOB_COUNT & MANIFEST): v1 stays intact.
        let v2_blobs = dir.join("v2.new");
        std::fs::create_dir_all(&v2_blobs).unwrap();
        std::fs::write(v2_blobs.join("0"), b"partial").unwrap();
        assert_eq!(read(&c, None).unwrap(), [("a".into(), b"first".to_vec())]);
        assert!(dir.join("v1").is_dir());
        assert!(!dir.join("v2").exists());
        assert!(!v2_blobs.exists());

        // 3. Crash after writing blobs + BLOB_COUNT (before MANIFEST): v1 stays intact.
        let v2_count = dir.join("v2.new");
        std::fs::create_dir_all(&v2_count).unwrap();
        std::fs::write(v2_count.join("0"), b"partial").unwrap();
        std::fs::write(v2_count.join(BLOB_COUNT), 1u32.to_le_bytes()).unwrap();
        assert_eq!(read(&c, None).unwrap(), [("a".into(), b"first".to_vec())]);
        assert!(dir.join("v1").is_dir());
        assert!(!dir.join("v2").exists());
        assert!(!v2_count.exists());

        // 4. Crash after writing blobs + BLOB_COUNT + MANIFEST (before rename): v2.new is rescued to v2.
        write_staged_version(&dir, 2, "Slot", "rescued", &[("a", b"second")]);
        assert_eq!(read(&c, None).unwrap(), [("a".into(), b"second".to_vec())]);
        assert!(dir.join("v2").is_dir());
        assert!(!dir.join("v2.new").exists());
        assert!(!dir.join("v1").exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rescue_two_candidate_generations_and_never_overwrite_existing_committed() {
        let root = scratch("rescue-multi");

        // A. Two complete .new candidates above v1 -> rescues highest (v3.new -> v3).
        let dir_a = container_dir(&root, "SlotA");
        let ca = Container { dir: dir_a.clone(), name: "SlotA".into() };
        commit(&dir_a, 1, "SlotA", "one", &[("a", Source::Data(b"v1"))]).unwrap();
        write_staged_version(&dir_a, 2, "SlotA", "two", &[("a", b"v2")]);
        write_staged_version(&dir_a, 3, "SlotA", "three", &[("a", b"v3")]);
        assert_eq!(read(&ca, None).unwrap(), [("a".into(), b"v3".to_vec())]);
        assert!(dir_a.join("v3").is_dir());
        assert!(!dir_a.join("v1").exists());
        assert!(!dir_a.join("v2.new").exists());
        assert!(!dir_a.join("v3.new").exists());

        // B. Newer incomplete v3.new + older complete v2.new above v1 -> rescues v2.new -> v2.
        let dir_b = container_dir(&root, "SlotB");
        let cb = Container { dir: dir_b.clone(), name: "SlotB".into() };
        commit(&dir_b, 1, "SlotB", "one", &[("a", Source::Data(b"v1"))]).unwrap();
        write_staged_version(&dir_b, 2, "SlotB", "two", &[("a", b"v2")]);
        let bad_v3 = write_staged_version(&dir_b, 3, "SlotB", "three", &[("a", b"v3")]);
        std::fs::write(bad_v3.join(MANIFEST), b"torn").unwrap();
        assert_eq!(read(&cb, None).unwrap(), [("a".into(), b"v2".to_vec())]);
        assert!(dir_b.join("v2").is_dir());
        assert!(!dir_b.join("v3").exists());
        assert!(!dir_b.join("v1").exists());
        assert!(!dir_b.join("v3.new").exists());

        // C. Existing committed v2 must NEVER be overwritten by v2.new (or displaced by older v1.new).
        let dir_c = container_dir(&root, "SlotC");
        let cc = Container { dir: dir_c.clone(), name: "SlotC".into() };
        commit(&dir_c, 1, "SlotC", "one", &[("a", Source::Data(b"v1"))]).unwrap();
        commit(&dir_c, 2, "SlotC", "two", &[("a", Source::Data(b"committed-v2"))]).unwrap();
        write_staged_version(&dir_c, 2, "SlotC", "two-new", &[("a", b"staged-v2-new")]);
        write_staged_version(&dir_c, 1, "SlotC", "one-new", &[("a", b"staged-v1-new")]);
        assert_eq!(read(&cc, None).unwrap(), [("a".into(), b"committed-v2".to_vec())]);
        assert!(dir_c.join("v2").is_dir());
        assert!(!dir_c.join("v2.new").exists());
        assert!(!dir_c.join("v1.new").exists());

        // D. Existing broken v2 must STILL never be overwritten by v2.new; v1 remains selected.
        let dir_d = container_dir(&root, "SlotD");
        let cd = Container { dir: dir_d.clone(), name: "SlotD".into() };
        commit(&dir_d, 1, "SlotD", "one", &[("a", Source::Data(b"committed-v1"))]).unwrap();
        std::fs::create_dir_all(dir_d.join("v2")).unwrap();
        std::fs::write(dir_d.join("v2").join(MANIFEST), b"torn").unwrap();
        write_staged_version(&dir_d, 2, "SlotD", "two-new", &[("a", b"staged-v2-new")]);
        assert_eq!(read(&cd, None).unwrap(), [("a".into(), b"committed-v1".to_vec())]);
        assert!(dir_d.join("v1").is_dir());
        assert_eq!(std::fs::read(dir_d.join("v2").join(MANIFEST)).unwrap(), b"torn");
        assert!(!dir_d.join("v2.new").exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rescue_failed_rename_retains_prior_committed_version_and_staged_dir() {
        let root = scratch("rescue-fail-rename");
        let dir = container_dir(&root, "Slot");
        let c = Container { dir: dir.clone(), name: "Slot".into() };
        commit(&dir, 1, "Slot", "one", &[("a", Source::Data(b"prior-v1"))]).unwrap();
        write_staged_version(&dir, 2, "Slot", "two", &[("a", b"staged-v2")]);

        // Inject a rename failure under `saves_lock`: v1 must stay intact and be returned,
        // and v2.new must not be discarded before a rescue succeeds.
        let mut rename_calls = 0usize;
        {
            let saves = saves_lock();
            let v = current_with_rename(&dir, &saves, |_, _| {
                rename_calls += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated rename failure",
                ))
            })
            .unwrap()
            .expect("prior committed v1 must still be selected");
            assert_eq!(v.dir, dir.join("v1"));
            assert_eq!(v.display, "one");
        }
        assert_eq!(rename_calls, 1);
        assert!(dir.join("v1").is_dir(), "v1 must never be pruned when rescue fails");
        assert!(!dir.join("v2").exists());
        assert!(dir.join("v2.new").is_dir(), "v2.new kept when rename fails transiently");

        // Subsequent normal open succeeds in rescuing v2.new -> v2.
        assert_eq!(read(&c, None).unwrap(), [("a".into(), b"staged-v2".to_vec())]);
        assert!(dir.join("v2").is_dir());
        assert!(!dir.join("v2.new").exists());
        assert!(!dir.join("v1").exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rescue_sole_staged_failure_propagates_error_and_preserves_staged_dir() {
        let root = scratch("rescue-sole-fail");
        let dir = container_dir(&root, "Slot");
        write_staged_version(&dir, 1, "Slot", "sole", &[("a", b"sole-v1")]);

        {
            let saves = saves_lock();
            let err = match current_with_rename(&dir, &saves, |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated sole rescue failure",
                ))
            }) {
                Err(e) => e,
                Ok(_) => panic!("sole failed rescue must propagate error instead of returning Ok(None)"),
            };
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        }
        assert!(dir.join("v1.new").is_dir(), "sole v1.new must remain intact on disk");
        assert!(!dir.join("v1").exists());

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_SHARE_READ: u32 = 1;
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(dir.join("v1.new").join("0"))
                .unwrap();

            assert_eq!(
                containers_checked(&root, &saves_lock()),
                Err(OUT_OF_REACH),
                "containers_checked must propagate OUT_OF_REACH when sole v1.new rescue fails"
            );
            let update = Update {
                dir: dir.clone(),
                name: "Slot".into(),
                display: Some("overwrite".into()),
                changes: vec![("a".into(), Some(b"new-data".to_vec()))],
            };
            assert_eq!(
                update.submit_with_space(|_, _| Ok((0, Some(QUOTA)))),
                NO_ACCESS,
                "apply_with_space must abort without touching sole v1.new"
            );
            assert!(dir.join("v1.new").is_dir());
            assert!(!dir.join("v1").exists());
            assert!(!dir.join("v2").exists());
            assert_eq!(std::fs::read(dir.join("v1.new").join("0")).unwrap(), b"sole-v1");
        }

        // Also check corrupt committed dir + newer complete .new failing rescue preserves real error.
        let dir_corrupt = container_dir(&root, "CorruptSlot");
        std::fs::create_dir_all(dir_corrupt.join("v1")).unwrap();
        std::fs::write(dir_corrupt.join("v1").join(MANIFEST), b"torn").unwrap();
        write_staged_version(&dir_corrupt, 2, "CorruptSlot", "two", &[("a", b"v2")]);
        {
            let saves = saves_lock();
            let err = match current_with_rename(&dir_corrupt, &saves, |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "locked newer rescue",
                ))
            }) {
                Err(e) => e,
                Ok(_) => panic!("real rescue error must not be downgraded to InvalidData"),
            };
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        }
        assert!(dir_corrupt.join("v2.new").is_dir());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rescue_two_failed_or_partial_staged_candidates_above_committed_version() {
        let root = scratch("rescue-two-candidates");

        // (a) v3.new fails, v2.new succeeds -> selects v2, preserves v3.new, bumps highest >= 3.
        let dir_a = container_dir(&root, "SlotA");
        commit(&dir_a, 1, "SlotA", "one", &[("a", Source::Data(b"v1"))]).unwrap();
        write_staged_version(&dir_a, 2, "SlotA", "two", &[("a", b"v2")]);
        write_staged_version(&dir_a, 3, "SlotA", "three", &[("a", b"v3")]);
        {
            let saves = saves_lock();
            let v = current_with_rename(&dir_a, &saves, |from, to| {
                if from.file_name().is_some_and(|n| n == "v3.new") {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "v3.new locked",
                    ))
                } else {
                    std::fs::rename(from, to)
                }
            })
            .unwrap()
            .expect("v2.new should be rescued after v3.new fails");
            assert_eq!(v.dir, dir_a.join("v2"));
            assert_eq!(v.highest, 3);
            assert_eq!(v.display, "two");
        }
        assert!(dir_a.join("v2").is_dir());
        assert!(dir_a.join("v3.new").is_dir(), "failed v3.new must stay intact");
        assert!(!dir_a.join("v2.new").exists());
        assert!(!dir_a.join("v1").exists());

        // (b) Both v3.new and v2.new fail -> selects v1, keeps both intact, highest == 3,
        // and subsequent apply_with_space stages past v3.new (at v4) without deleting preserved .new dirs.
        let dir_b = container_dir(&root, "SlotB");
        commit(&dir_b, 1, "SlotB", "one", &[("a", Source::Data(b"v1"))]).unwrap();
        write_staged_version(&dir_b, 2, "SlotB", "two", &[("a", b"v2")]);
        write_staged_version(&dir_b, 3, "SlotB", "three", &[("a", b"v3")]);
        {
            let saves = saves_lock();
            let v = current_with_rename(&dir_b, &saves, |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "both staged dirs locked",
                ))
            })
            .unwrap()
            .expect("v1 must remain selected when both staged rescues fail");
            assert_eq!(v.dir, dir_b.join("v1"));
            assert_eq!(v.highest, 3);
        }
        assert!(dir_b.join("v1").is_dir());
        assert!(dir_b.join("v2.new").is_dir());
        assert!(dir_b.join("v3.new").is_dir());

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_SHARE_READ: u32 = 1;
            let _hold_v2 = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(dir_b.join("v2.new").join("0"))
                .unwrap();
            let _hold_v3 = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(dir_b.join("v3.new").join("0"))
                .unwrap();

            let update = Update {
                dir: dir_b.clone(),
                name: "SlotB".into(),
                display: Some("four".into()),
                changes: vec![("a".into(), Some(b"v4".to_vec()))],
            };
            assert_eq!(update.submit_with_space(|_, _| Ok((0, Some(QUOTA)))), S_OK);
            assert!(dir_b.join("v4").is_dir(), "apply_with_space must stage past v3.new at v4");
            assert!(dir_b.join("v2.new").is_dir(), "preserved v2.new must not be deleted");
            assert!(dir_b.join("v3.new").is_dir(), "preserved v3.new must not be deleted");
            assert_eq!(std::fs::read(dir_b.join("v2.new").join("0")).unwrap(), b"v2");
            assert_eq!(std::fs::read(dir_b.join("v3.new").join("0")).unwrap(), b"v3");
        }

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rescue_prefers_out_of_reach_error_across_multiple_failed_sole_candidates() {
        let root = scratch("rescue-prefer-oor");
        for (slot_name, non_oor_first) in [("NonOorFirst", true), ("OorFirst", false)] {
            let dir = container_dir(&root, slot_name);
            write_staged_version(&dir, 1, slot_name, "one", &[("a", b"v1")]);
            write_staged_version(&dir, 2, slot_name, "two", &[("a", b"v2")]);
            let saves = saves_lock();
            let err = match current_with_rename(&dir, &saves, |from, _| {
                let is_v2 = from.file_name().is_some_and(|n| n == "v2.new");
                let return_oor = if non_oor_first { !is_v2 } else { is_v2 };
                if return_oor {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "access denied",
                    ))
                } else {
                    Err(std::io::Error::other("transient non-oor rename error"))
                }
            }) {
                Err(e) => e,
                Ok(_) => panic!("all sole candidates failing must return Err"),
            };
            assert!(
                is_out_of_reach_io(&err),
                "{slot_name}: expected OUT_OF_REACH error, got {err:?}"
            );
            assert!(dir.join("v1.new").is_dir(), "{slot_name}: v1.new must remain intact");
            assert!(dir.join("v2.new").is_dir(), "{slot_name}: v2.new must remain intact");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
