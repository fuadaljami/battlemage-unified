// PortWatch / VIrage v1.1.2 headless package manager, verifier, and session inspector.
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Integrates the external headless benchmark bundle published by `VIrage-bench/VIrage` v1.1.2
// (GPL-3.0-or-later). No binaries or archives are bundled in this repository; packages are
// downloaded on demand strictly over HTTPS with pinned size and SHA-256 verification.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::paths::is_reparse_point;
use crate::sdk::compute_sha256_file;
use crate::state::atomic_write;

pub const URL: &str = "https://github.com/VIrage-bench/VIrage/releases/download/v1.1.2/virage-v1.1.2-headless-win-x64.zip";
pub const PACKAGE_VERSION: &str = "v1.1.2";
pub const PACKAGE_NAME: &str = "virage-v1.1.2-headless-win-x64";
pub const ZIP_SIZE: u64 = 5_167_057;
pub const ZIP_SHA256: &str = "ad61aef92d75afbdf7e4d49d50f48e9afc232d759b5cf028362a84e3d6b9a0d3";
pub const MODULE_SHA256: &str = "2580427766ef25a444a28f999bb4827416abc5f7e747dc63c3ab61119255116";
pub const VIRAGE_LABEL: &str = "Battlemage-Unified";

pub const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_REDIRECTS: usize = 8;
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;

pub const QUICK_ROUTE: &str = "routes/city_60s.flight";
pub const REF_ROUTE: &str = "tracks/virage-reference.toml";

const REQUIRED_FILES: &[&str] = &[
    "mods/VIrage.asi",
    "VIrage-App.exe",
    QUICK_ROUTE,
    REF_ROUTE,
];

static NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VirageMode {
    Quick,
    PortWatchReference,
}

