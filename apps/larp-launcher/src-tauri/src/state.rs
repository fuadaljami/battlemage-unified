//! Persistent launcher state under `%LOCALAPPDATA%\larp-launcher\state.json`
//! with same-directory atomic writes (`tmp` + `sync_all` + atomic replace).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConfiguredPaths {
    pub game_dir: Option<String>,
    pub larp_exe: Option<String>,
    pub data_dir: Option<String>,
    pub cache_dir: Option<String>,
    pub presentmon_exe: Option<String>,
}

fn default_theme() -> String {
    "auto".to_owned()
}

fn default_font() -> String {
    "jakarta".to_owned()
}

fn default_ui_scale() -> f64 {
    1.0
}

fn default_locale() -> String {
    "auto".to_owned()
}

pub fn normalize_theme(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "dark" | "emerald" | "obsidian-emerald" | "" => "auto".to_owned(),
        "graphite" => "graphite".to_owned(),
        "daylight" => "daylight".to_owned(),
        "high-contrast" | "colorblind" => "high-contrast".to_owned(),
        _ => "auto".to_owned(),
    }
}

pub fn normalize_font(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "geist" => "geist".to_owned(),
        _ => "jakarta".to_owned(),
    }
}

pub fn clamp_ui_scale(scale: f64) -> f64 {
    if scale.is_finite() {
        scale.clamp(0.75, 1.75)
    } else {
        1.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UiPrefs {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_font")]
    pub font: String,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f64,
    #[serde(default = "default_locale")]
    pub locale: String,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            font: default_font(),
            ui_scale: default_ui_scale(),
            locale: default_locale(),
        }
    }
}

impl UiPrefs {
    pub fn normalize(&mut self) {
        self.theme = normalize_theme(&self.theme);
        self.font = normalize_font(&self.font);
        self.ui_scale = clamp_ui_scale(self.ui_scale);
        if self.locale.trim().is_empty() {
            self.locale = default_locale();
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LaunchPrefs {
    pub skip_to_iis: bool,
    pub console_override: Option<String>,
    pub stream_budget_override: Option<u64>,
    pub card_budget_override: Option<u64>,
    pub lite_rt: Option<bool>,
    #[serde(default)]
    pub dispatch_overlap: Option<String>,
    #[serde(default)]
    pub custom_env: BTreeMap<String, String>,
}

/// Launcher-managed path env vars that custom launch options may never hijack.
pub const CUSTOM_ENV_PATH_DENYLIST: &[&str] = &[
    "LARP_GAME_DIR",
    "LARP_DATA_DIR",
    "LARP_CACHE_DIR",
    "LARP_SHADER_REPLACE",
    "LARP_XESS_PATH",
    "LARP_FSR_PATH",
    "LARP_DLSS_PATH",
    "LARP_STREAMLINE_DIR",
];

/// Proven-bad Intel Arc / B580 trap env vars that are unconditionally blocked.
pub const CUSTOM_ENV_TRAP_DENYLIST: &[&str] = &[
    "LARP_UAV_ORDER",
    "LARP_BARRIER_NARROW",
    "LARP_OPT_BUFFER_BARRIERS",
    "LARP_FAST_LEGACY_MUL",
    "LARP_KEEP_GRAPHICS_PIPELINES",
    "LARP_INTEL_NO_BUF_CLAMP",
    "LARP_WAVE_NO_S32_CS",
];

/// Checks whether a custom env variable name matches `^LARP_[A-Z0-9_]+$`.
pub fn is_valid_custom_env_key(key: &str) -> bool {
    let Some(suffix) = key.strip_prefix("LARP_") else {
        return false;
    };
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Validates a single custom `LARP_*` environment variable entry.
/// Rejects malformed names, empty/control-char values, path hijacks, and proven-bad traps.
pub fn validate_custom_env_entry(key: &str, value: &str) -> Result<(String, String), String> {
    let k = key.trim();
    if k.contains('\0') || k.contains('\r') || k.contains('\n') {
        return Err("Custom env key cannot contain NUL or newline characters.".to_owned());
    }
    if !is_valid_custom_env_key(k) {
        return Err(format!(
            "Invalid env var '{k}': must match ^LARP_[A-Z0-9_]+$ (uppercase ASCII letters, digits, underscores)."
        ));
    }
    if value.contains('\0') || value.contains('\r') || value.contains('\n') {
        return Err(format!(
            "Invalid value for {k}: NUL, CR, and LF characters are not allowed."
        ));
    }
    let v = value.trim();
    if v.is_empty() {
        return Err(format!("Invalid value for {k}: value cannot be empty."));
    }
    if CUSTOM_ENV_PATH_DENYLIST.contains(&k) {
        return Err(format!(
            "{k} is managed by the launcher and cannot be overridden in Custom Launch Options."
        ));
    }
    if CUSTOM_ENV_TRAP_DENYLIST.contains(&k) {
        return Err(format!(
            "{k} is blocked because it causes proven stability or rendering regressions."
        ));
    }
    let lower_v = v.to_ascii_lowercase();
    if k == "LARP_RT"
        && matches!(
            lower_v.as_str(),
            "0" | "off" | "false" | "no" | "none" | "disabled"
        )
    {
        return Err(
            "LARP_RT=off/0/false is blocked (proven stability trap). Use the Lite RT toggle (LARP_RT=gi) instead."
                .to_owned(),
        );
    }
    if k == "LARP_NO_LIVE_QUADS" && lower_v == "all" {
        return Err(
            "LARP_NO_LIVE_QUADS=all is blocked because it causes proven Wave32/Xe2 rendering regressions."
                .to_owned(),
        );
    }
    Ok((k.to_owned(), v.to_owned()))
}

/// Validates a map of custom `LARP_*` env vars, returning the normalized map or the first error.
pub fn validate_custom_env_map(
    raw: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        let (nk, nv) = validate_custom_env_entry(k, v)?;
        out.insert(nk, nv);
    }
    Ok(out)
}

/// Parses newline-delimited `KEY=VALUE` lines (ignoring blank lines and `#`/`;` comments)
/// and validates every entry against the allow-regex and hard denylist.
pub fn parse_custom_env_lines(input: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!(
                "Line {}: expected KEY=VALUE format (e.g. LARP_SDL=0).",
                idx + 1
            ));
        };
        let (nk, nv) = validate_custom_env_entry(k, v)?;
        out.insert(nk, nv);
    }
    Ok(out)
}

