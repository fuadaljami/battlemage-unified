// PortWatch / VIrage v1.1.2 headless package manager, verifier, and session inspector.
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Integrates the external headless benchmark bundle published by `VIrage-bench/VIrage` v1.1.2
// (GPL-3.0-or-later). No binaries or archives are bundled in this repository; packages are
// downloaded on demand strictly over HTTPS with pinned size and SHA-256 verification.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
pub const MODULE_SHA256: &str = "2580427766ef25a444a428f999bb4827416abc5f7e747dc63c3ab61119255116";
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
    "mods/VIrage.ini",
    "VIrage-App.exe",
    "mods/routes/city_60s.flight",
    "mods/tracks/virage-reference.toml",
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

    /// Value passed to `VIRAGE_RUNS` (measured runs per pass).
    pub fn runs_per_pass(self) -> u32 {
        1
    }

    /// Number of pass results expected inside `series/`.
    pub fn expected_passes(self) -> u32 {
        match self {
            Self::Quick => 1,
            Self::PortWatchReference => 7,
        }
    }

    pub fn warmup_runs(self) -> &'static str {
        match self {
            Self::Quick => "1",
            Self::PortWatchReference => "1",
        }
    }

    pub fn preset(self, console_profile: &str) -> &'static str {
        match self {
            Self::Quick => "custom",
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedViragePackage {
    pub package_dir: PathBuf,
    pub module_path: PathBuf,
    pub module_sha256: String,
    pub validator_app_path: PathBuf,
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
    #[serde(default)]
    verifier_passed: Option<bool>,
    #[serde(default)]
    verifier_error: Option<String>,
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

/// Re-verifies all required package files and `mods\VIrage.asi` SHA-256 before launch or post-verify.
pub fn verify_installed_package(data_dir: &Path) -> Result<VerifiedViragePackage, String> {
    let status = package_status(data_dir);
    if !status.installed {
        return Err(status
            .error
            .unwrap_or_else(|| "VIrage v1.1.2 package is not installed.".to_owned()));
    }
    let pkg_dir = PathBuf::from(&status.package_dir);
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
    let validator_app_path = pkg_dir.join("VIrage-App.exe");
    ensure_no_reparse_chain(&validator_app_path)?;
    if !is_plain_file(&validator_app_path) {
        return Err(format!(
            "Missing or invalid VIrage validator executable: {}",
            validator_app_path.display()
        ));
    }
    Ok(VerifiedViragePackage {
        package_dir: pkg_dir,
        module_path: asi,
        module_sha256: sha,
        validator_app_path,
    })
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
        expected_runs: mode.expected_passes(),
        warmup_runs: mode.warmup_runs().parse::<u32>().unwrap_or(1),
        package_version: PACKAGE_VERSION.to_owned(),
        module_sha256: module_sha256.clone(),
        started_epoch: now_secs,
        ended_epoch: None,
        exit_code: None,
        cancelled: false,
        wait_error: None,
        verifier_passed: None,
        verifier_error: None,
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

fn update_session_meta<F>(session_dir: &Path, mutate: F)
where
    F: FnOnce(&mut SessionMeta),
{
    let meta_path = session_dir.join("session-meta.json");
    if let Ok(raw) = read_bounded_json(&meta_path)
        && let Ok(mut meta) = serde_json::from_str::<SessionMeta>(&raw)
    {
        mutate(&mut meta);
        if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
            let _ = atomic_write(&meta_path, &bytes);
        }
    }
}

pub fn record_session_exit(
    session_dir: &Path,
    exit_code: Option<i32>,
    cancelled: bool,
    wait_error: Option<&str>,
) -> VirageSessionSummary {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    update_session_meta(session_dir, |meta| {
        meta.ended_epoch = Some(now_secs);
        meta.exit_code = exit_code;
        meta.cancelled = cancelled;
        meta.wait_error = wait_error.map(str::to_owned);
        meta.verifier_passed = None;
        meta.verifier_error = None;
    });
    inspect_session(session_dir)
}

pub fn record_verifier_result(
    session_dir: &Path,
    passed: bool,
    verifier_error: Option<&str>,
) -> VirageSessionSummary {
    update_session_meta(session_dir, |meta| {
        meta.verifier_passed = Some(passed);
        meta.verifier_error = verifier_error.map(str::to_owned);
    });
    inspect_session(session_dir)
}

const VERIFY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_VERIFY_LOG_READ_BYTES: u64 = 256 * 1024;

fn ensure_plain_verifier_log(log_path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(log_path)
        && (!meta.is_file() || is_reparse_point(&meta))
    {
        return Err(format!(
            "Refusing non-regular or symlinked verifier log: {}",
            log_path.display()
        ));
    }
    Ok(())
}

fn read_first_fail_line(log_path: &Path, start_offset: u64) -> Option<String> {
    let mut f = fs::File::open(log_path).ok()?;
    f.seek(SeekFrom::Start(start_offset)).ok()?;
    let mut bytes = Vec::new();
    f.take(MAX_VERIFY_LOG_READ_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .map(str::trim)
        .find(|line| line.contains("[FAIL]"))
        .map(|line| line.chars().take(200).collect())
}

fn run_verify_invocation(
    mut cmd: Command,
    log_path: &Path,
    pass_label: &str,
    timeout: Duration,
) -> Result<(), String> {
    ensure_plain_verifier_log(log_path)?;
    let mut log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| format!("Failed opening verifier log {}: {e}", log_path.display()))?;
    let _ = writeln!(log_file, "=== verify {pass_label} ===");
    let _ = log_file.flush();
    let chunk_start = log_file.metadata().map(|m| m.len()).unwrap_or(0);

    let stdout_file = log_file
        .try_clone()
        .map_err(|e| format!("Failed cloning verifier log handle for stdout: {e}"))?;
    let stderr_file = log_file
        .try_clone()
        .map_err(|e| format!("Failed cloning verifier log handle for stderr: {e}"))?;
    drop(log_file);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed launching VIrage-App.exe verify for {pass_label}: {e}"))?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "VIrage-App.exe verify timed out after {}s for {pass_label}.",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Failed polling VIrage-App.exe verify for {pass_label}: {e}"
                ));
            }
        }
    };

    if status.success() {
        return Ok(());
    }
    if let Some(fail_line) = read_first_fail_line(log_path, chunk_start) {
        return Err(fail_line);
    }
    let code_str = status
        .code()
        .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
    Err(format!(
        "VIrage-App.exe verify failed for {pass_label} (exit {code_str})."
    ))
}