impl VirageMode {
    pub fn route(self) -> &'static str {
        match self {
            Self::Quick => QUICK_ROUTE,
            Self::PortWatchReference => REF_ROUTE,
        }
    }

    pub fn runs(self) -> u32 {
        match self {
            Self::Quick => 1,
            Self::PortWatchReference => 7,
        }
    }

    pub fn warmup_runs(self) -> &'static str {
        match self {
            Self::Quick => "0",
            Self::PortWatchReference => "1",
        }
    }

    pub fn preset(self, console_profile: &str) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::PortWatchReference => {
                if console_profile.eq_ignore_ascii_case("series-x") {
                    "portwatch-series-x"
                } else {
                    "portwatch-series-s"
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VirageRunStatus {
    Idle,
    Downloading,
    Verifying,
    Running,
    Completed,
    Incomplete,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViragePackageStatus {
    pub installed: bool,
    pub version: String,
    pub package_name: String,
    pub package_dir: String,
    pub module_path: Option<String>,
    pub module_sha256: Option<String>,
    pub expected_module_sha256: String,
    pub expected_zip_size: u64,
    pub has_validator_app: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirageProgressPayload {
    pub running: bool,
    pub status: VirageRunStatus,
    pub mode: Option<VirageMode>,
    pub preset: String,
    pub route: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
    pub session_dir: Option<String>,
    pub message: String,
}

impl Default for VirageProgressPayload {
    fn default() -> Self {
        Self {
            running: false,
            status: VirageRunStatus::Idle,
            mode: None,
            preset: String::new(),
            route: String::new(),
            downloaded_bytes: 0,
            total_bytes: ZIP_SIZE,
            elapsed_ms: 0,
            session_dir: None,
            message: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirageSessionSummary {
    pub id: String,
    pub session_dir: String,
    pub status: VirageRunStatus,
    pub mode: VirageMode,
    pub preset: String,
    pub route: String,
    pub console_profile: String,
    pub expected_runs: u32,
    pub warmup_runs: u32,
    pub observed_passes: u32,
    pub pass_files: Vec<String>,
    pub completed: bool,
    pub validated: bool,
    pub bench_state_loaded: bool,
    pub exit_code: Option<i32>,
    pub started_epoch: u64,
    pub ended_epoch: Option<u64>,
    pub has_port_manifest: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirageLaunchConfig {
    pub mode: VirageMode,
    pub module_path: PathBuf,
    pub module_sha256: String,
    pub console_profile: String,
    pub session_dir: PathBuf,
    pub series_dir: PathBuf,
    pub port_manifest_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionMeta {
    mode: VirageMode,
    preset: String,
    route: String,
    console_profile: String,
    expected_runs: u32,
    warmup_runs: u32,
    package_version: String,
    module_sha256: String,
    started_epoch: u64,
    #[serde(default)]
    ended_epoch: Option<u64>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    wait_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct BenchStateDisk {
    #[serde(default)]
    loaded: bool,
    #[serde(default)]
    module_sha256: String,
    #[serde(default)]
    error: Option<String>,
}

pub fn virage_root(data_dir: &Path) -> PathBuf {
    data_dir.join("virage")
}

pub fn package_root(data_dir: &Path) -> PathBuf {
    virage_root(data_dir).join("package")
}

pub fn package_dir(data_dir: &Path) -> PathBuf {
    package_root(data_dir).join(PACKAGE_VERSION)
}

pub fn sessions_root(data_dir: &Path) -> PathBuf {
    virage_root(data_dir).join("sessions")
}

pub fn module_path(pkg_dir: &Path) -> PathBuf {
    pkg_dir.join("mods").join("VIrage.asi")
}

pub fn normalize_console_profile(raw: Option<&str>) -> String {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("series-x") => "series-x".to_owned(),
        _ => "series-s".to_owned(),
    }
}

fn ensure_no_reparse_chain(path: &Path) -> Result<(), String> {
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && is_reparse_point(&meta)
        {
            return Err(format!("Refusing symlink or reparse point: {}", cur.display()));
        }
    }
    Ok(())
}

fn is_plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !is_reparse_point(&m))
}

fn verify_package_dir(pkg_dir: &Path, expected_module_sha256: &str) -> ViragePackageStatus {
    let pkg_dir_str = pkg_dir.to_string_lossy().into_owned();
    let fail = |msg: String, has_app: bool, actual_sha: Option<String>| ViragePackageStatus {
        installed: false,
        version: PACKAGE_VERSION.to_owned(),
        package_name: PACKAGE_NAME.to_owned(),
        package_dir: pkg_dir_str.clone(),
        module_path: None,
        module_sha256: actual_sha,
        expected_module_sha256: expected_module_sha256.to_owned(),
        expected_zip_size: ZIP_SIZE,
        has_validator_app: has_app,
        error: Some(msg),
    };

    if let Err(e) = ensure_no_reparse_chain(pkg_dir) {
        return fail(e, false, None);
    }
    match fs::symlink_metadata(pkg_dir) {
        Ok(meta) if meta.is_dir() && !is_reparse_point(&meta) => {}
        Ok(_) => return fail("VIrage package directory is not a regular directory.".to_owned(), false, None),
        Err(_) => {
            return fail(
                "PortWatch VIrage v1.1.2 package is not installed yet.".to_owned(),
                false,
                None,
            );
        }
    }

    let app_path = pkg_dir.join("VIrage-App.exe");
    let has_app = is_plain_file(&app_path);

    for rel in REQUIRED_FILES {
        let p = join_relative_unix(pkg_dir, rel);
        if !is_plain_file(&p) {
            return fail(
                format!("Missing or invalid required file in VIrage package: {rel}"),
                has_app,
                None,
            );
        }
    }

    let asi = module_path(pkg_dir);
    let actual_sha = match compute_sha256_file(&asi) {
        Ok(s) => s,
        Err(e) => return fail(format!("Failed to hash VIrage.asi: {e}"), has_app, None),
    };
    if !actual_sha.eq_ignore_ascii_case(expected_module_sha256) {
        return fail(
            format!(
                "VIrage.asi SHA-256 mismatch (got {actual_sha}, expected {expected_module_sha256}). Reinstall the package."
            ),
            has_app,
            Some(actual_sha),
        );
    }

    ViragePackageStatus {
        installed: true,
        version: PACKAGE_VERSION.to_owned(),
        package_name: PACKAGE_NAME.to_owned(),
        package_dir: pkg_dir_str,
        module_path: Some(asi.to_string_lossy().into_owned()),
        module_sha256: Some(actual_sha),
        expected_module_sha256: expected_module_sha256.to_owned(),
        expected_zip_size: ZIP_SIZE,
        has_validator_app: has_app,
        error: None,
    }
}

pub fn package_status(data_dir: &Path) -> ViragePackageStatus {
    verify_package_dir(&package_dir(data_dir), MODULE_SHA256)
}

/// Re-verifies all required package files and `mods\VIrage.asi` SHA-256 before launch.
pub fn verify_installed_package(data_dir: &Path) -> Result<(PathBuf, String), String> {
    let status = package_status(data_dir);
    if !status.installed {
        return Err(status
            .error
            .unwrap_or_else(|| "VIrage v1.1.2 package is not installed.".to_owned()));
    }
    let asi = status
        .module_path
        .map(PathBuf::from)
        .ok_or_else(|| "Verified VIrage.asi path missing.".to_owned())?;
    let sha = status
        .module_sha256
        .ok_or_else(|| "Verified VIrage.asi SHA-256 missing.".to_owned())?;
    if !asi.is_absolute() {
        return Err("VIrage.asi path must be absolute.".to_owned());
    }
    Ok((asi, sha))
}

fn join_relative_unix(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.split('/') {
        if !part.is_empty() {
            out.push(part);
        }
    }
    out
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(upper.as_bytes(), [b'C', b'O', b'M', b'1'..=b'9'])
        || matches!(upper.as_bytes(), [b'L', b'P', b'T', b'1'..=b'9'])
}

fn validate_raw_zip_name(raw_name: &str) -> Result<(), String> {
    if raw_name.is_empty() {
        return Err("Archive entry has an empty path.".to_owned());
    }
    if raw_name.bytes().any(|b| b == 0) {
        return Err("Archive entry contains a NUL byte.".to_owned());
    }
    if raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return Err(format!("Archive entry uses an absolute path: {raw_name}"));
    }
    if raw_name.contains(':') {
        return Err(format!("Archive entry contains ':' (drive or ADS path): {raw_name}"));
    }
    for seg in raw_name.split(['/', '\\']) {
        if seg == ".." {
            return Err(format!("Archive entry contains parent traversal '..': {raw_name}"));
        }
        if !seg.is_empty() && is_windows_reserved_name(seg) {
            return Err(format!("Archive entry uses reserved device name: {raw_name}"));
        }
    }
    Ok(())
}

fn validate_enclosed_rel(path: &Path, raw_name: &str) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| format!("Archive entry is not valid UTF-8: {raw_name}"))?;
                if s.contains(':') || s.ends_with(' ') || s.ends_with('.') || is_windows_reserved_name(s) {
                    return Err(format!("Archive entry contains unsafe component '{s}': {raw_name}"));
                }
                out.push(part);
            }
            _ => {
                return Err(format!("Archive entry contains disallowed path component: {raw_name}"));
            }
        }
    }
    Ok(out)
}

fn unique_nonce() -> String {
    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{}-{}", std::process::id(), nanos, seq)
}

struct StagingCleanupGuard {
    path: PathBuf,
    active: bool,
}

impl StagingCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        if self.active && self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn replace_dir_atomic(staging: &Path, target: &Path, pkg_root: &Path) -> Result<(), String> {
    if !target.exists() {
        fs::rename(staging, target).map_err(|e| {
            format!(
                "Failed to promote staged package {} to {}: {e}",
                staging.display(),
                target.display()
            )
        })?;
        return Ok(());
    }

    let backup = pkg_root.join(format!(".old-{}", unique_nonce()));
    fs::rename(target, &backup).map_err(|e| {
        format!(
            "Failed to move previous package {} aside: {e}",
            target.display()
        )
    })?;
    if let Err(e) = fs::rename(staging, target) {
        let _ = fs::rename(&backup, target);
        return Err(format!(
            "Failed to promote staged package {} to {}: {e}",
            staging.display(),
            target.display()
        ));
    }
    let _ = fs::remove_dir_all(&backup);
    Ok(())
}