/// Returns only valid/allowed entries from a persisted `custom_env` map (defense-in-depth at launch
/// time if `state.json` was hand-edited on disk).
pub fn filter_valid_custom_env(raw: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        if let Ok((nk, nv)) = validate_custom_env_entry(k, v) {
            out.insert(nk, nv);
        }
    }
    out
}

/// Returns a privacy-sanitized copy of `env` safe for `incident.json` and `effective-env.txt`.
pub fn sanitize_custom_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .map(|(k, v)| (k.clone(), crate::doctor::sanitize_privacy(v)))
        .collect()
}

/// Normalizes a user-supplied `dispatch_overlap` preference into `"off"`, `"skinning"`, or `"all"`.
/// Returns `None` for unset or unrecognized values so callers can fall back to the hardware default.
pub fn normalize_dispatch_overlap(pref: Option<&str>) -> Option<&'static str> {
    match pref.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("off") => Some("off"),
        Some("skinning") => Some("skinning"),
        Some("all") => Some("all"),
        _ => None,
    }
}

/// Intel Arc GPUs (`vendor_id == 0x8086`: Battlemage, Alchemist, Lunar Lake/UMA) default to
/// `"skinning"` for `LARP_DISPATCH_OVERLAP`; non-Intel GPUs always default to `"off"`.
pub fn default_dispatch_overlap_for_hardware(vendor_id: u32) -> &'static str {
    if vendor_id == 0x8086 {
        "skinning"
    } else {
        "off"
    }
}

/// Resolves the effective compute dispatch overlap mode (`"off"`, `"skinning"`, or `"all"`).
/// Non-Intel GPUs (`vendor_id != 0x8086`) ALWAYS return `"off"`.
pub fn effective_dispatch_overlap(pref: Option<&str>, vendor_id: u32) -> &'static str {
    if vendor_id != 0x8086 {
        return "off";
    }
    normalize_dispatch_overlap(pref).unwrap_or_else(|| default_dispatch_overlap_for_hardware(vendor_id))
}

/// Discrete 8 GB Intel Arc Alchemist (`Xe-HPG`, `0x56xx`, `<= 9216 MiB` VRAM, non-UMA)
/// defaults to Lite RT (`LARP_RT=gi`) when `LaunchPrefs::lite_rt` is unset (`None`).
/// Battlemage (B580/B570), Lunar Lake (UMA), A770 16 GB, NVIDIA, and AMD default to Full RT.
pub fn default_lite_rt_for_hardware(
    vendor_id: u32,
    device_id: u32,
    vram_mb: u64,
    is_uma: bool,
) -> bool {
    let is_alchemist = vendor_id == 0x8086 && (device_id & 0xff00) == 0x5600;
    is_alchemist && !is_uma && vram_mb > 0 && vram_mb <= 9216
}

/// Resolves whether Lite RT (`LARP_RT=gi`) is enabled for a launch given user preference and GPU.
pub fn effective_lite_rt(
    pref: Option<bool>,
    vendor_id: u32,
    device_id: u32,
    vram_mb: u64,
    is_uma: bool,
) -> bool {
    pref.unwrap_or_else(|| default_lite_rt_for_hardware(vendor_id, device_id, vram_mb, is_uma))
}

impl LaunchPrefs {
    /// Clears any stale console override when a preset explicitly writes a console profile.
    pub fn clear_console_override_for_preset(&mut self, preset_sets_console: bool) -> bool {
        if preset_sets_console && self.console_override.is_some() {
            self.console_override = None;
            return true;
        }
        false
    }