fn run_post_verify_with_timeout(
    package: &VerifiedViragePackage,
    session_dir: &Path,
    pass_dirs: &[PathBuf],
    timeout: Duration,
) -> Result<(), String> {
    if pass_dirs.is_empty() {
        return Err("No VIrage pass directories found to verify.".to_owned());
    }
    ensure_no_reparse_chain(&package.package_dir)?;
    ensure_no_reparse_chain(&package.validator_app_path)?;
    if !is_plain_file(&package.validator_app_path) {
        return Err(format!(
            "VIrage-App.exe is missing or not a regular file: {}",
            package.validator_app_path.display()
        ));
    }
    ensure_no_reparse_chain(session_dir)?;
    if !fs::symlink_metadata(session_dir).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m)) {
        return Err(format!(
            "VIrage session directory is invalid: {}",
            session_dir.display()
        ));
    }

    let log_path = session_dir.join("verifier.log");
    for pass_dir in pass_dirs {
        ensure_no_reparse_chain(pass_dir)?;
        if !fs::symlink_metadata(pass_dir).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m)) {
            return Err(format!(
                "VIrage pass directory is invalid: {}",
                pass_dir.display()
            ));
        }
        let pass_label = pass_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("series")
            .to_owned();
        let mut cmd = Command::new(&package.validator_app_path);
        cmd.args(["verify"])
            .arg(pass_dir)
            .args(["--official", MODULE_SHA256]);
        run_verify_invocation(cmd, &log_path, &pass_label, timeout)?;
    }
    Ok(())
}