/// Safely verifies and extracts a VIrage zip archive into `<pkg_root>\<target_name>` via an
/// isolated `.staging-<pid>-<nonce>` directory that is always deleted on error.
#[allow(clippy::too_many_arguments)]
fn unpack_zip_with_limits(
    zip_path: &Path,
    pkg_root: &Path,
    target_name: &str,
    expected_zip_size: Option<u64>,
    expected_zip_sha256: Option<&str>,
    expected_module_sha256: &str,
    max_entry_bytes: u64,
    max_total_bytes: u64,
) -> Result<ViragePackageStatus, String> {
    ensure_no_reparse_chain(pkg_root)?;
    let zip_meta = fs::symlink_metadata(zip_path)
        .map_err(|e| format!("Failed to stat archive {}: {e}", zip_path.display()))?;
    if !zip_meta.is_file() || is_reparse_point(&zip_meta) {
        return Err("Refusing non-regular or symlinked archive file.".to_owned());
    }
    if let Some(expected_sz) = expected_zip_size
        && zip_meta.len() != expected_sz
    {
        return Err(format!(
            "Archive size mismatch: got {} bytes, expected {expected_sz} bytes.",
            zip_meta.len()
        ));
    }
    if let Some(expected_sha) = expected_zip_sha256 {
        let actual_sha = compute_sha256_file(zip_path)?;
        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
            return Err(format!(
                "Archive SHA-256 mismatch: got {actual_sha}, expected {expected_sha}."
            ));
        }
    }

    fs::create_dir_all(pkg_root)
        .map_err(|e| format!("Failed to create package root {}: {e}", pkg_root.display()))?;
    ensure_no_reparse_chain(pkg_root)?;

    let staging = pkg_root.join(format!(".staging-{}", unique_nonce()));
    fs::create_dir(&staging)
        .map_err(|e| format!("Failed to create staging dir {}: {e}", staging.display()))?;
    let mut cleanup = StagingCleanupGuard::new(staging.clone());

    let file = fs::File::open(zip_path)
        .map_err(|e| format!("Failed to open archive {}: {e}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("Invalid ZIP archive {}: {e}", zip_path.display()))?;

    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "Archive contains too many entries ({} > {MAX_ZIP_ENTRIES}).",
            archive.len()
        ));
    }

    // Pass 1: validate every entry name, mode, and symlink bit before writing any bytes.
    let mut raw_rels: Vec<(bool, PathBuf, String)> = Vec::with_capacity(archive.len());
    let mut all_under_pkg_name = true;
    let mut saw_non_empty = false;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed reading archive entry #{i}: {e}"))?;
        let raw_name = entry.name().to_owned();
        validate_raw_zip_name(&raw_name)?;

        if let Some(mode) = entry.unix_mode() {
            let ftype = mode & 0o170000;
            if ftype == 0o120000 {
                return Err(format!("Archive entry is a symbolic link (rejected): {raw_name}"));
            }
            if ftype != 0 && ftype != 0o100000 && ftype != 0o040000 {
                return Err(format!(
                    "Archive entry has disallowed special file mode 0o{mode:o}: {raw_name}"
                ));
            }
        }

        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| format!("Archive entry failed enclosed_name check: {raw_name}"))?;
        let rel = validate_enclosed_rel(&enclosed, &raw_name)?;
        if !rel.as_os_str().is_empty() {
            saw_non_empty = true;
            let first_matches = rel
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case(PACKAGE_NAME));
            if !first_matches {
                all_under_pkg_name = false;
            }
        }
        raw_rels.push((entry.is_dir(), rel, raw_name));
    }

    let strip_wrapper = saw_non_empty && all_under_pkg_name;

    // Pass 2: stream-extract with strict per-entry and total decompressed byte caps.
    let mut total_written: u64 = 0;
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut buf = vec![0u8; 64 * 1024];

    for (i, (is_dir, rel, raw_name)) in raw_rels.into_iter().enumerate() {
        let effective_rel = if strip_wrapper {
            rel.strip_prefix(PACKAGE_NAME)
                .map(Path::to_path_buf)
                .map_err(|_| format!("Archive entry escaped wrapper folder: {raw_name}"))?
        } else {
            rel
        };
        if effective_rel.as_os_str().is_empty() {
            continue;
        }
        let validated_rel = validate_enclosed_rel(&effective_rel, &raw_name)?;
        let out_path = staging.join(&validated_rel);

        if is_dir {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed creating dir {}: {e}", out_path.display()))?;
            ensure_no_reparse_chain(&out_path)?;
            continue;
        }

        let norm_key = validated_rel.to_string_lossy().to_ascii_lowercase();
        if !seen_files.insert(norm_key) {
            return Err(format!("Duplicate archive entry rejected: {raw_name}"));
        }

        let remaining = max_total_bytes.saturating_sub(total_written);
        let entry_cap = max_entry_bytes.min(remaining);

        let entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed opening archive entry #{i}: {e}"))?;
        if entry.size() > max_entry_bytes {
            return Err(format!(
                "Archive entry exceeds per-file limit ({} > {max_entry_bytes} bytes): {raw_name}",
                entry.size()
            ));
        }
        if entry.size() > remaining {
            return Err(format!(
                "Archive exceeds total extracted size limit ({max_total_bytes} bytes) at: {raw_name}"
            ));
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating dir {}: {e}", parent.display()))?;
            ensure_no_reparse_chain(parent)?;
        }

        let mut dst = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out_path)
            .map_err(|e| format!("Failed creating {}: {e}", out_path.display()))?;

        let mut limited = entry.take(entry_cap.saturating_add(1));
        let mut entry_written: u64 = 0;
        loop {
            let n = limited
                .read(&mut buf)
                .map_err(|e| format!("Failed decompressing {raw_name}: {e}"))?;
            if n == 0 {
                break;
            }
            entry_written = entry_written.saturating_add(n as u64);
            if entry_written > max_entry_bytes {
                return Err(format!(
                    "Archive entry exceeded per-file byte cap ({max_entry_bytes} bytes): {raw_name}"
                ));
            }
            total_written = total_written.saturating_add(n as u64);
            if total_written > max_total_bytes {
                return Err(format!(
                    "Archive exceeded total extracted byte cap ({max_total_bytes} bytes) at: {raw_name}"
                ));
            }
            dst.write_all(&buf[..n])
                .map_err(|e| format!("Failed writing {}: {e}", out_path.display()))?;
        }
        dst.flush()
            .map_err(|e| format!("Failed flushing {}: {e}", out_path.display()))?;
    }

    // Verify required files and VIrage.asi SHA-256 BEFORE promoting staging dir.
    let staged_status = verify_package_dir(&staging, expected_module_sha256);
    if !staged_status.installed {
        return Err(staged_status
            .error
            .unwrap_or_else(|| "Staged VIrage package failed verification.".to_owned()));
    }

    let final_dir = pkg_root.join(target_name);
    replace_dir_atomic(&staging, &final_dir, pkg_root)?;
    cleanup.defuse();

    let final_status = verify_package_dir(&final_dir, expected_module_sha256);
    if !final_status.installed {
        return Err(final_status
            .error
            .unwrap_or_else(|| "Installed VIrage package failed post-rename verification.".to_owned()));
    }
    Ok(final_status)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHttpsUrl {
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_https_url(raw: &str) -> Result<ParsedHttpsUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7F || b == b'\\')
    {
        return Err("Invalid download URL.".to_owned());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(format!("Refusing non-HTTPS URL: {trimmed}"));
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(format!("Refusing insecure redirect/URL scheme '{scheme}://'. HTTPS is required."));
    }
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let pq = &rest[idx..];
            let normalized = if pq.starts_with('?') {
                format!("/{pq}")
            } else {
                pq.to_owned()
            };
            (&rest[..idx], normalized)
        }
        None => (rest, "/".to_owned()),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("Refusing URL with missing host or embedded credentials.".to_owned());
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_bracket.split_once(']') else {
            return Err("Malformed IPv6 host in URL.".to_owned());
        };
        if ipv6.is_empty() {
            return Err("Empty IPv6 host in URL.".to_owned());
        }
        let port = if tail.is_empty() {
            443
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| "Invalid port in URL.".to_owned())?
        } else {
            return Err("Malformed port suffix in URL.".to_owned());
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let port = p_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| "Invalid port in URL.".to_owned())?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 443)
    };

    if host.is_empty() {
        return Err("URL host is empty.".to_owned());
    }

    Ok(ParsedHttpsUrl {
        host,
        port,
        path_and_query,
    })
}

