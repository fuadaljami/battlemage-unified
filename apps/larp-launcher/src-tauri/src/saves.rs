//! XGameSave inspector, player profiles, SHA-256 Save History with live watcher support,
//! atomic `v<max+1>` restore, and hardened ZIP/folder import/export.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths::is_reparse_point;
use crate::sdk::{compute_sha256_file, hex_lower};
use crate::settings_io::ensure_write_unlocked;
use crate::state::atomic_write;

pub const MAX_ZIP_ENTRIES: usize = 4096;
pub const MAX_ZIP_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB
pub const AUTO_SNAPSHOT_KEEP_LIMIT: usize = 20;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSlotInfo {
    pub xuid: String,
    pub scid: String,
    pub container_dir: String,
    pub container_name: String,
    pub display_name: String,
    pub label: String,
    pub version: u64,
    pub size_kib: u64,
    pub modified_epoch: u64,
    pub is_sarc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerProfileInfo {
    pub name: String,
    pub active: bool,
    pub slot_count: usize,
    pub last_modified_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFileEntry {
    pub rel_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotIndex {
    pub id: String,
    pub title_id: String,
    pub trigger: String,
    pub created_epoch: u64,
    pub total_bytes: u64,
    pub files: Vec<SnapshotFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotInfo {
    pub id: String,
    pub title_id: String,
    pub trigger: String,
    pub created_epoch: u64,
    pub file_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotVerifyResult {
    pub id: String,
    pub ok: bool,
    pub checked_files: usize,
    pub missing_files: Vec<String>,
    pub mismatched_files: Vec<String>,
    pub unexpected_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub snapshot_id: String,
    pub backup_snapshot_id: Option<String>,
    pub restored_containers: usize,
    pub restored_files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSavesResult {
    pub backup_snapshot_id: Option<String>,
    pub imported_files: usize,
    pub total_bytes: u64,
    pub slots_found: usize,
}

pub fn save_history_root(launcher_data_dir: &Path) -> PathBuf {
    launcher_data_dir.join("save-history")
}

fn plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m))
}

fn plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !is_reparse_point(&m))
}

pub fn version_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('v')?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Parses XGameSave `manifest`: length-prefixed UTF-8 strings (u32 LE):
/// `[container_name, display_name, blob_0, blob_1, ...]`.
pub fn parse_manifest(bytes: &[u8]) -> Option<(String, String, Vec<String>)> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (len_bytes, tail) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len_bytes) as usize;
        let slice = tail.get(..len)?;
        out.push(String::from_utf8(slice.to_vec()).ok()?);
        rest = &tail[len..];
    }
    if out.len() < 2 {
        return None;
    }
    let blobs = out.split_off(2);
    let display = out.pop().unwrap();
    let name = out.pop().unwrap();
    Some((name, display, blobs))
}

fn is_complete_version_dir(vdir: &Path) -> Option<(String, String, Vec<String>, u64)> {
    if !plain_dir(vdir) {
        return None;
    }
    let manifest_path = vdir.join("manifest");
    if !plain_file(&manifest_path) {
        return None;
    }
    let manifest_bytes = fs::read(&manifest_path).ok()?;
    let (name, display, blobs) = parse_manifest(&manifest_bytes)?;

    // Optional `blobs` count file (u32 LE) written by larp-hle xgamesave.
    let blobs_count_path = vdir.join("blobs");
    if plain_file(&blobs_count_path) {
        let count_bytes = fs::read(&blobs_count_path).ok()?;
        if count_bytes != (blobs.len() as u32).to_le_bytes() {
            return None;
        }
    }

    let mut total_bytes = manifest_bytes.len() as u64;
    for i in 0..blobs.len() {
        let blob_path = vdir.join(i.to_string());
        let meta = fs::symlink_metadata(&blob_path).ok()?;
        if !meta.is_file() || is_reparse_point(&meta) {
            return None;
        }
        total_bytes = total_bytes.saturating_add(meta.len());
    }
    Some((name, display, blobs, total_bytes))
}

/// Finds the highest complete committed `v<N>` inside `container_dir`, ignoring `.new` / `.gone`.
pub fn highest_complete_version(container_dir: &Path) -> Option<(u64, PathBuf, String, String, u64)> {
    let entries = fs::read_dir(container_dir).ok()?;
    let mut versions: Vec<(u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.ends_with(".new") || name_str.ends_with(".gone") {
            continue;
        }
        if let Some(n) = version_number(&name_str) {
            versions.push((n, entry.path()));
        }
    }
    versions.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    for (n, vdir) in versions {
        if let Some((name, display, _blobs, total_bytes)) = is_complete_version_dir(&vdir) {
            return Some((n, vdir, name, display, total_bytes));
        }
    }
    None
}

/// Finds highest numeric `v<N>` directory number (even if incomplete) so restore picks `max + 1`.
fn highest_any_version_number(container_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(container_dir) else {
        return 0;
    };
    let mut max_n = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if let Some(n) = version_number(&s) {
            max_n = max_n.max(n);
        }
    }
    max_n
}

fn modified_epoch(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Read-only best-effort label extraction from header blob `0` when display name is empty.
fn extract_header_label(vdir: &Path, display: &str, container_name: &str) -> String {
    if !display.trim().is_empty() {
        return display.trim().to_owned();
    }
    if let Ok(mut f) = File::open(vdir.join("0")) {
        let mut head = [0u8; 256];
        if let Ok(n) = f.read(&mut head) {
            let slice = &head[..n];
            // Check for printable UTF-16LE run of >= 6 chars (common in Xbox save headers).
            if let Some(lbl) = scan_utf16_label(slice) {
                return lbl;
            }
            // Fallback: printable ASCII run of >= 6 chars.
            if let Some(lbl) = scan_ascii_label(slice) {
                return lbl;
            }
        }
    }
    container_name.to_owned()
}

fn scan_utf16_label(bytes: &[u8]) -> Option<String> {
    let mut best = String::new();
    let mut cur = String::new();
    for pair in bytes.chunks_exact(2) {
        let w = u16::from_le_bytes([pair[0], pair[1]]);
        if (0x20..=0x7E).contains(&w) {
            cur.push(w as u8 as char);
        } else {
            if cur.trim().len() >= 6 && cur.len() > best.len() {
                best = cur.trim().to_owned();
            }
            cur.clear();
        }
    }
    if cur.trim().len() >= 6 && cur.len() > best.len() {
        best = cur.trim().to_owned();
    }
    (!best.is_empty()).then(|| best.chars().take(64).collect())
}

fn scan_ascii_label(bytes: &[u8]) -> Option<String> {
    let mut best = String::new();
    let mut cur = String::new();
    for &b in bytes {
        if (0x20..=0x7E).contains(&b) {
            cur.push(b as char);
        } else {
            if cur.trim().len() >= 6 && cur.len() > best.len() {
                best = cur.trim().to_owned();
            }
            cur.clear();
        }
    }
    if cur.trim().len() >= 6 && cur.len() > best.len() {
        best = cur.trim().to_owned();
    }
    (!best.is_empty()).then(|| best.chars().take(64).collect())
}

/// Lists all committed save slots under `data/<TitleId>/saves/<XUID>/<config>/<container>~<hash>/v<N>/`.
pub fn list_save_slots(saves_dir: &Path) -> Vec<SaveSlotInfo> {
    let mut slots = Vec::new();
    if !plain_dir(saves_dir) {
        return slots;
    }
    let Ok(xuids) = fs::read_dir(saves_dir) else {
        return slots;
    };
    for xuid_entry in xuids.flatten() {
        let xuid_path = xuid_entry.path();
        if !plain_dir(&xuid_path) {
            continue;
        }
        let xuid = xuid_entry.file_name().to_string_lossy().into_owned();
        let Ok(scids) = fs::read_dir(&xuid_path) else {
            continue;
        };
        for scid_entry in scids.flatten() {
            let scid_path = scid_entry.path();
            if !plain_dir(&scid_path) {
                continue;
            }
            let scid = scid_entry.file_name().to_string_lossy().into_owned();
            let Ok(containers) = fs::read_dir(&scid_path) else {
                continue;
            };
            for cont_entry in containers.flatten() {
                let cont_path = cont_entry.path();
                if !plain_dir(&cont_path) {
                    continue;
                }
                let cont_dir_name = cont_entry.file_name().to_string_lossy().into_owned();
                if cont_dir_name.ends_with(".gone") || cont_dir_name.ends_with(".new") {
                    continue;
                }
                if let Some((ver, vdir, cname, display, total_bytes)) =
                    highest_complete_version(&cont_path)
                {
                    let is_sarc = cname.starts_with("SARC") || cont_dir_name.starts_with("SARC");
                    let label = extract_header_label(&vdir, &display, &cname);
                    let mtime = modified_epoch(&vdir.join("manifest")).max(modified_epoch(&vdir));
                    slots.push(SaveSlotInfo {
                        xuid: xuid.clone(),
                        scid: scid.clone(),
                        container_dir: cont_dir_name,
                        container_name: cname,
                        display_name: display,
                        label,
                        version: ver,
                        size_kib: total_bytes.div_ceil(1024),
                        modified_epoch: mtime,
                        is_sarc,
                    });
                }
            }
        }
    }
    slots.sort_by(|a, b| {
        b.modified_epoch
            .cmp(&a.modified_epoch)
            .then_with(|| a.container_name.cmp(&b.container_name))
    });
    slots
}

/// Scans highest complete committed `v<N>` for every `SARC*` container (for the 2s live watcher).
pub fn scan_live_sarc_versions(saves_dir: &Path) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    for slot in list_save_slots(saves_dir) {
        if slot.is_sarc {
            let key = format!("{}/{}/{}", slot.xuid, slot.scid, slot.container_dir);
            map.insert(key, slot.version);
        }
    }
    map
}