    /// Clears both hidden budget CLI overrides (`stream_budget_override` and `card_budget_override`).
    /// Returns `true` if either override was previously set.
    pub fn clear_budget_overrides(&mut self) -> bool {
        let cleared_stream = self.stream_budget_override.take().is_some();
        let cleared_card = self.card_budget_override.take().is_some();
        cleared_stream || cleared_card
    }

    /// Clears any CLI override whose corresponding INI key appears in `keys`
    /// (`"console"`, `"stream_budget"`, `"card_budget"`).
    /// Returns `true` if at least one override was cleared.
    pub fn clear_overrides_for_keys(&mut self, keys: &[&str]) -> bool {
        let mut changed = false;
        for &raw in keys {
            match raw.trim().to_ascii_lowercase().as_str() {
                "console" if self.console_override.take().is_some() => changed = true,
                "stream_budget" if self.stream_budget_override.take().is_some() => changed = true,
                "card_budget" if self.card_budget_override.take().is_some() => changed = true,
                _ => {}
            }
        }
        changed
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionTelemetry {
    pub launches: u64,
    pub total_play_secs: u64,
    pub last_played_epoch: Option<u64>,
    pub last_exit_code: Option<i32>,
    pub last_error: Option<String>,
    pub last_session_fps: Option<f64>,
}

pub const CURRENT_SCHEMA_VERSION: u32 = 3;

fn default_legacy_schema_version() -> u32 {
    0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LauncherState {
    #[serde(default = "default_legacy_schema_version")]
    pub schema_version: u32,
    pub paths: ConfiguredPaths,
    pub ui: UiPrefs,
    pub launch: LaunchPrefs,
    pub active_profile: String,
    pub telemetry: SessionTelemetry,
    pub first_run_completed: bool,
    pub setup_checklist_dismissed: bool,
    pub custom_hero_banner_path: Option<String>,
}

impl Default for LauncherState {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            paths: ConfiguredPaths::default(),
            ui: UiPrefs::default(),
            launch: LaunchPrefs::default(),
            active_profile: "default".to_owned(),
            telemetry: SessionTelemetry::default(),
            first_run_completed: false,
            setup_checklist_dismissed: false,
            custom_hero_banner_path: None,
        }
    }
}

/// Migration / startup hygiene: unconditionally clears hidden legacy
/// `stream_budget_override` and `card_budget_override` CLI overrides regardless of
/// `schema_version` (including `schema_version >= 3`, since v0.7.0 already wrote schema v3
/// and no UI exposes those fields) and bumps older schemas to `CURRENT_SCHEMA_VERSION`.
/// Keeps `console_override` and `skip_to_iis` intact.
pub fn migrate_legacy_state(state: &mut LauncherState, _is_uma: bool, _vram_mb: u64) -> bool {
    let cleared_budgets = state.launch.clear_budget_overrides();
    let bumped_schema = state.schema_version < CURRENT_SCHEMA_VERSION;
    if bumped_schema {
        state.schema_version = CURRENT_SCHEMA_VERSION;
    }
    cleared_budgets || bumped_schema
}

/// Returns `%LOCALAPPDATA%\larp-launcher` (falling back to temp dir only if env is absent).
pub fn launcher_data_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return PathBuf::from(local).join("larp-launcher");
    }
    if let Some(home) = std::env::var_os("USERPROFILE")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join("AppData")
            .join("Local")
            .join("larp-launcher");
    }
    std::env::temp_dir().join("larp-launcher")
}

pub fn state_file_path(base_dir: &Path) -> PathBuf {
    base_dir.join("state.json")
}

pub fn load_state(base_dir: &Path) -> (LauncherState, Option<String>) {
    let path = state_file_path(base_dir);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (LauncherState::default(), None);
        }
        Err(e) => {
            return (
                LauncherState::default(),
                Some(format!("Could not read {}: {e}", path.display())),
            );
        }
    };
    match serde_json::from_slice::<LauncherState>(&bytes) {
        Ok(mut state) => {
            state.ui.normalize();
            if state.active_profile.trim().is_empty() {
                state.active_profile = "default".to_owned();
            }
            (state, None)
        }
        Err(e) => (
            LauncherState::default(),
            Some(format!("Corrupt state.json reset to defaults: {e}")),
        ),
    }
}

pub fn save_state(base_dir: &Path, state: &LauncherState) -> Result<(), String> {
    let mut normalized = state.clone();
    normalized.ui.normalize();
    if normalized.active_profile.trim().is_empty() {
        normalized.active_profile = "default".to_owned();
    }
    let json = serde_json::to_vec_pretty(&normalized)
        .map_err(|e| format!("Failed to serialize launcher state: {e}"))?;
    atomic_write(&state_file_path(base_dir), &json)
}

const REPLACE_RETRY_COUNT: usize = 20;
const REPLACE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

/// Windows Win32 sharing/lock violation raw OS error codes (`ERROR_SHARING_VIOLATION`,
/// `ERROR_LOCK_VIOLATION`) treated as transient alongside `PermissionDenied`.
const WIN32_ERROR_SHARING_VIOLATION: i32 = 32;
const WIN32_ERROR_LOCK_VIOLATION: i32 = 33;