/// Runs bounded `VIrage-App.exe verify <pass_dir> --official <MODULE_SHA256>` with
/// stdout/stderr redirected to `<session_dir>\verifier.log` and a 30s deadline per pass.
pub fn run_post_verify(
    package: &VerifiedViragePackage,
    session_dir: &Path,
    pass_dirs: &[PathBuf],
) -> Result<(), String> {
    run_post_verify_with_timeout(package, session_dir, pass_dirs, VERIFY_TIMEOUT)
}

/// Records process exit and, when cleanly completed with all expected passes, runs
/// `VIrage-App.exe verify` and persists `verifier_passed` / `verifier_error`.
pub fn finalize_session_exit(
    data_dir: &Path,
    session_dir: &Path,
    exit_code: Option<i32>,
    cancelled: bool,
    wait_error: Option<&str>,
) -> VirageSessionSummary {
    let _ = record_session_exit(session_dir, exit_code, cancelled, wait_error);
    let pre = inspect_session_detailed(session_dir);
    let should_verify = !cancelled
        && wait_error.is_none()
        && exit_code == Some(0)
        && pre.summary.bench_state_loaded
        && pre.summary.observed_passes >= pre.summary.expected_runs
        && pre.explicit_valid != Some(false);
    if !should_verify {
        return pre.summary;
    }

    match verify_installed_package(data_dir)
        .and_then(|pkg| run_post_verify(&pkg, session_dir, &pre.pass_dirs))
    {
        Ok(()) => record_verifier_result(session_dir, true, None),
        Err(e) => record_verifier_result(session_dir, false, Some(&e)),
    }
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

struct SeriesInspection {
    pass_files: Vec<String>,
    pass_dirs: Vec<PathBuf>,
    observed_passes: u32,
    explicit_valid: Option<bool>,
    series_error: Option<String>,
}

fn is_run_nn_json(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("run_") else {
        return false;
    };
    let Some(digits) = rest.strip_suffix(".json") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn fold_run_json_validity(
    path: &Path,
    label: &str,
    explicit_valid: &mut Option<bool>,
    series_error: &mut Option<String>,
) {
    let text = match read_bounded_json(path) {
        Ok(t) => t,
        Err(e) => {
            *explicit_valid = Some(false);
            if series_error.is_none() {
                *series_error = Some(format!("Failed reading {label}: {e}"));
            }
            return;
        }
    };
    let val: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            *explicit_valid = Some(false);
            if series_error.is_none() {
                *series_error = Some(format!("Invalid JSON in {label}: {e}"));
            }
            return;
        }
    };
    let Some(obj) = val.as_object() else {
        *explicit_valid = Some(false);
        if series_error.is_none() {
            *series_error = Some(format!("Expected JSON object in {label}."));
        }
        return;
    };
    for key in ["valid", "verifier_passed", "verified"] {
        if let Some(v) = obj.get(key).and_then(|v| v.as_bool()) {
            *explicit_valid = match (*explicit_valid, v) {
                (Some(false), _) | (_, false) => Some(false),
                _ => Some(true),
            };
            if !v && series_error.is_none() {
                *series_error = Some(format!("Run output {label} reported {key}=false."));
            }
        }
    }
}