fn format_timestamp_id(epoch: u64, trigger: &str) -> String {
    // Civil date/time from Unix epoch (Howard Hinnant algorithm — zero extra crates).
    let secs_of_day = epoch % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = (epoch / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    let clean_trigger: String = trigger
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{year:04}{m:02}{d:02}-{hour:02}{minute:02}{second:02}-{clean_trigger}")
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn collect_plain_save_files(root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = Vec::new();
    if !plain_dir(root) {
        return Ok(out);
    }
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("Failed reading {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("Failed stating {}: {e}", path.display()))?;
            if is_reparse_point(&meta) {
                return Err(format!(
                    "Refusing symlink/junction inside saves: {}",
                    path.display()
                ));
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // Skip transient XGameSave staging / deleted folders
            if name.ends_with(".new") || name.ends_with(".gone") {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_dir() {
                stack.push((path, rel));
            } else if meta.is_file() {
                out.push((rel, path));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Creates a Save History snapshot with per-file SHA-256 `index.json`.
pub fn create_snapshot(
    saves_dir: &Path,
    history_root: &Path,
    title_id: &str,
    trigger: &str,
) -> Result<Option<SnapshotInfo>, String> {
    let files = collect_plain_save_files(saves_dir)?;
    if files.is_empty() {
        return Ok(None);
    }

    let created_epoch = now_epoch();
    let title_history = history_root.join(title_id);
    fs::create_dir_all(&title_history)
        .map_err(|e| format!("Failed creating history dir {}: {e}", title_history.display()))?;

    let base_id = format_timestamp_id(created_epoch, trigger);
    let mut id = base_id.clone();
    let mut suffix = 1u32;
    while title_history.join(&id).exists() {
        id = format!("{base_id}-{suffix}");
        suffix += 1;
    }

    let snap_dir = title_history.join(&id);
    let files_dir = snap_dir.join("files");
    fs::create_dir_all(&files_dir)
        .map_err(|e| format!("Failed creating snapshot dir {}: {e}", files_dir.display()))?;

    let mut entries = Vec::with_capacity(files.len());
    let mut total_bytes: u64 = 0;

    let copy_result = (|| -> Result<(), String> {
        for (rel, src) in &files {
            let dest = files_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;
            }
            let bytes = fs::read(src)
                .map_err(|e| format!("Failed reading {}: {e}", src.display()))?;
            let sha = hex_lower(&Sha256::digest(&bytes));
            let size = bytes.len() as u64;
            fs::write(&dest, &bytes)
                .map_err(|e| format!("Failed writing {}: {e}", dest.display()))?;
            total_bytes = total_bytes.saturating_add(size);
            entries.push(SnapshotFileEntry {
                rel_path: rel.clone(),
                size_bytes: size,
                sha256: sha,
            });
        }
        let index = SnapshotIndex {
            id: id.clone(),
            title_id: title_id.to_owned(),
            trigger: trigger.to_owned(),
            created_epoch,
            total_bytes,
            files: entries,
        };
        let json = serde_json::to_vec_pretty(&index)
            .map_err(|e| format!("Failed serializing snapshot index: {e}"))?;
        atomic_write(&snap_dir.join("index.json"), &json)?;
        Ok(())
    })();

    if let Err(e) = copy_result {
        let _ = fs::remove_dir_all(&snap_dir);
        return Err(e);
    }

    if is_auto_snapshot_trigger(trigger) {
        let _ = prune_auto_snapshots(history_root, title_id, AUTO_SNAPSHOT_KEEP_LIMIT);
    }

    Ok(Some(SnapshotInfo {
        id,
        title_id: title_id.to_owned(),
        trigger: trigger.to_owned(),
        created_epoch,
        file_count: files.len(),
        total_bytes,
    }))
}

pub fn list_snapshots(history_root: &Path, title_id: &str) -> Result<Vec<SnapshotInfo>, String> {
    let dir = history_root.join(title_id);
    if !plain_dir(&dir) {
        return Ok(Vec::new());
    }
    let mut list = Vec::new();
    let entries = fs::read_dir(&dir)
        .map_err(|e| format!("Failed reading {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !plain_dir(&path) {
            continue;
        }
        let idx_path = path.join("index.json");
        let Ok(bytes) = fs::read(&idx_path) else {
            continue;
        };
        let Ok(idx) = serde_json::from_slice::<SnapshotIndex>(&bytes) else {
            continue;
        };
        list.push(SnapshotInfo {
            id: idx.id,
            title_id: idx.title_id,
            trigger: idx.trigger,
            created_epoch: idx.created_epoch,
            file_count: idx.files.len(),
            total_bytes: idx.total_bytes,
        });
    }
    list.sort_by(|a, b| b.created_epoch.cmp(&a.created_epoch).then_with(|| b.id.cmp(&a.id)));
    Ok(list)
}

/// Returns true only for automatic lifecycle snapshot triggers (normalized with `_`).
/// Never matches `manual`, `before_import`, `before_restore`, `profile_switch`, or custom labels.
pub fn is_auto_snapshot_trigger(trigger: &str) -> bool {
    matches!(
        trigger.trim().to_ascii_lowercase().replace('-', "_").as_str(),
        "live_commit" | "before_launch" | "after_clean_exit"
    )
}

/// Keeps the newest `keep_limit` automatic snapshots for `title_id` and removes older
/// automatic snapshot folders strictly inside `history_root`.
/// Protected triggers (`manual`, `before_import`, `before_restore`, `profile_switch`, etc.)
/// are never deleted.
pub fn prune_auto_snapshots(
    history_root: &Path,
    title_id: &str,
    keep_limit: usize,
) -> Result<usize, String> {
    validate_snapshot_id(title_id)?;
    let title_dir = history_root.join(title_id);
    if !plain_dir(&title_dir) {
        return Ok(0);
    }
    let all = list_snapshots(history_root, title_id)?;
    let mut deleted = 0usize;
    for snap in all
        .into_iter()
        .filter(|s| is_auto_snapshot_trigger(&s.trigger))
        .skip(keep_limit)
    {
        if validate_snapshot_id(&snap.id).is_err() {
            continue;
        }
        let snap_path = title_dir.join(&snap.id);
        if !snap_path.starts_with(&title_dir) || !plain_dir(&snap_path) {
            continue;
        }
        fs::remove_dir_all(&snap_path)
            .map_err(|e| format!("Failed pruning old snapshot '{}': {e}", snap.id))?;
        deleted += 1;
    }
    Ok(deleted)
}

fn validate_snapshot_id(snapshot_id: &str) -> Result<(), String> {
    if snapshot_id.is_empty()
        || snapshot_id.contains("..")
        || snapshot_id.contains('/')
        || snapshot_id.contains('\\')
        || snapshot_id.contains(':')
    {
        return Err("Invalid snapshot id.".to_owned());
    }
    Ok(())
}

fn validate_rel_path(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty()
        || rel.contains('\\')
        || rel.starts_with('/')
        || rel.contains(':')
        || rel.contains('\0')
    {
        return Err(format!("Invalid relative path in snapshot: '{rel}'"));
    }
    let mut out = PathBuf::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("Invalid relative path component in snapshot: '{rel}'"));
        }
        let seg_path = Path::new(seg);
        let mut comps = seg_path.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => out.push(seg),
            _ => return Err(format!("Invalid relative path in snapshot: '{rel}'")),
        }
    }
    if out.as_os_str().is_empty() || !out.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("Invalid relative path in snapshot: '{rel}'"));
    }
    Ok(out)
}