fn resolve_redirect_https(current: &ParsedHttpsUrl, location: &str) -> Result<ParsedHttpsUrl, String> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err("Redirect returned an empty Location header.".to_owned());
    }
    if loc.contains("://") {
        return parse_https_url(loc);
    }
    if loc.starts_with("//") {
        return parse_https_url(&format!("https:{loc}"));
    }
    if loc.starts_with('/') {
        let rebuilt = if current.port == 443 {
            format!("https://{}{}", current.host, loc)
        } else {
            format!("https://{}:{}{}", current.host, current.port, loc)
        };
        return parse_https_url(&rebuilt);
    }
    Err(format!("Unsupported relative redirect Location: {loc}"))
}

#[cfg(windows)]
fn download_https_exact_winhttp<F>(
    initial_url: &str,
    dest_path: &Path,
    expected_size: u64,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(u64, u64),
{
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ffi::OsStr;
    use windows::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
        WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_QUERY_CONTENT_LENGTH,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
        WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
        WinHttpSetOption, WinHttpSetTimeouts,
    };
    use windows::core::PCWSTR;

    struct WinHttpHandle(*mut c_void);
    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let wide = |s: &str| -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    };

    let query_header_string = |req: *mut c_void, flag: u32| -> Result<Option<String>, String> {
        let mut len_bytes: u32 = 0;
        let _ = unsafe {
            WinHttpQueryHeaders(req, flag, PCWSTR::null(), None, &mut len_bytes, std::ptr::null_mut())
        };
        if len_bytes == 0 {
            return Ok(None);
        }
        let mut buf = vec![0u16; (len_bytes as usize).div_ceil(2)];
        let res = unsafe {
            WinHttpQueryHeaders(
                req,
                flag,
                PCWSTR::null(),
                Some(buf.as_mut_ptr().cast()),
                &mut len_bytes,
                std::ptr::null_mut(),
            )
        };
        if res.is_err() {
            return Ok(None);
        }
        let chars = (len_bytes as usize) / 2;
        let slice = &buf[..chars.min(buf.len())];
        let trimmed = slice.split(|&c| c == 0).next().unwrap_or(slice);
        Ok(Some(String::from_utf16_lossy(trimmed)))
    };

    let agent = wide("larp-launcher/0.9 (VIrage v1.1.2 downloader)");
    let session_raw = unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session_raw.is_null() {
        return Err(format!("WinHttpOpen failed: {}", io::Error::last_os_error()));
    }
    let session = WinHttpHandle(session_raw);

    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 30_000);
        let tls_12_13: u32 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
        if WinHttpSetOption(
            Some(session.0),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            Some(&tls_12_13.to_ne_bytes()),
        )
        .is_err()
        {
            let tls_12: u32 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
            let _ = WinHttpSetOption(
                Some(session.0),
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                Some(&tls_12.to_ne_bytes()),
            );
        }
        let redirect_never: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            Some(session.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&redirect_never.to_ne_bytes()),
        );
    }

    let mut current = parse_https_url(initial_url)?;
    let verb = wide("GET");

    for hop in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::Acquire) {
            return Err("Download cancelled.".to_owned());
        }

        let host_w = wide(&current.host);
        let conn_raw = unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), current.port, 0) };
        if conn_raw.is_null() {
            return Err(format!(
                "WinHttpConnect({}) failed: {}",
                current.host,
                io::Error::last_os_error()
            ));
        }
        let conn = WinHttpHandle(conn_raw);

        let path_w = wide(&current.path_and_query);
        let req_raw = unsafe {
            WinHttpOpenRequest(
                conn.0,
                PCWSTR(verb.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        if req_raw.is_null() {
            return Err(format!(
                "WinHttpOpenRequest failed: {}",
                io::Error::last_os_error()
            ));
        }
        let req = WinHttpHandle(req_raw);

        unsafe {
            let redirect_never: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
            WinHttpSetOption(
                Some(req.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&redirect_never.to_ne_bytes()),
            )
            .map_err(|e| format!("Failed disabling automatic WinHTTP redirects: {e}"))?;
            WinHttpSendRequest(req.0, None, None, 0, 0, 0)
                .map_err(|e| format!("WinHttpSendRequest failed: {e}"))?;
            WinHttpReceiveResponse(req.0, std::ptr::null_mut())
                .map_err(|e| format!("WinHttpReceiveResponse failed: {e}"))?;
        }

        let mut status_code: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut status_code as *mut u32).cast()),
                &mut status_len,
                std::ptr::null_mut(),
            )
            .map_err(|e| format!("Failed reading HTTP status code: {e}"))?;
        }

        if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err("Too many HTTPS redirects while downloading VIrage.".to_owned());
            }
            let location = query_header_string(req.0, WINHTTP_QUERY_LOCATION)?
                .ok_or_else(|| format!("HTTP {status_code} redirect missing Location header."))?;
            current = resolve_redirect_https(&current, &location)?;
            continue;
        }

        if status_code != 200 {
            return Err(format!("Server returned unexpected HTTP status {status_code}."));
        }

        if let Some(cl_raw) = query_header_string(req.0, WINHTTP_QUERY_CONTENT_LENGTH)?
            && let Ok(cl) = cl_raw.trim().parse::<u64>()
            && cl != expected_size
        {
            return Err(format!(
                "Content-Length mismatch: server advertised {cl} bytes, expected {expected_size} bytes."
            ));
        }

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest_path)
            .map_err(|e| format!("Failed creating temp download {}: {e}", dest_path.display()))?;

        let mut buf = vec![0u8; 64 * 1024];
        let mut downloaded: u64 = 0;
        let mut last_reported: u64 = 0;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err("Download cancelled.".to_owned());
            }
            let mut bytes_read: u32 = 0;
            unsafe {
                WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut bytes_read,
                )
                .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
            }
            if bytes_read == 0 {
                break;
            }
            downloaded = downloaded.saturating_add(bytes_read as u64);
            if downloaded > expected_size {
                return Err(format!(
                    "Download exceeded pinned size limit ({expected_size} bytes)."
                ));
            }
            file.write_all(&buf[..bytes_read as usize])
                .map_err(|e| format!("Failed writing temp download: {e}"))?;
            if downloaded == expected_size || downloaded.saturating_sub(last_reported) >= 128 * 1024 {
                last_reported = downloaded;
                on_progress(downloaded, expected_size);
            }
        }
        file.flush()
            .map_err(|e| format!("Failed flushing temp download: {e}"))?;
        drop(file);

        if downloaded != expected_size {
            return Err(format!(
                "Incomplete download: received {downloaded} bytes, expected {expected_size} bytes."
            ));
        }
        on_progress(downloaded, expected_size);
        return Ok(());
    }

    Err("Redirect loop exhausted while downloading VIrage.".to_owned())
}