fn inspect_series_dir(series_dir: &Path, mode: VirageMode) -> SeriesInspection {
    let mut out = SeriesInspection {
        pass_files: Vec::new(),
        pass_dirs: Vec::new(),
        observed_passes: 0,
        explicit_valid: None,
        series_error: None,
    };
    if !fs::symlink_metadata(series_dir).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m)) {
        return out;
    }
    let Ok(rd) = fs::read_dir(series_dir) else {
        return out;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();

    match mode {
        VirageMode::Quick => {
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
                if name.eq_ignore_ascii_case("run_01.json") {
                    fold_run_json_validity(
                        &path,
                        name,
                        &mut out.explicit_valid,
                        &mut out.series_error,
                    );
                    out.pass_files.push(name.to_owned());
                    out.pass_dirs.push(series_dir.to_path_buf());
                } else if is_run_nn_json(name) {
                    out.explicit_valid = Some(false);
                    if out.series_error.is_none() {
                        out.series_error = Some(format!(
                            "Unexpected extra run file in Quick series directory: {name}"
                        ));
                    }
                }
            }
        }
        VirageMode::PortWatchReference => {
            for path in entries {
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_dir() || is_reparse_point(&meta) {
                    continue;
                }
                let Some(dir_name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !dir_name.to_ascii_lowercase().starts_with("pass_") {
                    continue;
                }
                let run_path = path.join("run_01.json");
                let Ok(run_meta) = fs::symlink_metadata(&run_path) else {
                    continue;
                };
                if !run_meta.is_file() || is_reparse_point(&run_meta) || run_meta.len() == 0 {
                    continue;
                }
                let label = format!("{dir_name}/run_01.json");
                fold_run_json_validity(
                    &run_path,
                    &label,
                    &mut out.explicit_valid,
                    &mut out.series_error,
                );
                out.pass_files.push(label);
                out.pass_dirs.push(path);
            }
        }
    }

    out.observed_passes = out.pass_files.len().min(u32::MAX as usize) as u32;
    out
}

struct DetailedSessionInspection {
    summary: VirageSessionSummary,
    pass_dirs: Vec<PathBuf>,
    explicit_valid: Option<bool>,
}

fn inspect_session_detailed(session_dir: &Path) -> DetailedSessionInspection {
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
    let expected_runs = meta
        .as_ref()
        .map_or_else(|| mode.expected_passes(), |m| m.expected_runs);
    let warmup_runs = meta
        .as_ref()
        .map_or_else(|| mode.warmup_runs().parse().unwrap_or(1), |m| m.warmup_runs);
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
    let verifier_passed = meta.as_ref().and_then(|m| m.verifier_passed);
    let verifier_error = meta.as_ref().and_then(|m| m.verifier_error.clone());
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

    let series = inspect_series_dir(&session_dir.join("series"), mode);
    let observed_passes = series.observed_passes;
    let explicit_valid = series.explicit_valid;

    let exit_failed = ended_epoch.is_some() && exit_code != Some(0);
    let completed = !cancelled
        && wait_error.is_none()
        && exit_code == Some(0)
        && bench_state_loaded
        && observed_passes >= expected_runs
        && explicit_valid != Some(false)
        && verifier_passed != Some(false);
    let validated = completed && verifier_passed == Some(true) && explicit_valid != Some(false);

    let status = if cancelled {
        VirageRunStatus::Cancelled
    } else if wait_error.is_some()
        || exit_failed
        || verifier_passed == Some(false)
        || explicit_valid == Some(false)
        || (!bench_state_loaded && ended_epoch.is_some())
    {
        VirageRunStatus::Error
    } else if completed {
        VirageRunStatus::Completed
    } else if ended_epoch.is_none() {
        VirageRunStatus::Running
    } else {
        VirageRunStatus::Incomplete
    };

    let mut error = wait_error
        .clone()
        .or_else(|| verifier_error.clone())
        .or(bench_state_err);
    if status == VirageRunStatus::Error && error.is_none() {
        if exit_failed {
            error = Some(format!(
                "larp.exe exited with non-zero code {exit_code:?} ({observed_passes}/{expected_runs} pass(es))."
            ));
        } else if verifier_passed == Some(false) {
            error = Some("VIrage-App.exe verify failed.".to_owned());
        } else if explicit_valid == Some(false) {
            error = series.series_error.or_else(|| {
                Some("Run output reported valid=false or invalid series data.".to_owned())
            });
        }
    } else if status == VirageRunStatus::Incomplete && error.is_none() {
        error = Some(format!(
            "Session exited (code {exit_code:?}) with {observed_passes}/{expected_runs} recorded pass(es)."
        ));
    }

    DetailedSessionInspection {
        summary: VirageSessionSummary {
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
            pass_files: series.pass_files,
            completed,
            validated,
            bench_state_loaded,
            exit_code,
            started_epoch,
            ended_epoch,
            has_port_manifest,
            error,
        },
        pass_dirs: series.pass_dirs,
        explicit_valid,
    }
}