fn join_under_root(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = validate_rel_path(rel)?;
    let joined = root.join(&rel_path);
    if !joined.starts_with(root) {
        return Err(format!("Snapshot path escapes target root: '{rel}'"));
    }
    Ok(joined)
}

/// Re-hashes every file in `snapshot_id` against its `index.json`.
pub fn verify_snapshot(
    history_root: &Path,
    title_id: &str,
    snapshot_id: &str,
) -> Result<SnapshotVerifyResult, String> {
    validate_snapshot_id(snapshot_id)?;
    let snap_dir = history_root.join(title_id).join(snapshot_id);
    let idx_bytes = fs::read(snap_dir.join("index.json"))
        .map_err(|e| format!("Snapshot '{snapshot_id}' index not found: {e}"))?;
    let index: SnapshotIndex = serde_json::from_slice(&idx_bytes)
        .map_err(|e| format!("Snapshot '{snapshot_id}' index is corrupt: {e}"))?;

    let files_dir = snap_dir.join("files");
    let mut missing_files = Vec::new();
    let mut mismatched_files = Vec::new();
    let mut expected_set = BTreeSet::new();

    for entry in &index.files {
        expected_set.insert(entry.rel_path.clone());
        let target = join_under_root(&files_dir, &entry.rel_path)?;
        if !plain_file(&target) {
            missing_files.push(entry.rel_path.clone());
            continue;
        }
        match compute_sha256_file(&target) {
            Ok(actual) if actual == entry.sha256 => {}
            _ => mismatched_files.push(entry.rel_path.clone()),
        }
    }

    let mut unexpected_files = Vec::new();
    if let Ok(actual_files) = collect_plain_save_files(&files_dir) {
        for (rel, _) in actual_files {
            if !expected_set.contains(&rel) {
                unexpected_files.push(rel);
            }
        }
    }

    let ok = missing_files.is_empty() && mismatched_files.is_empty() && unexpected_files.is_empty();
    Ok(SnapshotVerifyResult {
        id: snapshot_id.to_owned(),
        ok,
        checked_files: index.files.len(),
        missing_files,
        mismatched_files,
        unexpected_files,
    })
}

/// Restores a verified snapshot into `saves_dir`.
/// Refuses while `larp.exe` is running, backs up current saves first, and commits each
/// versioned XGameSave container as a new `v<max+1>` atomically!
pub fn restore_snapshot(
    saves_dir: &Path,
    history_root: &Path,
    title_id: &str,
    snapshot_id: &str,
    larp_running: bool,
) -> Result<RestoreResult, String> {
    ensure_write_unlocked(larp_running)?;
    let verification = verify_snapshot(history_root, title_id, snapshot_id)?;
    if !verification.ok {
        return Err(format!(
            "Snapshot '{snapshot_id}' failed integrity check (missing: {}, mismatched: {}, unexpected: {}).",
            verification.missing_files.len(),
            verification.mismatched_files.len(),
            verification.unexpected_files.len()
        ));
    }

    let backup = create_snapshot(saves_dir, history_root, title_id, "before_restore")?;
    let snap_files_dir = history_root.join(title_id).join(snapshot_id).join("files");

    let idx_bytes = fs::read(history_root.join(title_id).join(snapshot_id).join("index.json"))
        .map_err(|e| format!("Failed reading snapshot index: {e}"))?;
    let index: SnapshotIndex = serde_json::from_slice(&idx_bytes)
        .map_err(|e| format!("Failed parsing snapshot index: {e}"))?;

    fs::create_dir_all(saves_dir)
        .map_err(|e| format!("Failed creating {}: {e}", saves_dir.display()))?;

    // Group snapshot files by versioned container (`<xuid>/<scid>/<container>/v<N>/<file>`).
    let mut container_versions: BTreeMap<(String, String, String), (u64, Vec<(String, PathBuf)>)> =
        BTreeMap::new();
    let mut non_versioned: Vec<(String, PathBuf)> = Vec::new();

    for entry in &index.files {
        let src = join_under_root(&snap_files_dir, &entry.rel_path)?;
        let parts: Vec<&str> = entry.rel_path.split('/').collect();
        if parts.len() == 5
            && let Some(ver) = version_number(parts[3])
        {
            let key = (
                parts[0].to_owned(),
                parts[1].to_owned(),
                parts[2].to_owned(),
            );
            let slot = container_versions
                .entry(key)
                .or_insert_with(|| (ver, Vec::new()));
            if ver > slot.0 {
                slot.0 = ver;
                slot.1.clear();
            }
            if ver == slot.0 {
                slot.1.push((parts[4].to_owned(), src));
            }
        } else {
            non_versioned.push((entry.rel_path.clone(), src));
        }
    }

    // Stage ALL versioned containers first (`v<next>.new/`) before committing any rename.
    let mut staged_containers: Vec<(PathBuf, PathBuf, usize)> = Vec::new();
    for ((xuid, scid, cont), (_snap_ver, files)) in container_versions {
        let cont_dir = saves_dir.join(&xuid).join(&scid).join(&cont);
        if let Err(e) = fs::create_dir_all(&cont_dir) {
            for (s, _, _) in &staged_containers {
                let _ = fs::remove_dir_all(s);
            }
            return Err(format!("Failed creating {}: {e}", cont_dir.display()));
        }
        let next_ver = highest_any_version_number(&cont_dir) + 1;
        let staging = cont_dir.join(format!("v{next_ver}.new"));
        let committed = cont_dir.join(format!("v{next_ver}"));
        if staging.exists() {
            let _ = fs::remove_dir_all(&staging);
        }
        if let Err(e) = fs::create_dir_all(&staging) {
            for (s, _, _) in &staged_containers {
                let _ = fs::remove_dir_all(s);
            }
            return Err(format!("Failed creating staging dir {}: {e}", staging.display()));
        }

        let write_res = (|| -> Result<(), String> {
            for (fname, src_path) in &files {
                let bytes = fs::read(src_path)
                    .map_err(|e| format!("Failed reading {}: {e}", src_path.display()))?;
                let dst = staging.join(fname);
                let mut f = File::create(&dst)
                    .map_err(|e| format!("Failed creating {}: {e}", dst.display()))?;
                f.write_all(&bytes)
                    .map_err(|e| format!("Failed writing {}: {e}", dst.display()))?;
                f.sync_all()
                    .map_err(|e| format!("Failed syncing {}: {e}", dst.display()))?;
            }
            Ok(())
        })();

        if let Err(e) = write_res {
            let _ = fs::remove_dir_all(&staging);
            for (s, _, _) in &staged_containers {
                let _ = fs::remove_dir_all(s);
            }
            return Err(e);
        }

        staged_containers.push((staging, committed, files.len()));
    }

    let (restored_containers, mut restored_files) =
        commit_staged_containers_with(&staged_containers, |from, to| fs::rename(from, to))?;

    // Write any non-versioned legacy files atomically.
    for (rel, src) in non_versioned {
        let dest = join_under_root(saves_dir, &rel)?;
        let bytes = fs::read(&src)
            .map_err(|e| format!("Failed reading {}: {e}", src.display()))?;
        atomic_write(&dest, &bytes)?;
        restored_files += 1;
    }

    Ok(RestoreResult {
        snapshot_id: snapshot_id.to_owned(),
        backup_snapshot_id: backup.map(|b| b.id),
        restored_containers,
        restored_files,
    })
}