#[cfg(not(windows))]
fn download_https_exact_winhttp<F>(
    _initial_url: &str,
    _dest_path: &Path,
    _expected_size: u64,
    _cancel: &AtomicBool,
    _on_progress: F,
) -> Result<(), String>
where
    F: FnMut(u64, u64),
{
    Err("On-demand VIrage WinHTTP download is only supported on Windows.".to_owned())
}

/// Downloads, SHA-256 verifies, safely extracts, and atomically installs `virage-v1.1.2-headless-win-x64.zip`.
pub fn download_and_install<F>(
    data_dir: &Path,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<ViragePackageStatus, String>
where
    F: FnMut(VirageRunStatus, u64, u64, String),
{
    let pkg_root = package_root(data_dir);
    fs::create_dir_all(&pkg_root)
        .map_err(|e| format!("Failed creating {}: {e}", pkg_root.display()))?;
    ensure_no_reparse_chain(&pkg_root)?;

    let tmp_zip = pkg_root.join(format!(".download-{}.tmp", unique_nonce()));
    let mut tmp_guard = TempFileGuard::new(tmp_zip.clone());

    on_progress(
        VirageRunStatus::Downloading,
        0,
        ZIP_SIZE,
        format!("Downloading {PACKAGE_NAME}.zip…"),
    );

    download_https_exact_winhttp(URL, &tmp_zip, ZIP_SIZE, cancel, |got, total| {
        on_progress(
            VirageRunStatus::Downloading,
            got,
            total,
            format!(
                "Downloading VIrage v1.1.2 ({:.1} / {:.1} MiB)…",
                got as f64 / (1024.0 * 1024.0),
                total as f64 / (1024.0 * 1024.0)
            ),
        );
    })?;

    if cancel.load(Ordering::Acquire) {
        return Err("Download cancelled.".to_owned());
    }

    on_progress(
        VirageRunStatus::Verifying,
        ZIP_SIZE,
        ZIP_SIZE,
        "Verifying archive SHA-256 and extracting safely…".to_owned(),
    );

    let installed = unpack_zip_with_limits(
        &tmp_zip,
        &pkg_root,
        PACKAGE_VERSION,
        Some(ZIP_SIZE),
        Some(ZIP_SHA256),
        MODULE_SHA256,
        MAX_ENTRY_BYTES,
        MAX_TOTAL_BYTES,
    )?;

    let _ = fs::remove_file(&tmp_zip);
    tmp_guard.defuse();
    Ok(installed)
}

fn epoch_to_utc_stamp(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil_from_days (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}{m:02}{d:02}-{hour:02}{minute:02}{second:02}")
}

pub fn create_session(
    data_dir: &Path,
    mode: VirageMode,
    console_profile: &str,
    module_path: PathBuf,
    module_sha256: String,
) -> Result<VirageLaunchConfig, String> {
    let sess_root = sessions_root(data_dir);
    fs::create_dir_all(&sess_root)
        .map_err(|e| format!("Failed creating {}: {e}", sess_root.display()))?;
    ensure_no_reparse_chain(&sess_root)?;

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let base_name = epoch_to_utc_stamp(now_secs);
    let mut session_dir = sess_root.join(&base_name);
    if session_dir.exists() {
        let mut suffix = 2u32;
        loop {
            let cand = sess_root.join(format!("{base_name}-{suffix}"));
            if !cand.exists() {
                session_dir = cand;
                break;
            }
            suffix += 1;
        }
    }

    let series_dir = session_dir.join("series");
    fs::create_dir_all(&series_dir)
        .map_err(|e| format!("Failed creating session series dir {}: {e}", series_dir.display()))?;

    let normalized_console = normalize_console_profile(Some(console_profile));
    let meta = SessionMeta {
        mode,
        preset: mode.preset(&normalized_console).to_owned(),
        route: mode.route().to_owned(),
        console_profile: normalized_console.clone(),
        expected_runs: mode.runs(),
        warmup_runs: mode.warmup_runs().parse::<u32>().unwrap_or(0),
        package_version: PACKAGE_VERSION.to_owned(),
        module_sha256: module_sha256.clone(),
        started_epoch: now_secs,
        ended_epoch: None,
        exit_code: None,
        cancelled: false,
        wait_error: None,
    };
    let meta_json = serde_json::to_vec_pretty(&meta)
        .map_err(|e| format!("Failed serializing session metadata: {e}"))?;
    atomic_write(&session_dir.join("session-meta.json"), &meta_json)?;

    Ok(VirageLaunchConfig {
        mode,
        module_path,
        module_sha256,
        console_profile: normalized_console,
        port_manifest_path: session_dir.join("port.json"),
        session_dir,
        series_dir,
    })
}

pub fn record_session_exit(
    session_dir: &Path,
    exit_code: Option<i32>,
    cancelled: bool,
    wait_error: Option<&str>,
) -> VirageSessionSummary {
    let meta_path = session_dir.join("session-meta.json");
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    if let Ok(raw) = read_bounded_json(&meta_path)
        && let Ok(mut meta) = serde_json::from_str::<SessionMeta>(&raw)
    {
        meta.ended_epoch = Some(now_secs);
        meta.exit_code = exit_code;
        meta.cancelled = cancelled;
        meta.wait_error = wait_error.map(str::to_owned);
        if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
            let _ = atomic_write(&meta_path, &bytes);
        }
    }
    inspect_session(session_dir)
}