/// Converts a Windows HRESULT (from `windows::core::Error::code().0`) into a
/// `std::io::Error`. Decodes `FACILITY_WIN32` (`7`) failure HRESULTs (such as
/// `0x80070005`, `0x80070020`, `0x80070021`) into their Win32 raw OS error codes
/// (`5`, `32`, `33`) so `std::io::ErrorKind::PermissionDenied` and sharing/lock
/// checks match, while retaining non-Win32 HRESULTs intact (L1).
fn hresult_to_io_error(hr: i32) -> std::io::Error {
    let bits = hr as u32;
    let is_failure = (bits & 0x8000_0000) != 0;
    let facility = (bits >> 16) & 0x1FFF;
    if is_failure && facility == 7 {
        std::io::Error::from_raw_os_error((bits & 0xFFFF) as i32)
    } else {
        std::io::Error::from_raw_os_error(hr)
    }
}

fn is_retryable_replace_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(
            err.raw_os_error(),
            Some(WIN32_ERROR_SHARING_VIOLATION | WIN32_ERROR_LOCK_VIOLATION)
        )
}

fn retry_replace_with<F, S>(mut replace: F, mut sleep: S) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
    S: FnMut(std::time::Duration),
{
    let mut retries = REPLACE_RETRY_COUNT;
    loop {
        match replace() {
            Ok(()) => return Ok(()),
            Err(e) if is_retryable_replace_error(&e) && retries > 0 => {
                retries -= 1;
                sleep(REPLACE_RETRY_DELAY);
            }
            Err(e) => return Err(e),
        }
    }
}

fn stage_temp_file(parent: &Path, target: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed writing temp file {}: {e}", tmp_path.display()));
    }
    Ok(tmp_path)
}

/// Atomically writes `bytes` to `target` using a same-directory temporary file,
/// `sync_all`, and atomic rename/replace with transient `PermissionDenied` retry
/// backoff (`20 x 25ms`) for AV scanners or concurrent readers/writers.
pub fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("Target path has no parent: {}", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;

    let tmp_path = stage_temp_file(parent, target, bytes)?;

    if let Err(e) = retry_replace_with(|| replace_file(&tmp_path, target), std::thread::sleep) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed replacing {} from {}: {e}",
            target.display(),
            tmp_path.display()
        ));
    }
    Ok(())
}