const ACTIVE_PROFILE_MARKER: &str = ".active_profile";

/// Reads and validates `<title_data_dir>/profiles/.active_profile`.
pub fn read_active_profile(title_data_dir: &Path) -> Option<String> {
    let marker = title_data_dir
        .join("profiles")
        .join(ACTIVE_PROFILE_MARKER);
    let raw = fs::read_to_string(marker).ok()?;
    validate_profile_name(raw.trim()).ok()
}

/// Persists the active profile name to `<title_data_dir>/profiles/.active_profile`.
fn write_active_profile(title_data_dir: &Path, name: &str) -> Result<(), String> {
    let clean = validate_profile_name(name)?;
    let profiles_dir = title_data_dir.join("profiles");
    fs::create_dir_all(&profiles_dir)
        .map_err(|e| format!("Failed creating {}: {e}", profiles_dir.display()))?;
    let target = profiles_dir.join(ACTIVE_PROFILE_MARKER);
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = profiles_dir.join(format!(
        "{ACTIVE_PROFILE_MARKER}.tmp.{}.{seq}",
        std::process::id()
    ));
    let payload = format!("{clean}\n");
    fs::write(&tmp, &payload)
        .map_err(|e| format!("Failed writing {}: {e}", tmp.display()))?;
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::write(&target, &payload)
            .map_err(|e| format!("Failed writing {}: {e}", target.display()))?;
    }
    Ok(())
}

/// Validates a player profile name.
pub fn validate_profile_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return Err("Profile name must be 1 to 48 characters.".to_owned());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("Invalid profile name.".to_owned());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' '))
    {
        return Err(
            "Profile name may only contain letters, digits, spaces, hyphens, and underscores."
                .to_owned(),
        );
    }
    Ok(trimmed.to_owned())
}

pub fn list_profiles(title_data_dir: &Path, active_profile: &str) -> Vec<PlayerProfileInfo> {
    let saves_dir = title_data_dir.join("saves");
    let profiles_dir = title_data_dir.join("profiles");
    let mut names: BTreeSet<String> = BTreeSet::new();
    names.insert("default".to_owned());
    names.insert(active_profile.to_owned());

    if plain_dir(&profiles_dir)
        && let Ok(entries) = fs::read_dir(&profiles_dir)
    {
        for entry in entries.flatten() {
            if plain_dir(&entry.path()) {
                let n = entry.file_name().to_string_lossy().into_owned();
                if validate_profile_name(&n).is_ok() {
                    names.insert(n);
                }
            }
        }
    }

    names
        .into_iter()
        .map(|name| {
            let active = name.eq_ignore_ascii_case(active_profile);
            let dir = if active {
                saves_dir.clone()
            } else {
                profiles_dir.join(&name).join("saves")
            };
            let slots = list_save_slots(&dir);
            let newest = slots.iter().map(|s| s.modified_epoch).max().unwrap_or(0);
            PlayerProfileInfo {
                name,
                active,
                slot_count: slots.len(),
                last_modified_epoch: newest,
            }
        })
        .collect()
}

pub fn create_profile(title_data_dir: &Path, name: &str) -> Result<String, String> {
    let clean = validate_profile_name(name)?;
    let dir = title_data_dir.join("profiles").join(&clean).join("saves");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed creating profile '{clean}': {e}"))?;
    Ok(clean)
}

/// Switches player profiles atomically on the same volume (`<title_data_dir>`),
/// backing up live saves first and rolling back if the second rename fails.
pub fn switch_profile(
    title_data_dir: &Path,
    history_root: &Path,
    title_id: &str,
    from_profile: &str,
    to_profile: &str,
    larp_running: bool,
) -> Result<Option<String>, String> {
    ensure_write_unlocked(larp_running)?;
    let from_clean = validate_profile_name(from_profile)?;
    let to_clean = validate_profile_name(to_profile)?;
    if from_clean.eq_ignore_ascii_case(&to_clean) {
        return Ok(None);
    }

    let live_saves = title_data_dir.join("saves");
    let backup = create_snapshot(&live_saves, history_root, title_id, "profile_switch")?;
    let backup_id = backup.map(|b| b.id);

    let profiles_dir = title_data_dir.join("profiles");
    let from_holder = profiles_dir.join(&from_clean);
    let to_holder = profiles_dir.join(&to_clean);
    fs::create_dir_all(&from_holder)
        .map_err(|e| format!("Failed creating {}: {e}", from_holder.display()))?;
    fs::create_dir_all(&to_holder)
        .map_err(|e| format!("Failed creating {}: {e}", to_holder.display()))?;

    let from_slot = from_holder.join("saves");
    let to_slot = to_holder.join("saves");

    if from_slot.exists()
        && let Err(e) = fs::remove_dir(&from_slot)
    {
        return Err(format!(
            "Cannot switch from '{from_clean}': stored profile folder '{}' already contains saves or cannot be cleared ({e}). Inspect or back up that folder before switching so no saves are lost.",
            from_slot.display()
        ));
    }

    let stash_res = if live_saves.exists() {
        fs::rename(&live_saves, &from_slot).map(|()| true)
    } else {
        fs::create_dir_all(&from_slot).map(|()| false)
    };
    let moved_live = match stash_res {
        Ok(moved) => moved,
        Err(e) => {
            let suffix = backup_id
                .as_deref()
                .map(|id| format!(" Backup snapshot ID: {id}."))
                .unwrap_or_default();
            return Err(format!(
                "Failed stashing current saves for '{from_clean}': {e}.{suffix}"
            ));
        }
    };

    let activate_res = if to_slot.exists() {
        fs::rename(&to_slot, &live_saves)
    } else {
        fs::create_dir_all(&live_saves)
    };
    if let Err(e) = activate_res {
        let mut rollback_ok = true;
        let mut notes = Vec::new();

        if moved_live {
            if let Err(re) = fs::rename(&from_slot, &live_saves) {
                rollback_ok = false;
                notes.push(format!(
                    "Failed restoring live saves ({re}); your saves remain at '{}'.",
                    from_slot.display()
                ));
            }
        } else {
            let _ = fs::remove_dir(&from_slot);
        }

        let action = if to_slot.exists() {
            format!("activating profile '{to_clean}'")
        } else {
            format!("creating fresh saves folder for '{to_clean}'")
        };
        if rollback_ok {
            return Err(format!("Failed {action} (rolled back): {e}"));
        }
        if let Some(id) = backup_id.as_deref() {
            notes.push(format!("Backup snapshot ID: {id}."));
        }
        return Err(format!(
            "Failed {action}: {e}. Rollback incomplete: {}",
            notes.join(" ")
        ));
    }

    let _ = write_active_profile(title_data_dir, &to_clean);

    Ok(backup_id)
}