fn read_bounded_json(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || is_reparse_point(&meta) {
        return Err("Refusing non-regular or symlinked JSON file.".to_owned());
    }
    if meta.len() > MAX_JSON_BYTES {
        return Err("JSON file exceeds 4 MiB safety limit.".to_owned());
    }
    fs::read_to_string(path).map_err(|e| e.to_string())
}

fn inspect_series_dir(series_dir: &Path) -> (Vec<String>, u32, Option<bool>) {
    let Ok(rd) = fs::read_dir(series_dir) else {
        return (Vec::new(), 0, None);
    };
    let mut pass_files = Vec::new();
    let mut summary_runs: Option<u32> = None;
    let mut explicit_valid: Option<bool> = None;

    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();

    for path in entries {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || is_reparse_point(&meta) || meta.len() == 0 {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".json") {
            if let Ok(text) = read_bounded_json(&path)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
            {
                if let Some(obj) = val.as_object() {
                    if let Some(v) = obj
                        .get("verifier_passed")
                        .or_else(|| obj.get("verified"))
                        .or_else(|| obj.get("valid"))
                        .and_then(|v| v.as_bool())
                    {
                        explicit_valid = match (explicit_valid, v) {
                            (Some(false), _) | (_, false) => Some(false),
                            _ => Some(true),
                        };
                    }
                    if let Some(n) = obj
                        .get("completed_runs")
                        .or_else(|| obj.get("runs_completed"))
                        .and_then(|v| v.as_u64())
                    {
                        summary_runs = Some(n.min(u32::MAX as u64) as u32);
                        continue;
                    }
                    if let Some(arr) = obj.get("runs").and_then(|v| v.as_array()) {
                        summary_runs = Some(arr.len().min(u32::MAX as usize) as u32);
                        continue;
                    }
                }
            }
            pass_files.push(name.to_owned());
        } else if lower.ends_with(".csv") || lower.ends_with(".toml") {
            pass_files.push(name.to_owned());
        }
    }

    let observed = summary_runs.unwrap_or(pass_files.len().min(u32::MAX as usize) as u32);
    (pass_files, observed, explicit_valid)
}