/// Non-destructive read-merge-write with transient `PermissionDenied` retry
/// backoff (`20 x 25ms`). On each attempt `build` re-reads and merges the latest
/// on-disk contents before staging + `sync_all` + atomic replace, preventing
/// concurrent F10/launcher saves from clobbering untouched keys.
pub fn atomic_write_merged(
    target: &Path,
    mut build: impl FnMut() -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("Target path has no parent: {}", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;

    let mut retries = REPLACE_RETRY_COUNT;
    loop {
        let bytes = build()?;
        let tmp_path = stage_temp_file(parent, target, &bytes)?;
        match replace_file(&tmp_path, target) {
            Ok(()) => return Ok(()),
            Err(e) if is_retryable_replace_error(&e) && retries > 0 => {
                let _ = fs::remove_file(&tmp_path);
                retries -= 1;
                std::thread::sleep(REPLACE_RETRY_DELAY);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "Failed replacing {} from {}: {e}",
                    target.display(),
                    tmp_path.display()
                ));
            }
        }
    }
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;

    let from_w: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_w: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from_w.as_ptr()),
            PCWSTR(to_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| hresult_to_io_error(e.code().0))
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "larp-launcher-state-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clear_console_override_for_preset_clears_only_when_preset_sets_console() {
        let mut prefs = LaunchPrefs {
            console_override: Some("series-x".to_owned()),
            ..LaunchPrefs::default()
        };
        assert!(!prefs.clear_console_override_for_preset(false));
        assert_eq!(prefs.console_override.as_deref(), Some("series-x"));

        assert!(prefs.clear_console_override_for_preset(true));
        assert!(prefs.console_override.is_none());
        assert!(!prefs.clear_console_override_for_preset(true));
    }

    #[test]
    fn atomic_state_round_trip() {
        let dir = temp_dir("rt");
        let mut st = LauncherState::default();
        st.paths.game_dir = Some(r"D:\Games\SampleTitle".to_owned());
        st.ui.theme = "graphite".to_owned();
        st.ui.font = "geist".to_owned();
        st.ui.ui_scale = 1.65;
        st.telemetry.launches = 3;
        st.first_run_completed = true;
        st.setup_checklist_dismissed = false;
        st.custom_hero_banner_path = Some(r"D:\Wallpapers\custom.png".to_owned());
        save_state(&dir, &st).expect("save succeeds");
        let (loaded, notice) = load_state(&dir);
        assert!(notice.is_none());
        assert_eq!(loaded, st);
        assert!(loaded.first_run_completed);
        assert_eq!(
            loaded.custom_hero_banner_path.as_deref(),
            Some(r"D:\Wallpapers\custom.png")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_ui_prefs_normalize_and_scale_clamps_to_175() {
        let dir = temp_dir("legacy");
        let legacy_json = r#"{
            "ui": {
                "theme": "obsidian-emerald",
                "uiScale": 2.2,
                "locale": "en"
            }
        }"#;
        atomic_write(&state_file_path(&dir), legacy_json.as_bytes()).unwrap();
        let (loaded, notice) = load_state(&dir);
        assert!(notice.is_none());
        assert_eq!(loaded.ui.theme, "auto");
        assert_eq!(loaded.ui.font, "jakarta");
        assert_eq!(loaded.ui.ui_scale, 1.75);
        assert_eq!(loaded.ui.locale, "en");

        let colorblind_json = r#"{ "ui": { "theme": "colorblind", "font": "unknown", "uiScale": 0.5 } }"#;
        atomic_write(&state_file_path(&dir), colorblind_json.as_bytes()).unwrap();
        let (loaded2, _) = load_state(&dir);
        assert_eq!(loaded2.ui.theme, "high-contrast");
        assert_eq!(loaded2.ui.font, "jakarta");
        assert_eq!(loaded2.ui.ui_scale, 0.75);

        assert_eq!(normalize_theme("dark"), "auto");
        assert_eq!(normalize_theme("emerald"), "auto");
        assert_eq!(normalize_theme("daylight"), "daylight");
        assert_eq!(normalize_font("geist"), "geist");
        assert_eq!(clamp_ui_scale(f64::NAN), 1.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_overrides_for_keys_and_clear_budget_overrides() {
        let mut prefs = LaunchPrefs {
            skip_to_iis: true,
            console_override: Some("series-x".to_owned()),
            stream_budget_override: Some(2048),
            card_budget_override: Some(4096),
            lite_rt: None,
            dispatch_overlap: None,
            custom_env: BTreeMap::new(),
        };

        assert!(!prefs.clear_overrides_for_keys(&["resolution", "upscaler"]));
        assert_eq!(prefs.console_override.as_deref(), Some("series-x"));
        assert_eq!(prefs.stream_budget_override, Some(2048));
        assert_eq!(prefs.card_budget_override, Some(4096));
        assert!(prefs.skip_to_iis);

        assert!(prefs.clear_overrides_for_keys(&["stream_budget"]));
        assert_eq!(prefs.stream_budget_override, None);
        assert_eq!(prefs.console_override.as_deref(), Some("series-x"));
        assert_eq!(prefs.card_budget_override, Some(4096));
        assert!(!prefs.clear_overrides_for_keys(&["stream_budget"]));

        assert!(prefs.clear_overrides_for_keys(&["console", "card_budget"]));
        assert_eq!(prefs.console_override, None);
        assert_eq!(prefs.card_budget_override, None);
        assert!(prefs.skip_to_iis);
        assert!(!prefs.clear_overrides_for_keys(&["console", "card_budget"]));

        let mut budgets = LaunchPrefs {
            skip_to_iis: true,
            console_override: Some("series-s".to_owned()),
            stream_budget_override: Some(3400),
            card_budget_override: Some(8192),
            lite_rt: None,
            dispatch_overlap: None,
            custom_env: BTreeMap::new(),
        };
        assert!(budgets.clear_budget_overrides());
        assert_eq!(budgets.stream_budget_override, None);
        assert_eq!(budgets.card_budget_override, None);
        assert_eq!(budgets.console_override.as_deref(), Some("series-s"));
        assert!(budgets.skip_to_iis);
        assert!(!budgets.clear_budget_overrides());
    }

    #[test]
    fn schema_migration_always_clears_hidden_budget_overrides_including_v3() {
        let dir = temp_dir("migrate-v3");
        let legacy_v0_json = r#"{
            "launch": {
                "skipToIis": true,
                "consoleOverride": "series-x",
                "streamBudgetOverride": 3400,
                "cardBudgetOverride": 6144
            }
        }"#;
        atomic_write(&state_file_path(&dir), legacy_v0_json.as_bytes()).unwrap();
        let (mut loaded, _) = load_state(&dir);
        assert_eq!(loaded.schema_version, 0);
        assert_eq!(loaded.launch.stream_budget_override, Some(3400));
        assert_eq!(loaded.launch.card_budget_override, Some(6144));

        // B580 (12 GiB discrete): clears both budget overrides, preserves console_override & skip_to_iis.
        assert!(migrate_legacy_state(&mut loaded, false, 12_288));
        assert_eq!(loaded.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(loaded.launch.stream_budget_override, None);
        assert_eq!(loaded.launch.card_budget_override, None);
        assert_eq!(loaded.launch.console_override.as_deref(), Some("series-x"));
        assert!(loaded.launch.skip_to_iis);
        // Clean v3 state is an idempotent no-op.
        assert!(!migrate_legacy_state(&mut loaded, false, 12_288));

        // Schema v3 states carrying hidden legacy budget overrides (e.g. from v0.7.0)
        // are ALSO unconditionally cleared.
        loaded.launch.stream_budget_override = Some(3072);
        loaded.launch.card_budget_override = Some(8192);
        assert!(migrate_legacy_state(&mut loaded, false, 12_288));
        assert_eq!(loaded.launch.stream_budget_override, None);
        assert_eq!(loaded.launch.card_budget_override, None);
        assert_eq!(loaded.launch.console_override.as_deref(), Some("series-x"));
        assert!(loaded.launch.skip_to_iis);

        // v0, v1, v2, and v3 states on B580 (12288 MB), B570 (10074 MB), 8 GB (8192 MB), and UMA (16384 MB)
        // all clear Some(2048), Some(3400), and card_budget_override unconditionally.
        let cases: &[(u32, bool, u64, u64, u64)] = &[
            (0, false, 12_288, 2048, 4096),
            (1, false, 10_074, 2048, 6144), // B570 10074 MB
            (2, false, 10_074, 2048, 6144), // B570 10074 MB already on v2
            (2, false, 12_288, 3400, 8192), // B580 on v2
            (3, false, 12_288, 3400, 8192), // B580 on v3 (v0.7.0 upgrade)
            (1, false, 8_192, 3400, 4096),  // 8 GB discrete
            (2, false, 8_192, 2048, 4096),  // 8 GB discrete on v2
            (0, true, 16_384, 3400, 4096),  // UMA
            (3, true, 16_384, 2048, 6144),  // UMA on v3
        ];
        for &(ver, is_uma, vram_mb, stream_mb, card_mb) in cases {
            let mut st = LauncherState {
                schema_version: ver,
                ..LauncherState::default()
            };
            st.launch.skip_to_iis = true;
            st.launch.console_override = Some("series-s".to_owned());
            st.launch.stream_budget_override = Some(stream_mb);
            st.launch.card_budget_override = Some(card_mb);

            assert!(
                migrate_legacy_state(&mut st, is_uma, vram_mb),
                "expected migration for v{ver} is_uma={is_uma} vram={vram_mb}"
            );
            assert_eq!(st.schema_version, CURRENT_SCHEMA_VERSION);
            assert_eq!(st.launch.stream_budget_override, None);
            assert_eq!(st.launch.card_budget_override, None);
            assert_eq!(st.launch.console_override.as_deref(), Some("series-s"));
            assert!(st.launch.skip_to_iis);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lite_rt_defaults_only_for_discrete_8gb_alchemist_and_preserves_legacy_state_json() {
        // Legacy state JSON without `liteRt` deserializes cleanly to `None` (no schema bump).
        let legacy: LaunchPrefs =
            serde_json::from_str(r#"{"skipToIis":true,"consoleOverride":"series-s"}"#).unwrap();
        assert_eq!(legacy.lite_rt, None);
        assert!(legacy.skip_to_iis);

        // Discrete 8 GB Intel Arc Alchemist (A580 / A750 / A770 8 GB) defaults to Lite RT.
        assert!(default_lite_rt_for_hardware(0x8086, 0x56a1, 8192, false));
        assert!(default_lite_rt_for_hardware(0x8086, 0x56a2, 8192, false));
        assert!(default_lite_rt_for_hardware(0x8086, 0x56a0, 9216, false));

        // A770 16 GB, B580 12 GB, B570 10 GB, Lunar Lake UMA, NVIDIA 8 GB, AMD 8 GB stay Full RT.
        assert!(!default_lite_rt_for_hardware(0x8086, 0x56a0, 16_384, false));
        assert!(!default_lite_rt_for_hardware(0x8086, 0xe20b, 12_288, false));
        assert!(!default_lite_rt_for_hardware(0x8086, 0xe20c, 10_240, false));
        assert!(!default_lite_rt_for_hardware(0x8086, 0x64a0, 128, true));
        assert!(!default_lite_rt_for_hardware(0x8086, 0x56a1, 8192, true));
        assert!(!default_lite_rt_for_hardware(0x10de, 0x2d05, 8192, false));
        assert!(!default_lite_rt_for_hardware(0x1002, 0x7480, 8192, false));

        // Explicit user overrides take precedence over hardware defaults.
        assert!(!effective_lite_rt(Some(false), 0x8086, 0x56a1, 8192, false));
        assert!(effective_lite_rt(Some(true), 0x8086, 0xe20b, 12_288, false));
        assert!(effective_lite_rt(None, 0x8086, 0x56a1, 8192, false));
        assert!(!effective_lite_rt(None, 0x8086, 0xe20b, 12_288, false));
    }

    #[test]
    fn dispatch_overlap_defaults_and_gates_to_intel_and_preserves_legacy_state_json() {
        // Legacy state JSON without `dispatchOverlap` deserializes cleanly to `None`.
        let legacy: LaunchPrefs =
            serde_json::from_str(r#"{"skipToIis":true,"consoleOverride":"series-x"}"#).unwrap();
        assert_eq!(legacy.dispatch_overlap, None);
        assert!(legacy.skip_to_iis);

        // Hardware defaults: Intel Arc = "skinning", NVIDIA/AMD/unknown = "off".
        assert_eq!(default_dispatch_overlap_for_hardware(0x8086), "skinning");
        assert_eq!(default_dispatch_overlap_for_hardware(0x10de), "off");
        assert_eq!(default_dispatch_overlap_for_hardware(0x1002), "off");
        assert_eq!(default_dispatch_overlap_for_hardware(0), "off");

        // Intel honors explicit values (case-insensitive, trimmed) and falls back on invalid/unset.
        assert_eq!(effective_dispatch_overlap(None, 0x8086), "skinning");
        assert_eq!(effective_dispatch_overlap(Some("off"), 0x8086), "off");
        assert_eq!(effective_dispatch_overlap(Some(" OFF "), 0x8086), "off");
        assert_eq!(effective_dispatch_overlap(Some("skinning"), 0x8086), "skinning");
        assert_eq!(effective_dispatch_overlap(Some(" Skinning "), 0x8086), "skinning");
        assert_eq!(effective_dispatch_overlap(Some("all"), 0x8086), "all");
        assert_eq!(effective_dispatch_overlap(Some("ALL"), 0x8086), "all");
        assert_eq!(effective_dispatch_overlap(Some("invalid"), 0x8086), "skinning");
        assert_eq!(effective_dispatch_overlap(Some(""), 0x8086), "skinning");

        // Non-Intel ALWAYS resolves to "off" even when pref is explicitly "all" or "skinning".
        for vendor_id in [0x10de_u32, 0x1002_u32, 0_u32] {
            assert_eq!(effective_dispatch_overlap(None, vendor_id), "off");
            assert_eq!(effective_dispatch_overlap(Some("off"), vendor_id), "off");
            assert_eq!(effective_dispatch_overlap(Some("skinning"), vendor_id), "off");
            assert_eq!(effective_dispatch_overlap(Some("all"), vendor_id), "off");
        }
    }

    #[test]
    fn custom_env_parser_validator_denylist_and_redaction() {
        // Valid entries accepted (including LARP_LIST_CUT for tester A/B like 512 on Alchemist).
        let parsed = parse_custom_env_lines(
            "# comment\n; comment\nLARP_SDL=0\nLARP_CONTROLS=mnk\nLARP_LIST_CUT=512\nLARP_RT=gi\n",
        )
        .expect("valid custom env lines must parse");
        assert_eq!(parsed.get("LARP_SDL").map(String::as_str), Some("0"));
        assert_eq!(parsed.get("LARP_CONTROLS").map(String::as_str), Some("mnk"));
        assert_eq!(parsed.get("LARP_LIST_CUT").map(String::as_str), Some("512"));
        assert_eq!(parsed.get("LARP_RT").map(String::as_str), Some("gi"));

        // Invalid names / empty / control chars rejected.
        for (k, v) in [
            ("PATH", "C:\\evil"),
            ("larp_sdl", "0"),
            ("LARP_", "1"),
            ("LARP_BAD-KEY", "1"),
            ("LARP_EMPTY", "   "),
            ("LARP_NUL", "a\0b"),
            ("LARP_CR", "a\rb"),
            ("LARP_LF", "a\nb"),
        ] {
            assert!(
                validate_custom_env_entry(k, v).is_err(),
                "expected ({k:?}, {v:?}) to be rejected"
            );
        }

        // All path hijacks rejected.
        for key in CUSTOM_ENV_PATH_DENYLIST {
            assert!(
                validate_custom_env_entry(key, r"C:\hijack").is_err(),
                "path hijack {key} must be rejected"
            );
        }

        // All proven-bad traps rejected.
        for (k, v) in [
            ("LARP_RT", "0"),
            ("LARP_RT", "off"),
            ("LARP_RT", "FALSE"),
            ("LARP_UAV_ORDER", "1"),
            ("LARP_BARRIER_NARROW", "1"),
            ("LARP_OPT_BUFFER_BARRIERS", "1"),
            ("LARP_NO_LIVE_QUADS", "all"),
            ("LARP_NO_LIVE_QUADS", "ALL"),
            ("LARP_FAST_LEGACY_MUL", "1"),
            ("LARP_KEEP_GRAPHICS_PIPELINES", "1"),
            ("LARP_INTEL_NO_BUF_CLAMP", "1"),
            ("LARP_WAVE_NO_S32_CS", "1"),
        ] {
            assert!(
                validate_custom_env_entry(k, v).is_err(),
                "proven-bad trap {k}={v} must be rejected"
            );
        }

        // Non-"all" LARP_NO_LIVE_QUADS is not blocked by the "all" rule.
        assert!(validate_custom_env_entry("LARP_NO_LIVE_QUADS", "none").is_ok());

        // Defense-in-depth filter drops tampered entries while keeping valid ones.
        let mut tampered = BTreeMap::new();
        tampered.insert("LARP_SDL".into(), "0".into());
        tampered.insert("LARP_UAV_ORDER".into(), "1".into());
        tampered.insert("LARP_GAME_DIR".into(), r"C:\evil".into());
        let filtered = filter_valid_custom_env(&tampered);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered.get("LARP_SDL").map(String::as_str), Some("0"));

        // Privacy sanitization redacts Windows user profile paths.
        let mut raw_priv = BTreeMap::new();
        raw_priv.insert(
            "LARP_TEST_NOTE".into(),
            r"C:\Users\PrivateUser\capture.log".into(),
        );
        let sanitized = sanitize_custom_env(&raw_priv);
        let val = sanitized.get("LARP_TEST_NOTE").unwrap();
        assert!(!val.contains("PrivateUser"), "username leaked: {val}");
        assert!(val.contains("<REDACTED>"), "expected redaction marker: {val}");
    }

    #[test]
    fn retry_replace_backs_off_only_on_permission_denied() {
        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        retry_replace_with(
            || {
                attempts += 1;
                if attempts <= 3 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "held by scanner",
                    ))
                } else {
                    Ok(())
                }
            },
            |d| sleeps.push(d),
        )
        .expect("should succeed after transient PermissionDenied");
        assert_eq!(attempts, 4);
        assert_eq!(sleeps, vec![REPLACE_RETRY_DELAY; 3]);

        // Non-PermissionDenied errors fail immediately without sleeping.
        let mut other_sleeps = 0usize;
        let err = retry_replace_with(
            || Err(std::io::Error::new(std::io::ErrorKind::NotFound, "gone")),
            |_| other_sleeps += 1,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(other_sleeps, 0);

        // Exhausting all 20 retries returns PermissionDenied.
        let mut exhausted = 0usize;
        let err = retry_replace_with(
            || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "stuck",
                ))
            },
            |_| exhausted += 1,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(exhausted, REPLACE_RETRY_COUNT);
    }

    #[test]
    fn hresult_conversion_decodes_facility_win32_and_classifies_retryable_errors() {
        // E_ACCESSDENIED (0x80070005) -> Win32 5 (PermissionDenied), retryable.
        let access_denied = hresult_to_io_error(0x8007_0005_u32 as i32);
        assert_eq!(access_denied.raw_os_error(), Some(5));
        #[cfg(windows)]
        assert_eq!(access_denied.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(is_retryable_replace_error(&access_denied));

        // ERROR_SHARING_VIOLATION (0x80070020) -> Win32 32, retryable.
        let sharing = hresult_to_io_error(0x8007_0020_u32 as i32);
        assert_eq!(sharing.raw_os_error(), Some(32));
        assert!(is_retryable_replace_error(&sharing));

        // ERROR_LOCK_VIOLATION (0x80070021) -> Win32 33, retryable.
        let lock = hresult_to_io_error(0x8007_0021_u32 as i32);
        assert_eq!(lock.raw_os_error(), Some(33));
        assert!(is_retryable_replace_error(&lock));

        // Non-Win32 HRESULT (E_FAIL = 0x80004005, facility 0) -> retained verbatim, not retryable.
        let e_fail = hresult_to_io_error(0x8000_4005_u32 as i32);
        assert_eq!(e_fail.raw_os_error(), Some(0x8000_4005_u32 as i32));
        assert!(!is_retryable_replace_error(&e_fail));
    }

    #[cfg(windows)]
    #[test]
    fn atomic_write_merged_retries_across_locked_windows_destination_and_preserves_concurrent_edit() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp_dir("locked-dest");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("settings.ini");
        fs::write(&target, "a=1\nb=1\n").unwrap();

        // Hold an exclusive handle (share_mode = 0) on `target` across the first replace attempt,
        // then synchronously write an unrelated key `b=2` and release at the start of attempt 2
        // so `atomic_write_merged` retries and re-merges deterministically without a thread TOCTOU.
        let mut held = Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&target)
                .unwrap(),
        );

        let mut attempts = 0usize;
        atomic_write_merged(&target, || {
            attempts += 1;
            if attempts == 2 {
                if let Some(mut f) = held.take() {
                    use std::io::{Seek, SeekFrom};
                    f.seek(SeekFrom::Start(0)).unwrap();
                    f.set_len(0).unwrap();
                    f.write_all(b"a=1\nb=2\n").unwrap();
                    f.sync_all().unwrap();
                    drop(f);
                }
            }
            // While exclusively held on Windows (attempt 1), read fails with sharing violation;
            // fallback to initial bytes, then once the lock releases on attempt 2 merge `a=9` onto `b=2`.
            let current = match fs::read_to_string(&target) {
                Ok(s) => s,
                Err(_) => "a=1\nb=1\n".to_owned(),
            };
            let b_val = current
                .lines()
                .find_map(|l| l.strip_prefix("b="))
                .unwrap_or("1");
            Ok(format!("a=9\nb={b_val}\n").into_bytes())
        })
        .expect("atomic_write_merged must retry and succeed once destination lock clears");

        assert_eq!(attempts, 2, "expected one retry while destination was locked, got {attempts}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "a=9\nb=2\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