/// Inspects `session\bench-state.json`, `session\series\`, and persisted verifier state honestly.
/// Exit code `0` alone NEVER marks a session completed or validated.
pub fn inspect_session(session_dir: &Path) -> VirageSessionSummary {
    inspect_session_detailed(session_dir).summary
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
                ("mods/VIrage.ini", &[5u8; 600], None),
                ("VIrage-App.exe", &[2u8; 600], None),
                ("mods/routes/city_60s.flight", &[3u8; 600], None),
                ("mods/tracks/virage-reference.toml", &[4u8; 600], None),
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
                ("mods/VIrage.ini", b"ini", None),
                ("mods/routes/city_60s.flight", b"route", None),
                ("mods/tracks/virage-reference.toml", b"track", None),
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

        // Root-level route/track paths (missing mods/ prefix) rejected.
        let z_root_routes = root.join("root-routes.zip");
        write_zip(
            &z_root_routes,
            &[
                ("mods/VIrage.asi", asi, None),
                ("mods/VIrage.ini", b"ini", None),
                ("VIrage-App.exe", b"app", None),
                ("routes/city_60s.flight", b"route", None),
                ("tracks/virage-reference.toml", b"track", None),
            ],
        );
        let root_routes_err = unpack_zip_with_limits(
            &z_root_routes,
            &pkg_root,
            PACKAGE_VERSION,
            None,
            None,
            &asi_sha,
            MAX_ENTRY_BYTES,
            MAX_TOTAL_BYTES,
        )
        .unwrap_err();
        assert!(
            root_routes_err.contains("mods/routes/city_60s.flight"),
            "got: {root_routes_err}"
        );

        // Missing mods/VIrage.ini rejected even when the other four required files exist.
        let z_missing_ini = root.join("missing-ini.zip");
        write_zip(
            &z_missing_ini,
            &[
                ("mods/VIrage.asi", asi, None),
                ("VIrage-App.exe", b"app", None),
                ("mods/routes/city_60s.flight", b"route", None),
                ("mods/tracks/virage-reference.toml", b"track", None),
            ],
        );
        let missing_ini_err = unpack_zip_with_limits(
            &z_missing_ini,
            &pkg_root,
            PACKAGE_VERSION,
            None,
            None,
            &asi_sha,
            MAX_ENTRY_BYTES,
            MAX_TOTAL_BYTES,
        )
        .unwrap_err();
        assert!(
            missing_ini_err.contains("mods/VIrage.ini"),
            "got: {missing_ini_err}"
        );

        // Valid wrapped archive accepted when both archive and module SHA-256 match.
        let z_good = root.join("good.zip");
        let w = |rel: &str| format!("{PACKAGE_NAME}/{rel}");
        write_zip(
            &z_good,
            &[
                (&w("mods/VIrage.asi"), asi, None),
                (&w("mods/VIrage.ini"), b"ini", None),
                (&w("VIrage-App.exe"), b"app", None),
                (&w("mods/routes/city_60s.flight"), b"flight", None),
                (&w("mods/tracks/virage-reference.toml"), b"toml", None),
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
    fn pinned_sha256_constants_are_64_char_lowercase_hex() {
        for (name, val) in [("ZIP_SHA256", ZIP_SHA256), ("MODULE_SHA256", MODULE_SHA256)] {
            assert_eq!(val.len(), 64, "{name} must be 64 hex chars, got {}", val.len());
            assert!(
                val.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                "{name} must be lowercase ASCII hex: {val}"
            );
        }
        assert_eq!(
            MODULE_SHA256,
            "2580427766ef25a444a428f999bb4827416abc5f7e747dc63c3ab61119255116"
        );
    }

    #[test]
    fn quick_mode_env_and_series_run_01_discovery() {
        let root = make_temp_dir("quick-series");
        assert_eq!(VirageMode::Quick.route(), "routes/city_60s.flight");
        assert_eq!(VirageMode::Quick.preset("series-s"), "custom");
        assert_eq!(VirageMode::Quick.preset("series-x"), "custom");
        assert_eq!(VirageMode::Quick.runs_per_pass(), 1);
        assert_eq!(VirageMode::Quick.warmup_runs(), "1");
        assert_eq!(VirageMode::Quick.expected_passes(), 1);

        let cfg = create_session(
            &root,
            VirageMode::Quick,
            "series-s",
            root.join("mods/VIrage.asi"),
            MODULE_SHA256.to_owned(),
        )
        .unwrap();
        let bs = serde_json::json!({
            "schema": 1,
            "engine": "classic",
            "version": "0.9.0",
            "module_sha256": MODULE_SHA256,
            "loaded": true,
            "error": null
        });
        fs::write(cfg.session_dir.join("bench-state.json"), bs.to_string()).unwrap();

        // Noise files (verifier.log, .toml, .csv, error files) are ignored.
        fs::write(cfg.series_dir.join("verifier.log"), "noise").unwrap();
        fs::write(cfg.series_dir.join("notes.toml"), "noise = true").unwrap();
        fs::write(cfg.series_dir.join("legacy.csv"), "frame_ms\n16.6\n").unwrap();
        fs::write(cfg.series_dir.join("error.txt"), "noise").unwrap();
        let s0 = record_session_exit(&cfg.session_dir, Some(0), false, None);
        assert_eq!(s0.observed_passes, 0);
        assert!(!s0.completed);
        assert_eq!(s0.status, VirageRunStatus::Incomplete);

        // Single run_01.json completes Quick, but stays unvalidated until verifier_passed == true.
        fs::write(cfg.series_dir.join("run_01.json"), r#"{"valid": true}"#).unwrap();
        let det = inspect_session_detailed(&cfg.session_dir);
        assert_eq!(det.summary.observed_passes, 1);
        assert_eq!(det.summary.expected_runs, 1);
        assert_eq!(det.summary.warmup_runs, 1);
        assert_eq!(det.summary.preset, "custom");
        assert_eq!(det.pass_dirs, vec![cfg.series_dir.clone()]);
        assert!(det.summary.completed);
        assert!(!det.summary.validated);
        assert_eq!(det.summary.status, VirageRunStatus::Completed);

        // Extra run_02.json in Quick mode is rejected.
        fs::write(cfg.series_dir.join("run_02.json"), r#"{"valid": true}"#).unwrap();
        let extra = inspect_session(&cfg.session_dir);
        assert!(!extra.completed);
        assert!(!extra.validated);
        assert_eq!(extra.status, VirageRunStatus::Error);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn inspect_session_never_treats_exit_zero_alone_as_completed() {
        let root = make_temp_dir("session-inspect");
        assert_eq!(VirageMode::PortWatchReference.route(), "tracks/virage-reference.toml");
        assert_eq!(VirageMode::PortWatchReference.preset("series-s"), "portwatch-series-s");
        assert_eq!(VirageMode::PortWatchReference.preset("series-x"), "portwatch-series-x");
        assert_eq!(VirageMode::PortWatchReference.runs_per_pass(), 1);
        assert_eq!(VirageMode::PortWatchReference.warmup_runs(), "1");
        assert_eq!(VirageMode::PortWatchReference.expected_passes(), 7);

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

        // Loaded bench-state.json + ignored top-level noise + empty pass subdir + only 2/7 passes.
        let bs = serde_json::json!({
            "schema": 1,
            "engine": "classic",
            "version": "0.9.0",
            "module_sha256": MODULE_SHA256,
            "loaded": true,
            "error": null
        });
        fs::write(cfg.session_dir.join("bench-state.json"), bs.to_string()).unwrap();
        fs::write(cfg.series_dir.join("verifier.log"), "noise").unwrap();
        fs::write(
            cfg.series_dir.join("summary.json"),
            r#"{"completed_runs": 7, "verifier_passed": true}"#,
        )
        .unwrap();
        fs::write(cfg.series_dir.join("pass-1.csv"), "frame_ms\n16.6\n").unwrap();
        fs::create_dir_all(cfg.series_dir.join("pass_00_empty")).unwrap();

        let pass_names = [
            "pass_01_city",
            "pass_02_coast",
            "pass_03_bridge",
            "pass_04_night",
            "pass_05_harbor",
            "pass_06_highway",
            "pass_07_downtown",
        ];
        for name in &pass_names[..2] {
            let p = cfg.series_dir.join(name);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("run_01.json"), r#"{"valid": true}"#).unwrap();
        }
        let s2 = inspect_session(&cfg.session_dir);
        assert!(!s2.completed);
        assert!(!s2.validated);
        assert_eq!(s2.observed_passes, 2);
        assert_eq!(s2.expected_runs, 7);
        assert_eq!(s2.status, VirageRunStatus::Incomplete);

        // 7/7 pass_*/run_01.json with valid=true -> completed, but NOT validated until verifier passes.
        for name in &pass_names[2..] {
            let p = cfg.series_dir.join(name);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("run_01.json"), r#"{"valid": true}"#).unwrap();
        }
        let det3 = inspect_session_detailed(&cfg.session_dir);
        assert!(det3.summary.completed);
        assert!(!det3.summary.validated);
        assert_eq!(det3.summary.observed_passes, 7);
        assert_eq!(det3.pass_dirs.len(), 7);
        assert_eq!(
            det3.pass_dirs[0].file_name().and_then(|s| s.to_str()),
            Some("pass_01_city")
        );
        assert_eq!(
            det3.pass_dirs[6].file_name().and_then(|s| s.to_str()),
            Some("pass_07_downtown")
        );
        assert_eq!(det3.summary.status, VirageRunStatus::Completed);

        // Persisted verifier_passed=true survives session reload via list_sessions/inspect_session.
        let s_ok = record_verifier_result(&cfg.session_dir, true, None);
        assert!(s_ok.completed);
        assert!(s_ok.validated);
        assert_eq!(s_ok.status, VirageRunStatus::Completed);
        let reloaded = list_sessions(&root);
        assert_eq!(reloaded.len(), 1);
        assert!(reloaded[0].completed);
        assert!(reloaded[0].validated);
        assert_eq!(reloaded[0].status, VirageRunStatus::Completed);

        // verifier_passed=false blocks completed/validated and surfaces Error.
        let s_vfail = record_verifier_result(&cfg.session_dir, false, Some("[FAIL] drift too high"));
        assert!(!s_vfail.completed);
        assert!(!s_vfail.validated);
        assert_eq!(s_vfail.status, VirageRunStatus::Error);
        assert_eq!(s_vfail.error.as_deref(), Some("[FAIL] drift too high"));

        // Non-zero exit code blocks completed/validated even if verifier_passed=true and 7/7 passes valid.
        let _ = record_session_exit(&cfg.session_dir, Some(1), false, None);
        let s_nz = record_verifier_result(&cfg.session_dir, true, None);
        assert!(!s_nz.completed);
        assert!(!s_nz.validated);
        assert_eq!(s_nz.status, VirageRunStatus::Error);

        // Explicit valid=false or verifier_passed=false in any run_01.json prevents completed/validated.
        let _ = record_session_exit(&cfg.session_dir, Some(0), false, None);
        let _ = record_verifier_result(&cfg.session_dir, true, None);
        fs::write(
            cfg.series_dir.join("pass_04_night").join("run_01.json"),
            r#"{"valid": false}"#,
        )
        .unwrap();
        let s_bad_valid = inspect_session(&cfg.session_dir);
        assert!(!s_bad_valid.completed);
        assert!(!s_bad_valid.validated);
        assert_eq!(s_bad_valid.status, VirageRunStatus::Error);

        fs::write(
            cfg.series_dir.join("pass_04_night").join("run_01.json"),
            r#"{"valid": true, "verifier_passed": false}"#,
        )
        .unwrap();
        let s_bad_vp = inspect_session(&cfg.session_dir);
        assert!(!s_bad_vp.completed);
        assert!(!s_bad_vp.validated);
        assert_eq!(s_bad_vp.status, VirageRunStatus::Error);

        // finalize_session_exit skips verifier on non-zero exit (verifier_passed stays None).
        let s_fin_nz = finalize_session_exit(&root, &cfg.session_dir, Some(2), false, None);
        assert_eq!(s_fin_nz.status, VirageRunStatus::Error);
        assert!(!s_fin_nz.completed);
        assert!(!s_fin_nz.validated);
        let meta_after: SessionMeta = serde_json::from_str(
            &fs::read_to_string(cfg.session_dir.join("session-meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta_after.verifier_passed, None);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn verifier_invocation_captures_fail_line_handles_large_output_and_enforces_timeout() {
        let root = make_temp_dir("verify-proc");
        let log_path = root.join("verifier.log");

        // 1. Non-zero exit with >200-char [FAIL] line is capped cleanly to 200 chars.
        let long_fail = format!("[FAIL] {}", "x".repeat(260));
        let mut fail_cmd = Command::new("cmd.exe");
        fail_cmd.args(["/c", &format!("echo {long_fail} & exit /b 3")]);
        let err = run_verify_invocation(fail_cmd, &log_path, "pass_01", Duration::from_secs(10))
            .unwrap_err();
        assert!(err.starts_with("[FAIL] "), "got: {err}");
        assert_eq!(err.chars().count(), 200);
        assert!(fs::read_to_string(&log_path).unwrap().contains("[FAIL]"));

        // 2. Output far exceeding the 64 KiB pipe buffer completes cleanly without deadlocking.
        let mut big_cmd = Command::new("cmd.exe");
        big_cmd.args([
            "/c",
            "for /l %i in (1,1,4000) do @echo 0123456789012345678901234567890123456789",
        ]);
        run_verify_invocation(big_cmd, &log_path, "pass_big", Duration::from_secs(15))
            .expect("large output must not deadlock");
        assert!(fs::metadata(&log_path).unwrap().len() > 128 * 1024);

        // 3. Hanging process is killed promptly at deadline.
        let mut hang_cmd = Command::new("powershell.exe");
        hang_cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 15"]);
        let t0 = Instant::now();
        let timeout_err =
            run_verify_invocation(hang_cmd, &log_path, "pass_hang", Duration::from_millis(500))
                .unwrap_err();
        assert!(timeout_err.contains("timed out"), "got: {timeout_err}");
        assert!(t0.elapsed() < Duration::from_secs(5));

        // 4. run_post_verify rejects empty pass_dirs and missing validator executable.
        let fake_pkg = VerifiedViragePackage {
            package_dir: root.clone(),
            module_path: root.join("mods/VIrage.asi"),
            module_sha256: MODULE_SHA256.to_owned(),
            validator_app_path: root.join("missing-VIrage-App.exe"),
        };
        assert!(run_post_verify(&fake_pkg, &root, &[]).is_err());
        assert!(run_post_verify(&fake_pkg, &root, &[root.clone()]).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