/// Inspects `session\bench-state.json` and `session\series\` honestly.
/// Exit code `0` alone NEVER marks a session completed or validated.
pub fn inspect_session(session_dir: &Path) -> VirageSessionSummary {
    let id = session_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("session")
        .to_owned();
    let meta = read_bounded_json(&session_dir.join("session-meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<SessionMeta>(&s).ok());

    let mode = meta.as_ref().map_or(VirageMode::Quick, |m| m.mode);
    let console_profile = meta
        .as_ref()
        .map_or_else(|| "series-s".to_owned(), |m| m.console_profile.clone());
    let expected_runs = meta.as_ref().map_or_else(|| mode.runs(), |m| m.expected_runs);
    let warmup_runs = meta
        .as_ref()
        .map_or_else(|| mode.warmup_runs().parse().unwrap_or(0), |m| m.warmup_runs);
    let preset = meta
        .as_ref()
        .map_or_else(|| mode.preset(&console_profile).to_owned(), |m| m.preset.clone());
    let route = meta
        .as_ref()
        .map_or_else(|| mode.route().to_owned(), |m| m.route.clone());
    let started_epoch = meta.as_ref().map_or(0, |m| m.started_epoch);
    let ended_epoch = meta.as_ref().and_then(|m| m.ended_epoch);
    let exit_code = meta.as_ref().and_then(|m| m.exit_code);
    let cancelled = meta.as_ref().is_some_and(|m| m.cancelled);
    let wait_error = meta.as_ref().and_then(|m| m.wait_error.clone());
    let has_port_manifest = is_plain_file(&session_dir.join("port.json"));

    let bench_state_path = session_dir.join("bench-state.json");
    let mut bench_state_loaded = false;
    let mut bench_state_err: Option<String> = None;

    match read_bounded_json(&bench_state_path) {
        Ok(raw) => match serde_json::from_str::<BenchStateDisk>(&raw) {
            Ok(bs) => {
                if !bs.module_sha256.eq_ignore_ascii_case(MODULE_SHA256) {
                    bench_state_err = Some("bench-state.json module_sha256 mismatch.".to_owned());
                } else if let Some(err) = bs.error.filter(|s| !s.trim().is_empty()) {
                    bench_state_err = Some(format!("VIrage bridge error: {err}"));
                } else if !bs.loaded {
                    bench_state_err = Some("bench-state.json reported loaded=false.".to_owned());
                } else {
                    bench_state_loaded = true;
                }
            }
            Err(e) => bench_state_err = Some(format!("Invalid bench-state.json: {e}")),
        },
        Err(_) => {
            bench_state_err = Some("Missing bench-state.json.".to_owned());
        }
    }

    let (pass_files, observed_passes, explicit_valid) = inspect_series_dir(&session_dir.join("series"));

    let mut error = wait_error.clone().or(bench_state_err);
    let completed = !cancelled
        && wait_error.is_none()
        && bench_state_loaded
        && observed_passes >= expected_runs;
    let validated = completed && explicit_valid == Some(true);

    let status = if cancelled {
        VirageRunStatus::Cancelled
    } else if wait_error.is_some() || (!bench_state_loaded && ended_epoch.is_some()) {
        VirageRunStatus::Error
    } else if completed {
        VirageRunStatus::Completed
    } else if ended_epoch.is_none() {
        VirageRunStatus::Running
    } else {
        if error.is_none() {
            error = Some(format!(
                "Session exited (code {exit_code:?}) with {observed_passes}/{expected_runs} recorded pass(es)."
            ));
        }
        VirageRunStatus::Incomplete
    };

    VirageSessionSummary {
        id,
        session_dir: session_dir.to_string_lossy().into_owned(),
        status,
        mode,
        preset,
        route,
        console_profile,
        expected_runs,
        warmup_runs,
        observed_passes,
        pass_files,
        completed,
        validated,
        bench_state_loaded,
        exit_code,
        started_epoch,
        ended_epoch,
        has_port_manifest,
        error,
    }
}

pub fn list_sessions(data_dir: &Path) -> Vec<VirageSessionSummary> {
    let root = sessions_root(data_dir);
    let Ok(rd) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m)) {
            items.push(inspect_session(&p));
        }
    }
    items.sort_by(|a, b| {
        b.started_epoch
            .cmp(&a.started_epoch)
            .then_with(|| b.id.cmp(&a.id))
    });
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-virage-test-{tag}-{}", unique_nonce()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8], Option<u32>)]) {
        let file = fs::File::create(path).unwrap();
        let mut zw = ZipWriter::new(file);
        for &(name, data, mode) in entries {
            let mut opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            if let Some(m) = mode {
                opts = opts.unix_permissions(m);
            }
            zw.start_file(name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    fn sha256_bytes_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        crate::sdk::hex_lower(&Sha256::digest(bytes))
    }

    #[test]
    fn zip_slip_ads_absolute_and_symlink_entries_rejected_and_staging_cleaned() {
        let root = make_temp_dir("zip-slip");
        let pkg_root = root.join("package");
        let cases: &[(&str, &[(&str, &[u8], Option<u32>)])] = &[
            ("dotdot", &[("../evil.txt", b"x", None)]),
            ("abs-slash", &[("/evil.txt", b"x", None)]),
            ("abs-backslash", &[("\\evil.txt", b"x", None)]),
            ("drive-colon", &[("C:/evil.txt", b"x", None)]),
            ("ads-colon", &[("mods/VIrage.asi:stream", b"x", None)]),
            ("symlink", &[("mods/VIrage.asi", b"target", Some(0o120777))]),
            ("reserved", &[("mods/CON.txt", b"x", None)]),
        ];

        for (label, entries) in cases {
            let zip_path = root.join(format!("{label}.zip"));
            write_zip(&zip_path, entries);
            let res = unpack_zip_with_limits(
                &zip_path,
                &pkg_root,
                PACKAGE_VERSION,
                None,
                None,
                "0".repeat(64).as_str(),
                MAX_ENTRY_BYTES,
                MAX_TOTAL_BYTES,
            );
            assert!(res.is_err(), "expected rejection for {label}, got {res:?}");
            if pkg_root.exists() {
                let leftovers: Vec<_> = fs::read_dir(&pkg_root)
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                assert!(
                    leftovers.is_empty(),
                    "staging directory leaked for {label}: {leftovers:?}"
                );
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_bomb_per_entry_and_total_caps_reject_and_clean_staging() {
        let root = make_temp_dir("zip-bomb");
        let pkg_root = root.join("package");

        let big_entry = vec![b'A'; 2048];
        let z1 = root.join("entry-bomb.zip");
        write_zip(&z1, &[("mods/VIrage.asi", &big_entry, None)]);
        assert!(unpack_zip_with_limits(
            &z1,
            &pkg_root,
            PACKAGE_VERSION,
            None,
            None,
            &sha256_bytes_hex(&big_entry),
            1024,
            8192,
        )
        .is_err());

        let z2 = root.join("total-bomb.zip");
        write_zip(
            &z2,
            &[
                ("mods/VIrage.asi", &[1u8; 600], None),
                ("VIrage-App.exe", &[2u8; 600], None),
                (QUICK_ROUTE, &[3u8; 600], None),
                (REF_ROUTE, &[4u8; 600], None),
            ],
        );
        assert!(unpack_zip_with_limits(
            &z2,
            &pkg_root,
            PACKAGE_VERSION,
            None,
            None,
            &sha256_bytes_hex(&[1u8; 600]),
            1024,
            1500,
        )
        .is_err());

        let leftovers: Vec<_> = fs::read_dir(&pkg_root).unwrap().flatten().collect();
        assert!(leftovers.is_empty(), "staging leaked after zip-bomb failure");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn archive_and_module_sha256_and_required_files_enforced() {
        let root = make_temp_dir("sha-layout");
        let pkg_root = root.join("package");
        let asi = b"fake-virage-asi-payload";
        let asi_sha = sha256_bytes_hex(asi);

        // Missing VIrage-App.exe rejected even when module SHA-256 matches.
        let z_missing = root.join("missing-app.zip");
        write_zip(
            &z_missing,
            &[
                ("mods/VIrage.asi", asi, None),
                (QUICK_ROUTE, b"route", None),
                (REF_ROUTE, b"track", None),
            ],
        );
        let missing_err = unpack_zip_with_limits(
            &z_missing,
            &pkg_root,
            PACKAGE_VERSION,
            None,
            None,
            &asi_sha,
            MAX_ENTRY_BYTES,
            MAX_TOTAL_BYTES,
        )
        .unwrap_err();
        assert!(missing_err.contains("VIrage-App.exe"), "got: {missing_err}");

        // Valid wrapped archive accepted when both archive and module SHA-256 match.
        let z_good = root.join("good.zip");
        let w = |rel: &str| format!("{PACKAGE_NAME}/{rel}");
        write_zip(
            &z_good,
            &[
                (&w("mods/VIrage.asi"), asi, None),
                (&w("VIrage-App.exe"), b"app", None),
                (&w(QUICK_ROUTE), b"flight", None),
                (&w(REF_ROUTE), b"toml", None),
            ],
        );
        let z_bytes = fs::read(&z_good).unwrap();
        let z_sha = sha256_bytes_hex(&z_bytes);
        let z_len = z_bytes.len() as u64;

        // Wrong archive SHA-256 rejected.
        assert!(unpack_zip_with_limits(
            &z_good,
            &pkg_root,
            PACKAGE_VERSION,
            Some(z_len),
            Some(&"f".repeat(64)),
            &asi_sha,
            MAX_ENTRY_BYTES,
            MAX_TOTAL_BYTES,
        )
        .is_err());

        // Wrong module SHA-256 rejected.
        assert!(unpack_zip_with_limits(
            &z_good,
            &pkg_root,
            PACKAGE_VERSION,
            Some(z_len),
            Some(&z_sha),
            &"a".repeat(64),
            MAX_ENTRY_BYTES,
            MAX_TOTAL_BYTES,
        )
        .is_err());

        // Exact match succeeds and installs cleanly without wrapper nesting.
        let ok = unpack_zip_with_limits(
            &z_good,
            &pkg_root,
            PACKAGE_VERSION,
            Some(z_len),
            Some(&z_sha),
            &asi_sha,
            MAX_ENTRY_BYTES,
            MAX_TOTAL_BYTES,
        )
        .expect("valid archive must install");
        assert!(ok.installed);
        assert!(ok.has_validator_app);
        assert_eq!(ok.module_sha256.as_deref(), Some(asi_sha.as_str()));
        assert!(verify_package_dir(&pkg_root.join(PACKAGE_VERSION), &asi_sha).installed);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn https_redirect_rejects_http_downgrade_and_debug_vars_reject_bench_module_keys() {
        let base = parse_https_url(URL).expect("pinned URL must parse");
        assert_eq!(base.host, "github.com");
        assert_eq!(base.port, 443);

        assert!(resolve_redirect_https(&base, "http://github.com/downgrade.zip").is_err());
        assert!(resolve_redirect_https(&base, "https://user:pass@github.com/file.zip").is_err());
        let ok = resolve_redirect_https(&base, "https://objects.githubusercontent.com/pkg.zip")
            .expect("https redirect allowed");
        assert_eq!(ok.host, "objects.githubusercontent.com");

        // `debug_vars.rs` allowlist must reject VIrage internal bridge keys in user custom_env.
        for key in [
            "LARP_BENCH_MODULE",
            "LARP_BENCH_SHA256",
            "VIRAGE_AUTO",
            "VIRAGE_ROUTE",
            "BENCHMARK_RUN_DIR",
        ] {
            assert!(
                crate::debug_vars::validate_debug_var_entry(key, "1", None).is_err(),
                "custom debug vars must reject {key}"
            );
        }
    }

    #[test]
    fn inspect_session_never_treats_exit_zero_alone_as_completed() {
        let root = make_temp_dir("session-inspect");
        let cfg = create_session(
            &root,
            VirageMode::PortWatchReference,
            "series-x",
            root.join("mods/VIrage.asi"),
            MODULE_SHA256.to_owned(),
        )
        .unwrap();
        assert_eq!(cfg.console_profile, "series-x");

        // Exit code 0 with missing bench-state.json and 0 series passes is NOT completed.
        let s1 = record_session_exit(&cfg.session_dir, Some(0), false, None);
        assert!(!s1.completed);
        assert!(!s1.validated);
        assert_eq!(s1.status, VirageRunStatus::Error);

        // Loaded bench-state.json with only 2/7 passes is Incomplete.
        let bs = serde_json::json!({
            "schema": 1,
            "engine": "classic",
            "version": "0.9.0",
            "module_sha256": MODULE_SHA256,
            "loaded": true,
            "error": null
        });
        fs::write(cfg.session_dir.join("bench-state.json"), bs.to_string()).unwrap();
        fs::write(cfg.series_dir.join("pass-1.csv"), "frame_ms\n16.6\n").unwrap();
        fs::write(cfg.series_dir.join("pass-2.csv"), "frame_ms\n16.7\n").unwrap();
        let s2 = inspect_session(&cfg.session_dir);
        assert!(!s2.completed);
        assert!(!s2.validated);
        assert_eq!(s2.observed_passes, 2);
        assert_eq!(s2.status, VirageRunStatus::Incomplete);

        // Completed 7/7 passes + verified summary JSON -> completed & validated.
        fs::write(
            cfg.series_dir.join("summary.json"),
            r#"{"completed_runs": 7, "verifier_passed": true}"#,
        )
        .unwrap();
        let s3 = inspect_session(&cfg.session_dir);
        assert!(s3.completed);
        assert!(s3.validated);
        assert_eq!(s3.observed_passes, 7);
        assert_eq!(s3.status, VirageRunStatus::Completed);

        let _ = fs::remove_dir_all(&root);
    }
}