/// Validates a ZIP entry name against Zip Slip (`..`, drive letters, ADS `:`, absolute paths).
pub fn validate_zip_entry_name(raw_name: &str, unix_mode: Option<u32>) -> Result<PathBuf, String> {
    if raw_name.is_empty() || raw_name.contains('\0') {
        return Err("ZIP entry has empty or NUL path.".to_owned());
    }
    if let Some(mode) = unix_mode
        && (mode & 0o170000) == 0o120000
    {
        return Err(format!("ZIP entry '{raw_name}' is a symlink (rejected)."));
    }
    if raw_name.contains(':') {
        return Err(format!(
            "ZIP entry '{raw_name}' contains ':' (drive prefix or NTFS ADS rejected)."
        ));
    }
    if raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return Err(format!("ZIP entry '{raw_name}' is an absolute path (rejected)."));
    }
    let normalized = raw_name.replace('\\', "/");
    let mut out = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(format!(
                "ZIP entry '{raw_name}' contains parent traversal '..' (rejected)."
            ));
        }
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        return Err(format!("ZIP entry '{raw_name}' resolves to empty path."));
    }
    for comp in out.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(format!(
                    "ZIP entry '{raw_name}' contains disallowed path component."
                ));
            }
        }
    }
    Ok(out)
}

/// Hardened ZIP import: rejects Zip Slip, ADS, symlinks, enforces stream-counted 512 MiB / 4096 entries,
/// validates XGameSave manifest/blobs, backs up live saves, and atomically swaps with rollback.
pub fn import_saves_zip(
    zip_path: &Path,
    saves_dir: &Path,
    history_root: &Path,
    title_id: &str,
    larp_running: bool,
) -> Result<ImportSavesResult, String> {
    ensure_write_unlocked(larp_running)?;
    let meta = fs::symlink_metadata(zip_path)
        .map_err(|e| format!("Cannot read ZIP {}: {e}", zip_path.display()))?;
    if !meta.is_file() || is_reparse_point(&meta) {
        return Err("ZIP source must be a regular local file (not a symlink).".to_owned());
    }

    let file = File::open(zip_path)
        .map_err(|e| format!("Failed opening {}: {e}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("Invalid ZIP archive: {e}"))?;

    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "ZIP archive exceeds entry limit ({} > {MAX_ZIP_ENTRIES}).",
            archive.len()
        ));
    }

    let parent = saves_dir
        .parent()
        .ok_or_else(|| "Saves directory has no parent.".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;

    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_root = parent.join(format!(".saves-import-stage-{}-{seq}", std::process::id()));
    fs::create_dir_all(&stage_root)
        .map_err(|e| format!("Failed creating staging dir: {e}"))?;

    let extract_res = (|| -> Result<(usize, u64), String> {
        let mut total_uncompressed: u64 = 0;
        let mut file_count: usize = 0;
        let mut buf = [0u8; 64 * 1024];

        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| format!("Failed reading ZIP entry #{i}: {e}"))?;
            let raw_name = entry.name().to_owned();
            let unix_mode = entry.unix_mode();

            // First check zip crate's enclosed_name(), then our strict path + ADS + symlink check.
            if entry.enclosed_name().is_none() {
                return Err(format!("ZIP entry '{raw_name}' rejected by enclosed_name()."));
            }
            let rel = validate_zip_entry_name(&raw_name, unix_mode)?;

            if entry.is_dir() {
                fs::create_dir_all(stage_root.join(&rel))
                    .map_err(|e| format!("Failed creating dir for '{raw_name}': {e}"))?;
                continue;
            }

            file_count += 1;
            if file_count > MAX_ZIP_ENTRIES {
                return Err(format!("ZIP exceeds max entry count ({MAX_ZIP_ENTRIES})."));
            }

            let dest = stage_root.join(&rel);
            if let Some(p) = dest.parent() {
                fs::create_dir_all(p)
                    .map_err(|e| format!("Failed creating parent dir: {e}"))?;
            }
            let mut out = File::create(&dest)
                .map_err(|e| format!("Failed creating {}: {e}", dest.display()))?;
            loop {
                let n = entry
                    .read(&mut buf)
                    .map_err(|e| format!("Failed decompressing '{raw_name}': {e}"))?;
                if n == 0 {
                    break;
                }
                total_uncompressed = total_uncompressed.saturating_add(n as u64);
                if total_uncompressed > MAX_ZIP_UNCOMPRESSED_BYTES {
                    return Err(format!(
                        "ZIP uncompressed payload exceeded 512 MiB cap (zip bomb rejected)."
                    ));
                }
                out.write_all(&buf[..n])
                    .map_err(|e| format!("Failed writing {}: {e}", dest.display()))?;
            }
            out.sync_all()
                .map_err(|e| format!("Failed syncing {}: {e}", dest.display()))?;
        }
        Ok((file_count, total_uncompressed))
    })();

    let (imported_files, total_bytes) = match extract_res {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(e);
        }
    };

    // Unwrap optional top-level `saves/` folder inside the ZIP if present.
    let candidate_saves = unwrap_staged_saves_root(&stage_root);
    let slots = list_save_slots(&candidate_saves);
    if slots.is_empty() {
        let _ = fs::remove_dir_all(&stage_root);
        return Err(
            "ZIP does not contain any valid XGameSave container (manifest + blobs). Nothing was changed."
                .to_owned(),
        );
    }

    let backup = create_snapshot(saves_dir, history_root, title_id, "before_import")?;
    if let Err(e) = atomic_swap_dir(&candidate_saves, saves_dir) {
        let _ = fs::remove_dir_all(&stage_root);
        return Err(e);
    }
    let _ = fs::remove_dir_all(&stage_root);

    Ok(ImportSavesResult {
        backup_snapshot_id: backup.map(|b| b.id),
        imported_files,
        total_bytes,
        slots_found: slots.len(),
    })
}

/// Hardened folder import: rejects `FILE_ATTRIBUTE_REPARSE_POINT` on every directory/file,
/// validates XGameSave manifests/blobs, backs up live saves, and atomically swaps with rollback.
pub fn import_saves_folder(
    source_dir: &Path,
    saves_dir: &Path,
    history_root: &Path,
    title_id: &str,
    larp_running: bool,
) -> Result<ImportSavesResult, String> {
    ensure_write_unlocked(larp_running)?;
    let src_meta = fs::symlink_metadata(source_dir)
        .map_err(|e| format!("Cannot read source folder {}: {e}", source_dir.display()))?;
    if !src_meta.is_dir() || is_reparse_point(&src_meta) {
        return Err("Source must be a plain directory (no symlinks or junctions).".to_owned());
    }

    let parent = saves_dir
        .parent()
        .ok_or_else(|| "Saves directory has no parent.".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;

    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_root = parent.join(format!(".saves-folder-stage-{}-{seq}", std::process::id()));
    fs::create_dir_all(&stage_root)
        .map_err(|e| format!("Failed creating staging dir: {e}"))?;

    let copy_res = copy_plain_tree(source_dir, &stage_root, MAX_ZIP_UNCOMPRESSED_BYTES, MAX_ZIP_ENTRIES);
    let (imported_files, total_bytes) = match copy_res {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(e);
        }
    };

    let candidate_saves = unwrap_staged_saves_root(&stage_root);
    let slots = list_save_slots(&candidate_saves);
    if slots.is_empty() {
        let _ = fs::remove_dir_all(&stage_root);
        return Err(
            "Folder does not contain any valid XGameSave container (manifest + blobs). Nothing was changed."
                .to_owned(),
        );
    }

    let backup = create_snapshot(saves_dir, history_root, title_id, "before_import")?;
    if let Err(e) = atomic_swap_dir(&candidate_saves, saves_dir) {
        let _ = fs::remove_dir_all(&stage_root);
        return Err(e);
    }
    let _ = fs::remove_dir_all(&stage_root);

    Ok(ImportSavesResult {
        backup_snapshot_id: backup.map(|b| b.id),
        imported_files,
        total_bytes,
        slots_found: slots.len(),
    })
}

fn unwrap_staged_saves_root(stage_root: &Path) -> PathBuf {
    let nested = stage_root.join("saves");
    if plain_dir(&nested) && !list_save_slots(&nested).is_empty() {
        nested
    } else {
        stage_root.to_path_buf()
    }
}

fn copy_plain_tree(
    from: &Path,
    to: &Path,
    max_bytes: u64,
    max_files: usize,
) -> Result<(usize, u64), String> {
    let mut stack = vec![(from.to_path_buf(), to.to_path_buf())];
    let mut files = 0usize;
    let mut total_bytes = 0u64;

    while let Some((src_dir, dst_dir)) = stack.pop() {
        fs::create_dir_all(&dst_dir)
            .map_err(|e| format!("Failed creating {}: {e}", dst_dir.display()))?;
        let entries = fs::read_dir(&src_dir)
            .map_err(|e| format!("Failed reading {}: {e}", src_dir.display()))?;
        for entry in entries.flatten() {
            let src_path = entry.path();
            let meta = fs::symlink_metadata(&src_path)
                .map_err(|e| format!("Failed stating {}: {e}", src_path.display()))?;
            if is_reparse_point(&meta) {
                return Err(format!(
                    "Refusing symlink/junction in save import: {}",
                    src_path.display()
                ));
            }
            let name = entry.file_name();
            let dst_path = dst_dir.join(&name);
            if meta.is_dir() {
                stack.push((src_path, dst_path));
            } else if meta.is_file() {
                files += 1;
                if files > max_files {
                    return Err(format!("Save folder exceeds file cap ({max_files})."));
                }
                let data = fs::read(&src_path)
                    .map_err(|e| format!("Failed reading {}: {e}", src_path.display()))?;
                total_bytes = total_bytes.saturating_add(data.len() as u64);
                if total_bytes > max_bytes {
                    return Err("Save folder exceeds 512 MiB cap.".to_owned());
                }
                fs::write(&dst_path, &data)
                    .map_err(|e| format!("Failed writing {}: {e}", dst_path.display()))?;
            }
        }
    }
    Ok((files, total_bytes))
}

fn commit_staged_containers_with<F>(
    staged_containers: &[(PathBuf, PathBuf, usize)],
    mut rename_fn: F,
) -> Result<(usize, usize), String>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let mut restored_containers = 0usize;
    let mut restored_files = 0usize;
    let mut committed_pairs: Vec<(&Path, &Path)> = Vec::with_capacity(staged_containers.len());
    for (idx, (staging, committed, file_count)) in staged_containers.iter().enumerate() {
        if let Err(e) = rename_fn(staging, committed) {
            let mut msg = format!(
                "Failed committing {} -> {}: {e}",
                staging.display(),
                committed.display()
            );
            for &(c_dir, s_dir) in committed_pairs.iter().rev() {
                if let Err(rb_err) = rename_fn(c_dir, s_dir) {
                    msg.push_str(&format!(
                        "; rollback failed for {} -> {}: {rb_err}",
                        c_dir.display(),
                        s_dir.display()
                    ));
                } else {
                    let _ = fs::remove_dir_all(s_dir);
                }
            }
            for (s_dir, _, _) in &staged_containers[idx..] {
                let _ = fs::remove_dir_all(s_dir);
            }
            return Err(msg);
        }
        committed_pairs.push((committed.as_path(), staging.as_path()));
        restored_containers += 1;
        restored_files += *file_count;
    }
    Ok((restored_containers, restored_files))
}

fn atomic_swap_dir(staged: &Path, live: &Path) -> Result<(), String> {
    atomic_swap_dir_with(staged, live, |from, to| fs::rename(from, to))
}

fn atomic_swap_dir_with<F>(staged: &Path, live: &Path, mut rename_fn: F) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let parent = live
        .parent()
        .ok_or_else(|| "Live saves path has no parent.".to_owned())?;
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let displaced = parent.join(format!(".saves-prev-{}-{seq}", std::process::id()));

    let had_live = live.exists();
    if had_live {
        rename_fn(live, &displaced)
            .map_err(|e| format!("Failed moving existing saves aside: {e}"))?;
    }

    if let Err(e) = rename_fn(staged, live) {
        if had_live {
            if let Err(rb_err) = rename_fn(&displaced, live) {
                return Err(format!(
                    "Failed swapping staged saves into place: {e}. Rollback ALSO failed: {rb_err}. Previous live saves remain at {}",
                    displaced.display()
                ));
            }
            return Err(format!("Failed swapping staged saves into place (rolled back): {e}"));
        }
        return Err(format!("Failed swapping staged saves into place: {e}"));
    }

    if had_live {
        let _ = fs::remove_dir_all(&displaced);
    }
    Ok(())
}

/// Exports committed saves under `saves_dir` into a ZIP archive at `dest_zip`.
pub fn export_saves_zip(saves_dir: &Path, dest_zip: &Path) -> Result<(usize, u64), String> {
    let files = collect_plain_save_files(saves_dir)?;
    if files.is_empty() {
        return Err("No save files found to export.".to_owned());
    }

    let parent = dest_zip
        .parent()
        .ok_or_else(|| "Destination ZIP path has no parent.".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;

    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".saves-export-{}-{seq}.zip.tmp", std::process::id()));

    let mut total_bytes = 0u64;
    let res = (|| -> Result<(), String> {
        let f = File::create(&tmp)
            .map_err(|e| format!("Failed creating {}: {e}", tmp.display()))?;
        let mut writer = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (rel, path) in &files {
            let data = fs::read(path)
                .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
            total_bytes = total_bytes.saturating_add(data.len() as u64);
            writer
                .start_file(format!("saves/{rel}"), opts)
                .map_err(|e| format!("ZIP write error for {rel}: {e}"))?;
            writer
                .write_all(&data)
                .map_err(|e| format!("ZIP write error for {rel}: {e}"))?;
        }
        let f = writer
            .finish()
            .map_err(|e| format!("Failed finalizing ZIP: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("Failed syncing ZIP: {e}"))?;
        Ok(())
    })();

    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    if dest_zip.exists() {
        let _ = fs::remove_file(dest_zip);
    }
    fs::rename(&tmp, dest_zip).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed moving ZIP to {}: {e}", dest_zip.display())
    })?;
    Ok((files.len(), total_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn temp_dir(label: &str) -> PathBuf {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "larp-launcher-saves-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_manifest(name: &str, display: &str, blobs: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for s in [name, display].into_iter().chain(blobs.iter().copied()) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out
    }

    fn write_sample_container(saves_dir: &Path, version: u64, payload: &[u8]) {
        let vdir = saves_dir
            .join("0123456789ABCDEF")
            .join("00000000-0000-0000-0000-000000000000")
            .join("SARC0001~deadbeefcafebabe")
            .join(format!("v{version}"));
        fs::create_dir_all(&vdir).unwrap();
        let mf = build_manifest("SARC0001", "Slot 1", &["header", "data"]);
        fs::write(vdir.join("manifest"), mf).unwrap();
        fs::write(vdir.join("blobs"), 2u32.to_le_bytes()).unwrap();
        fs::write(vdir.join("0"), b"HeaderLabel").unwrap();
        fs::write(vdir.join("1"), payload).unwrap();
    }

    #[test]
    fn zip_entry_validation_rejects_traversal_drive_ads_and_symlinks() {
        assert!(validate_zip_entry_name("../evil.txt", None).is_err());
        assert!(validate_zip_entry_name("a/../../evil.txt", None).is_err());
        assert!(validate_zip_entry_name("C:\\Windows\\win.ini", None).is_err());
        assert!(validate_zip_entry_name("saves/file.bin:ads", None).is_err());
        assert!(validate_zip_entry_name("saves/link", Some(0o120777)).is_err());
        assert!(validate_zip_entry_name("saves/ok/manifest", Some(0o100644)).is_ok());
    }

    #[test]
    fn stream_counted_zip_bomb_cap_rejects_oversized_entry() {
        let root = temp_dir("zipbomb");
        let zip_path = root.join("bomb.zip");
        // Create a highly-compressible stream slightly over 512 MiB? Instead test the real
        // validator with a ZIP that has > MAX_ZIP_ENTRIES OR test an actual deflate stream
        // of > 512 MiB zeroes (deflate compresses 513 MiB of zeroes to ~500 KiB in ~0.2s!).
        {
            let f = File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            w.start_file("saves/huge.bin", opts).unwrap();
            let zeros = vec![0u8; 1024 * 1024]; // 1 MiB chunk
            for _ in 0..514 {
                w.write_all(&zeros).unwrap();
            }
            w.finish().unwrap();
        }
        let saves = root.join("saves");
        let history = root.join("history");
        let err = import_saves_zip(&zip_path, &saves, &history, "1234ABCD", false)
            .expect_err("zip bomb must be rejected");
        assert!(err.contains("512 MiB"), "unexpected err: {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn snapshot_verify_and_atomic_v_next_restore_works() {
        let root = temp_dir("snapshot");
        let saves = root.join("saves");
        let history = root.join("history");
        write_sample_container(&saves, 3, b"v3-story-state");

        // Snapshot v3
        let snap = create_snapshot(&saves, &history, "1234ABCD", "before_launch")
            .expect("snapshot ok")
            .expect("snapshot created");

        let verify = verify_snapshot(&history, "1234ABCD", &snap.id).expect("verify ok");
        assert!(verify.ok);
        assert_eq!(verify.checked_files, 4);

        // Advance live saves to v4
        write_sample_container(&saves, 4, b"v4-broken-state");

        // Restore v3 snapshot -> commits as v5!
        let restored = restore_snapshot(&saves, &history, "1234ABCD", &snap.id, false)
            .expect("restore ok");
        assert_eq!(restored.restored_containers, 1);
        assert!(restored.backup_snapshot_id.is_some());

        let slots = list_save_slots(&saves);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].version, 5);
        let restored_blob = fs::read(
            saves
                .join("0123456789ABCDEF")
                .join("00000000-0000-0000-0000-000000000000")
                .join("SARC0001~deadbeefcafebabe")
                .join("v5")
                .join("1"),
        )
        .unwrap();
        assert_eq!(restored_blob, b"v3-story-state");

        // Corrupt snapshot file -> verify_snapshot detects mismatch!
        let corrupt_target = history
            .join("1234ABCD")
            .join(&snap.id)
            .join("files")
            .join("0123456789ABCDEF")
            .join("00000000-0000-0000-0000-000000000000")
            .join("SARC0001~deadbeefcafebabe")
            .join("v3")
            .join("1");
        fs::write(&corrupt_target, b"tampered").unwrap();
        let bad = verify_snapshot(&history, "1234ABCD", &snap.id).expect("verify runs");
        assert!(!bad.ok);
        assert_eq!(bad.mismatched_files.len(), 1);

        // Make sure Cursor import is unused-warning free
        let _ = Cursor::new(Vec::<u8>::new());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reparse_point_check_works_on_plain_dir() {
        let root = temp_dir("reparse");
        let meta = fs::symlink_metadata(&root).unwrap();
        assert!(!is_reparse_point(&meta));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn switch_profile_refuses_occupied_from_slot_without_modifying_saves() {
        let root = temp_dir("switch_refuse_occupied");
        let title_data = root.join("title_data");
        let history = root.join("history");
        let live_saves = title_data.join("saves");
        write_sample_container(&live_saves, 1, b"live-v1");

        let from_slot = title_data.join("profiles").join("default").join("saves");
        fs::create_dir_all(&from_slot).unwrap();
        fs::write(from_slot.join("prior.txt"), b"prior-occupied-slot").unwrap();

        let to_slot = title_data.join("profiles").join("alt").join("saves");
        fs::create_dir_all(&to_slot).unwrap();
        fs::write(to_slot.join("alt.txt"), b"alt-save").unwrap();

        let err = switch_profile(&title_data, &history, "1234ABCD", "default", "alt", false)
            .expect_err("switch should refuse occupied from_slot");
        assert!(
            err.contains("already contains saves or cannot be cleared"),
            "unexpected error message: {err}"
        );
        assert_eq!(
            fs::read(from_slot.join("prior.txt")).unwrap(),
            b"prior-occupied-slot"
        );
        assert_eq!(
            fs::read(
                live_saves
                    .join("0123456789ABCDEF")
                    .join("00000000-0000-0000-0000-000000000000")
                    .join("SARC0001~deadbeefcafebabe")
                    .join("v1")
                    .join("1")
            )
            .unwrap(),
            b"live-v1"
        );
        assert_eq!(fs::read(to_slot.join("alt.txt")).unwrap(), b"alt-save");
        assert_eq!(read_active_profile(&title_data), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn switch_profile_allows_empty_from_slot_and_persists_active_marker() {
        let root = temp_dir("switch_empty_ok");
        let title_data = root.join("title_data");
        let history = root.join("history");
        let live_saves = title_data.join("saves");
        write_sample_container(&live_saves, 2, b"live-v2");

        let from_slot = title_data.join("profiles").join("default").join("saves");
        fs::create_dir_all(&from_slot).unwrap();

        let to_slot = title_data.join("profiles").join("alt").join("saves");
        fs::create_dir_all(&to_slot).unwrap();
        fs::write(to_slot.join("alt.txt"), b"alt-save").unwrap();

        let snap_id = switch_profile(&title_data, &history, "1234ABCD", "default", "alt", false)
            .expect("switch with empty from_slot should succeed");
        assert!(snap_id.is_some());

        assert_eq!(fs::read(live_saves.join("alt.txt")).unwrap(), b"alt-save");
        assert_eq!(
            fs::read(
                from_slot
                    .join("0123456789ABCDEF")
                    .join("00000000-0000-0000-0000-000000000000")
                    .join("SARC0001~deadbeefcafebabe")
                    .join("v2")
                    .join("1")
            )
            .unwrap(),
            b"live-v2"
        );
        assert_eq!(read_active_profile(&title_data).as_deref(), Some("alt"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn switch_profile_rollback_reports_paths_when_restore_fails() {
        let root = temp_dir("switch_rollback");
        let title_data = root.join("title_data");
        let history = root.join("history");
        let live_saves = title_data.join("saves");
        write_sample_container(&live_saves, 1, b"live-v1");

        let to_slot = title_data.join("profiles").join("alt").join("saves");
        fs::create_dir_all(&to_slot).unwrap();
        let locked_path = to_slot.join("locked.txt");
        fs::write(&locked_path, b"alt-save").unwrap();
        // Hold a handle open inside `to_slot` without FILE_SHARE_DELETE so rename fails on Windows.
        let lock_file = fs::File::open(&locked_path).unwrap();

        let err = switch_profile(&title_data, &history, "1234ABCD", "default", "alt", false)
            .expect_err("switch should fail when to_slot is locked");
        drop(lock_file);

        assert!(
            err.contains("rolled back"),
            "unexpected error message: {err}"
        );
        assert_eq!(
            fs::read(
                live_saves
                    .join("0123456789ABCDEF")
                    .join("00000000-0000-0000-0000-000000000000")
                    .join("SARC0001~deadbeefcafebabe")
                    .join("v1")
                    .join("1")
            )
            .unwrap(),
            b"live-v1"
        );
        assert!(!title_data.join("profiles").join("default").join("saves").exists());
        assert_eq!(read_active_profile(&title_data), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_active_profile_restores_owner_after_directory_switch() {
        let root = temp_dir("active_marker");
        let title_data = root.join("title_data");
        let history = root.join("history");
        let live_saves = title_data.join("saves");
        write_sample_container(&live_saves, 3, b"default-save");

        switch_profile(&title_data, &history, "1234ABCD", "default", "Alice", false)
            .expect("switch to Alice should succeed");

        assert_eq!(read_active_profile(&title_data).as_deref(), Some("Alice"));
        let profiles = list_profiles(&title_data, "Alice");
        assert!(
            !profiles.iter().any(|p| p.name == ACTIVE_PROFILE_MARKER),
            ".active_profile must never appear in list_profiles"
        );
        assert!(profiles.iter().any(|p| p.name == "Alice" && p.active));
        assert!(profiles.iter().any(|p| p.name == "default" && !p.active));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_rel_path_rejects_traversal_absolute_and_drive_prefixes() {
        assert!(validate_rel_path("../evil").is_err());
        assert!(validate_rel_path("a/../../evil").is_err());
        assert!(validate_rel_path("/abs/path").is_err());
        assert!(validate_rel_path("\\abs\\path").is_err());
        assert!(validate_rel_path("C:evil").is_err());
        assert!(validate_rel_path("C:\\evil").is_err());
        assert!(validate_rel_path("").is_err());
        assert!(validate_rel_path("./a").is_err());
        assert!(validate_rel_path("a//b").is_err());
        assert!(validate_rel_path("a\0b").is_err());

        let valid = validate_rel_path("0123456789ABCDEF/0000/SARC0001/v1/1").unwrap();
        assert_eq!(
            valid,
            PathBuf::from("0123456789ABCDEF")
                .join("0000")
                .join("SARC0001")
                .join("v1")
                .join("1")
        );
    }

    #[test]
    fn atomic_swap_dir_reports_displaced_path_when_rollback_fails() {
        let root = temp_dir("swap_rollback_fail");
        let live = root.join("saves");
        let staged = root.join("staged");
        fs::create_dir_all(&live).unwrap();
        fs::create_dir_all(&staged).unwrap();

        let err = atomic_swap_dir_with(&staged, &live, |from, to| {
            if from == live {
                fs::rename(from, to)
            } else if from == staged {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "swap denied",
                ))
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "rollback denied",
                ))
            }
        })
        .unwrap_err();

        assert!(!err.contains("rolled back"), "unexpected claim in: {err}");
        assert!(err.contains("swap denied"), "missing primary error: {err}");
        assert!(err.contains("rollback denied"), "missing rollback error: {err}");
        assert!(err.contains(".saves-prev-"), "missing displaced path: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_container_commit_rolls_back_earlier_containers_on_failure() {
        let root = temp_dir("multi_cont_rollback");
        let c1_stage = root.join("c1").join("v2.new");
        let c1_commit = root.join("c1").join("v2");
        let c2_stage = root.join("c2").join("v2.new");
        let c2_commit = root.join("c2").join("v2");
        fs::create_dir_all(&c1_stage).unwrap();
        fs::create_dir_all(&c2_stage).unwrap();
        fs::write(c1_stage.join("1"), b"one").unwrap();
        fs::write(c2_stage.join("1"), b"two").unwrap();

        let staged = vec![
            (c1_stage.clone(), c1_commit.clone(), 1usize),
            (c2_stage.clone(), c2_commit.clone(), 1usize),
        ];

        let err = commit_staged_containers_with(&staged, |from, to| {
            if from == c2_stage {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "c2 rename denied",
                ))
            } else {
                fs::rename(from, to)
            }
        })
        .unwrap_err();

        assert!(err.contains("c2 rename denied"), "missing error: {err}");
        assert!(!c1_commit.exists(), "c1 commit should have been rolled back");
        assert!(!c1_stage.exists(), "c1 staging should have been cleaned up");
        assert!(!c2_stage.exists(), "c2 staging should have been cleaned up");

        let _ = fs::remove_dir_all(&root);
    }

    fn write_fake_snapshot(history_root: &Path, title_id: &str, id: &str, trigger: &str, epoch: u64) {
        let dir = history_root.join(title_id).join(id);
        fs::create_dir_all(dir.join("files")).unwrap();
        let idx = SnapshotIndex {
            id: id.to_owned(),
            title_id: title_id.to_owned(),
            trigger: trigger.to_owned(),
            created_epoch: epoch,
            total_bytes: 16,
            files: Vec::new(),
        };
        let bytes = serde_json::to_vec(&idx).unwrap();
        fs::write(dir.join("index.json"), bytes).unwrap();
    }

    #[test]
    fn prune_auto_snapshots_keeps_newest_20_and_never_deletes_protected_triggers() {
        let root = temp_dir("prune_auto");
        let history = root.join("history");
        let tid = "7952987A";

        // 25 automatic snapshots spanning hyphen/underscore variants
        let auto_triggers = ["live_commit", "live-commit", "before_launch", "after_clean_exit"];
        for i in 1..=25u64 {
            let trig = auto_triggers[(i as usize) % auto_triggers.len()];
            write_fake_snapshot(&history, tid, &format!("auto-{i:02}"), trig, 1_000 + i);
        }

        // Protected snapshots older than every automatic snapshot — MUST survive
        let protected = [
            ("prot-manual", "manual", 10),
            ("prot-import", "before_import", 11),
            ("prot-restore", "before_restore", 12),
            ("prot-switch", "profile_switch", 13),
            ("prot-custom", "pre-boss-fight", 14),
        ];
        for (id, trig, epoch) in protected {
            write_fake_snapshot(&history, tid, id, trig, epoch);
        }

        assert!(is_auto_snapshot_trigger("live_commit"));
        assert!(is_auto_snapshot_trigger("live-commit"));
        assert!(is_auto_snapshot_trigger("before_launch"));
        assert!(is_auto_snapshot_trigger("after-clean-exit"));
        assert!(!is_auto_snapshot_trigger("manual"));
        assert!(!is_auto_snapshot_trigger("before_import"));
        assert!(!is_auto_snapshot_trigger("before_restore"));
        assert!(!is_auto_snapshot_trigger("profile_switch"));

        let removed = prune_auto_snapshots(&history, tid, 20).expect("prune succeeds");
        assert_eq!(removed, 5);

        let remaining = list_snapshots(&history, tid).expect("list succeeds");
        let rem_ids: BTreeSet<String> = remaining.iter().map(|s| s.id.clone()).collect();
        assert_eq!(remaining.len(), 25); // 20 newest auto + 5 protected

        // Oldest 5 auto snapshots removed
        for i in 1..=5 {
            assert!(!rem_ids.contains(&format!("auto-{i:02}")), "auto-{i:02} should be pruned");
        }
        // Newest 20 auto snapshots kept
        for i in 6..=25 {
            assert!(rem_ids.contains(&format!("auto-{i:02}")), "auto-{i:02} should remain");
        }
        // All 5 protected snapshots kept
        for (id, _, _) in protected {
            assert!(rem_ids.contains(id), "protected snapshot {id} must never be deleted");
        }

        // Second prune is a no-op
        assert_eq!(prune_auto_snapshots(&history, tid, 20).unwrap(), 0);

        let _ = fs::remove_dir_all(&root);
    }
}
