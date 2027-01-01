#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bench;
mod cpu_profile;
mod debug_vars;
mod dll_search;
mod doctor;
mod incidents;
mod report;
mod repair;
mod paths;
mod runner;
mod saves;
mod schema;
mod sdk;
mod settings_io;
mod state;
mod virage;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent, async_runtime};

use bench::{BenchProgressPayload, BenchReportDto, BenchRouteInfo};
use doctor::{
    CacheInfo, CleanCacheResult, CrashDiagnosis, DevModeResult, DoctorReport, HardwareInfo,
    NvProfileResult, OpenFolderKind, TesterReportInput,
};
use paths::{ResolvedPaths, SplashKind, resolve_paths, validate_data_dir, validate_larp_exe};
use runner::{
    EVENT_CLOSE_REQUESTED, GameRunner, GameStatusPayload, LaunchMode, PresentMonResult,
    RecommendResult, WarmProgressPayload,
};
use saves::{
    ImportSavesResult, PlayerProfileInfo, RestoreResult, SaveSlotInfo, SnapshotInfo,
    SnapshotVerifyResult, save_history_root,
};
use schema::SchemaBundle;
use sdk::{HashCache, SdkImportResult, SdkOfficialLink, SdkScanResult, SdkVendor};
use settings_io::{AllSettingsSnapshot, PresetDiffRow, PresetId, SettingsPatch};
use state::{ConfiguredPaths, LaunchPrefs, LauncherState, UiPrefs, launcher_data_dir, load_state, save_state};

type Reply<T> = Result<T, String>;

#[derive(Clone)]
struct AppState {
    data_dir: PathBuf,
    state: Arc<Mutex<LauncherState>>,
    settings_io: Arc<Mutex<()>>,
    hash_cache: HashCache,
    runner: GameRunner,
    force_quit: Arc<AtomicBool>,
    startup_notice: Option<String>,
}

impl AppState {
    fn snapshot_state(&self) -> LauncherState {
        self.state.lock().unwrap().clone()
    }

    fn resolved_paths(&self) -> ResolvedPaths {
        let st = self.snapshot_state();
        resolve_paths(&st.paths)
    }
}

async fn blocking<T, F>(f: F) -> Reply<T>
where
    T: Send + 'static,
    F: FnOnce() -> Reply<T> + Send + 'static,
{
    async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("Background task failed: {e}"))?
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BootstrapPayload {
    app_version: String,
    state: LauncherState,
    resolved_paths: ResolvedPaths,
    schema: &'static SchemaBundle,
    game_status: GameStatusPayload,
    active_env: BTreeMap<String, String>,
    effective_cpu_profile: cpu_profile::ResolvedCpuProfile,
    notice: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SavePathsResult {
    state: LauncherState,
    resolved_paths: ResolvedPaths,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum PathValidationKind {
    LarpExe,
    DataDir,
    GameDir,
    CacheDir,
    PresentmonExe,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PathValidationResult {
    ok: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportSettingsIniResult {
    warnings: Vec<String>,
    settings: AllSettingsSnapshot,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchProfileResult {
    active_profile: String,
    backup_snapshot_id: Option<String>,
    profiles: Vec<PlayerProfileInfo>,
    slots: Vec<SaveSlotInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportSavesResult {
    file_count: usize,
    total_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CloseRequestedPayload {
    running: bool,
    pid: Option<u32>,
    message: String,
}

fn collect_active_larp_env() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(k, v)| k.starts_with("LARP_") && !v.trim().is_empty())
        .collect()
}

#[cfg(windows)]
fn apply_dwm_chrome(window: &tauri::WebviewWindow, dark: bool, caption_rgb: Option<[u8; 3]>) {
    use std::ffi::c_void;

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_CAPTION_COLOR: u32 = 35;

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    let raw_hwnd = hwnd.0 as *mut c_void;
    let use_dark: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            raw_hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const use_dark).cast::<c_void>(),
            std::mem::size_of::<i32>() as u32,
        );
        if let Some([r, g, b]) = caption_rgb {
            let colorref: u32 = (r as u32) | ((g as u32) << 8) | ((b as u32) << 16);
            let _ = DwmSetWindowAttribute(
                raw_hwnd,
                DWMWA_CAPTION_COLOR,
                (&raw const colorref).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

#[cfg(not(windows))]
fn apply_dwm_chrome(_window: &tauri::WebviewWindow, _dark: bool, _caption_rgb: Option<[u8; 3]>) {}

fn startup_chrome_for_theme(theme: &str) -> (bool, [u8; 3]) {
    match theme {
        "daylight" => (false, [0xF8, 0xFA, 0xFC]),
        "high-contrast" => (true, [0x00, 0x00, 0x00]),
        _ => (true, [0x0B, 0x0D, 0x10]),
    }
}

#[tauri::command]
fn set_window_chrome(
    window: tauri::WebviewWindow,
    dark: bool,
    caption_rgb: Option<[u8; 3]>,
) -> Reply<()> {
    apply_dwm_chrome(&window, dark, caption_rgb);
    Ok(())
}

#[tauri::command]
async fn bootstrap(app: State<'_, AppState>) -> Reply<BootstrapPayload> {
    let st = app.inner().clone();
    blocking(move || {
        let state_val = st.snapshot_state();
        let resolved_paths = resolve_paths(&state_val.paths);
        let schema_bundle = schema::cached_schema_bundle()?;
        let game_status = st.runner.status();
        let active_env = collect_active_larp_env();
        let hw = doctor::detect_hardware();
        let filtered_custom =
            debug_vars::filter_valid_debug_vars(&state_val.launch.custom_env, Some(&hw));
        let effective_cpu_profile = cpu_profile::resolve_from_custom_env(&filtered_custom, &hw);
        Ok(BootstrapPayload {
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            state: state_val,
            resolved_paths,
            schema: schema_bundle,
            game_status,
            active_env,
            effective_cpu_profile,
            notice: st.startup_notice.clone(),
        })
    })
    .await
}

#[tauri::command]
fn get_state(app: State<'_, AppState>) -> LauncherState {
    app.snapshot_state()
}

fn same_title_data_dir(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => {
            #[cfg(windows)]
            {
                x.eq_ignore_ascii_case(y)
            }
            #[cfg(not(windows))]
            {
                x == y
            }
        }
        (None, None) => true,
        _ => false,
    }
}

#[tauri::command]
async fn save_paths(app: State<'_, AppState>, paths: ConfiguredPaths) -> Reply<SavePathsResult> {
    let st = app.inner().clone();
    blocking(move || {
        if let Some(exe) = paths.larp_exe.as_deref().filter(|s| !s.trim().is_empty()) {
            validate_larp_exe(Path::new(exe.trim()))?;
        }
        let preview_resolved = resolve_paths(&paths);
        if let Some(data) = paths.data_dir.as_deref().filter(|s| !s.trim().is_empty()) {
            let cache_p = preview_resolved.cache_dir.as_deref().map(Path::new);
            validate_data_dir(
                Path::new(data.trim()),
                preview_resolved.title_id.as_deref(),
                cache_p,
            )?;
        }

        let _io = st.settings_io.lock().unwrap();
        let updated = {
            let mut guard = st.state.lock().unwrap();
            let prev_title_data_dir = resolve_paths(&guard.paths).title_data_dir;
            guard.paths = paths;
            let next_title_data_dir = resolve_paths(&guard.paths).title_data_dir;
            if !same_title_data_dir(
                prev_title_data_dir.as_deref(),
                next_title_data_dir.as_deref(),
            ) {
                guard.active_profile = next_title_data_dir
                    .as_deref()
                    .and_then(|d| saves::read_active_profile(Path::new(d)))
                    .unwrap_or_else(|| "default".to_owned());
            }
            save_state(&st.data_dir, &guard)?;
            guard.clone()
        };
        drop(_io);
        let resolved_paths = resolve_paths(&updated.paths);
        Ok(SavePathsResult {
            state: updated,
            resolved_paths,
        })
    })
    .await
}

#[tauri::command]
async fn save_ui_prefs(app: State<'_, AppState>, mut ui: UiPrefs) -> Reply<LauncherState> {
    let st = app.inner().clone();
    blocking(move || {
        ui.normalize();
        let mut guard = st.state.lock().unwrap();
        guard.ui = ui;
        save_state(&st.data_dir, &guard)?;
        Ok(guard.clone())
    })
    .await
}

#[tauri::command]
async fn save_launch_prefs(app: State<'_, AppState>, mut launch: LaunchPrefs) -> Reply<LauncherState> {
    let st = app.inner().clone();
    blocking(move || {
        launch.dispatch_overlap =
            state::normalize_dispatch_overlap(launch.dispatch_overlap.as_deref())
                .map(str::to_owned);
        let hw = doctor::detect_hardware();
        launch.custom_env = debug_vars::validate_debug_vars_map(&launch.custom_env, Some(&hw))?;
        let mut guard = st.state.lock().unwrap();
        guard.launch = launch;
        save_state(&st.data_dir, &guard)?;
        Ok(guard.clone())
    })
    .await
}

#[tauri::command]
async fn reset_scoped(
    app: State<'_, AppState>,
    scope: debug_vars::ResetScope,
    confirmed: bool,
) -> Reply<debug_vars::ResetScopeResult> {
    let st = app.inner().clone();
    blocking(move || {
        if !confirmed {
            return Ok(debug_vars::ResetScopeResult {
                scope,
                applied: false,
                cancelled: true,
                message: "Reset cancelled; no settings were modified.".to_owned(),
            });
        }
        match scope {
            debug_vars::ResetScope::DebugVars | debug_vars::ResetScope::LaunchPrefs => {
                let mut guard = st.state.lock().unwrap();
                let res = debug_vars::apply_state_reset_scope(&mut guard.launch, scope, true);
                save_state(&st.data_dir, &guard)?;
                Ok(res)
            }
            debug_vars::ResetScope::GameSettings => {
                let _io = st.settings_io.lock().unwrap();
                let running = st.runner.is_busy();
                settings_io::ensure_write_unlocked(running)?;
                let resolved = st.resolved_paths();
                let hw = doctor::detect_hardware();
                let scan = sdk::sdk_scan(
                    resolved.larp_exe.as_deref().map(Path::new),
                    &st.hash_cache,
                );
                let patch = settings_io::compute_preset_patch(
                    PresetId::Recommended,
                    &hw,
                    scan.xess_sr_ready,
                    scan.xess_fg_ready,
                );
                let _ = settings_io::save_settings_patch(
                    resolved.settings_ini.as_deref().map(Path::new),
                    resolved.menu_style_ini.as_deref().map(Path::new),
                    resolved.controls_ini.as_deref().map(Path::new),
                    &patch,
                    running,
                )?;
                Ok(debug_vars::ResetScopeResult {
                    scope,
                    applied: true,
                    cancelled: false,
                    message: "Reset game settings to Recommended defaults (launcher launch preferences and debug vars kept)."
                        .to_owned(),
                })
            }
        }
    })
    .await
}

#[tauri::command]
async fn validate_path_input(
    app: State<'_, AppState>,
    kind: PathValidationKind,
    path: String,
) -> Reply<PathValidationResult> {
    let st = app.inner().clone();
    blocking(move || {
        let trimmed = path.trim();
        let res: Result<(), String> = match kind {
            PathValidationKind::LarpExe => validate_larp_exe(Path::new(trimmed)),
            PathValidationKind::DataDir => {
                let resolved = st.resolved_paths();
                validate_data_dir(
                    Path::new(trimmed),
                    resolved.title_id.as_deref(),
                    resolved.cache_dir.as_deref().map(Path::new),
                )
            }
            PathValidationKind::GameDir => paths::validate_game_dir(Path::new(trimmed)).map(|_| ()),
            PathValidationKind::CacheDir => {
                if trimmed.is_empty() {
                    Err("Cache folder cannot be empty.".to_owned())
                } else {
                    Ok(())
                }
            }
            PathValidationKind::PresentmonExe => {
                let p = Path::new(trimmed);
                if trimmed.is_empty() || p.is_file() {
                    Ok(())
                } else {
                    Err("PresentMon executable file not found.".to_owned())
                }
            }
        };
        Ok(match res {
            Ok(()) => PathValidationResult {
                ok: true,
                error: None,
            },
            Err(e) => PathValidationResult {
                ok: false,
                error: Some(e),
            },
        })
    })
    .await
}

#[tauri::command]
async fn read_splash(app: State<'_, AppState>, kind: SplashKind) -> Reply<Option<String>> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let Some(game_dir) = resolved.game_dir.as_deref() else {
            return Ok(None);
        };
        paths::read_splash_data_uri(Path::new(game_dir), kind)
    })
    .await
}

#[tauri::command]
async fn load_all_settings(app: State<'_, AppState>) -> Reply<AllSettingsSnapshot> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let resolved = st.resolved_paths();
        settings_io::load_all_settings(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
        )
    })
    .await
}

#[tauri::command]
async fn reload_all_settings(app: State<'_, AppState>) -> Reply<AllSettingsSnapshot> {
    load_all_settings(app).await
}

fn clear_launch_overrides_for_patch(
    data_dir: &Path,
    state: &Mutex<LauncherState>,
    patch: &SettingsPatch,
) -> Result<bool, String> {
    let keys: Vec<&str> = patch
        .settings
        .keys()
        .chain(patch.layer.keys())
        .chain(patch.menu.keys())
        .chain(patch.controls.keys())
        .map(String::as_str)
        .collect();
    if keys.is_empty() {
        return Ok(false);
    }
    let mut guard = state.lock().unwrap();
    if guard.launch.clear_overrides_for_keys(&keys) {
        save_state(data_dir, &guard)?;
        return Ok(true);
    }
    Ok(false)
}

fn clear_launch_overrides_for_preset(
    data_dir: &Path,
    state: &Mutex<LauncherState>,
    patch_sets_console: bool,
) -> Result<bool, String> {
    let mut guard = state.lock().unwrap();
    let cleared_console = guard.launch.clear_console_override_for_preset(patch_sets_console);
    let cleared_budgets = guard.launch.clear_budget_overrides();
    if cleared_console || cleared_budgets {
        save_state(data_dir, &guard)?;
        return Ok(true);
    }
    Ok(false)
}

fn clear_launch_overrides_for_import(
    data_dir: &Path,
    state: &Mutex<LauncherState>,
) -> Result<bool, String> {
    let mut guard = state.lock().unwrap();
    if guard
        .launch
        .clear_overrides_for_keys(&["console", "stream_budget", "card_budget"])
    {
        save_state(data_dir, &guard)?;
        return Ok(true);
    }
    Ok(false)
}

#[tauri::command]
async fn save_settings_patch(
    app: State<'_, AppState>,
    patch: SettingsPatch,
) -> Reply<AllSettingsSnapshot> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let resolved = st.resolved_paths();
        let hard_locked = st.runner.is_hard_locked();
        settings_io::ensure_patch_write_unlocked(hard_locked)?;
        let running = st.runner.is_busy();
        let snapshot = settings_io::save_settings_patch(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
            &patch,
            running,
        )?;
        clear_launch_overrides_for_patch(&st.data_dir, &st.state, &patch)?;
        Ok(snapshot)
    })
    .await
}

#[tauri::command]
async fn apply_controls_profile(
    app: State<'_, AppState>,
    profile: String,
) -> Reply<AllSettingsSnapshot> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let resolved = st.resolved_paths();
        let running = st.runner.is_busy();
        let path = resolved
            .controls_ini
            .as_deref()
            .ok_or_else(|| "controls.ini path is not resolved.".to_owned())?;
        settings_io::apply_controls_profile(Path::new(path), &profile, running)?;
        settings_io::load_all_settings(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
        )
    })
    .await
}

#[tauri::command]
async fn preset_preview(app: State<'_, AppState>, preset_id: PresetId) -> Reply<Vec<PresetDiffRow>> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let resolved = st.resolved_paths();
        let current = settings_io::load_all_settings(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
        )?;
        let hw = doctor::detect_hardware();
        let scan = sdk::sdk_scan(resolved.larp_exe.as_deref().map(Path::new), &st.hash_cache);
        Ok(settings_io::preset_preview(
            preset_id,
            &current,
            &hw,
            scan.xess_sr_ready,
            scan.xess_fg_ready,
        ))
    })
    .await
}

#[tauri::command]
async fn apply_preset(app: State<'_, AppState>, preset_id: PresetId) -> Reply<AllSettingsSnapshot> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let resolved = st.resolved_paths();
        let running = st.runner.is_busy();
        settings_io::ensure_write_unlocked(running)?;
        let hw = doctor::detect_hardware();
        let scan = sdk::sdk_scan(resolved.larp_exe.as_deref().map(Path::new), &st.hash_cache);
        let patch = settings_io::compute_preset_patch(
            preset_id,
            &hw,
            scan.xess_sr_ready,
            scan.xess_fg_ready,
        );
        let patch_sets_console = patch.menu.contains_key("console");
        let snapshot = settings_io::save_settings_patch(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
            &patch,
            running,
        )?;
        clear_launch_overrides_for_preset(&st.data_dir, &st.state, patch_sets_console)?;
        Ok(snapshot)
    })
    .await
}

#[tauri::command]
async fn export_settings_ini(app: State<'_, AppState>, dest_path: String) -> Reply<()> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let resolved = st.resolved_paths();
        let src = resolved
            .settings_ini
            .as_deref()
            .ok_or_else(|| "settings.ini path is not resolved.".to_owned())?;
        settings_io::export_settings_ini(Path::new(src), Path::new(dest_path.trim()))
    })
    .await
}

#[tauri::command]
async fn import_settings_ini(
    app: State<'_, AppState>,
    source_path: String,
) -> Reply<ImportSettingsIniResult> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let resolved = st.resolved_paths();
        let running = st.runner.is_busy();
        let dst = resolved
            .settings_ini
            .as_deref()
            .ok_or_else(|| "settings.ini path is not resolved.".to_owned())?;
        let warnings =
            settings_io::import_settings_ini(Path::new(source_path.trim()), Path::new(dst), running)?;
        clear_launch_overrides_for_import(&st.data_dir, &st.state)?;
        let settings = settings_io::load_all_settings(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
        )?;
        Ok(ImportSettingsIniResult { warnings, settings })
    })
    .await
}

#[tauri::command]
async fn list_save_slots(app: State<'_, AppState>) -> Reply<Vec<SaveSlotInfo>> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let Some(saves_dir) = resolved.saves_dir.as_deref() else {
            return Ok(Vec::new());
        };
        Ok(saves::list_save_slots(Path::new(saves_dir)))
    })
    .await
}

#[tauri::command]
async fn list_profiles(app: State<'_, AppState>) -> Reply<Vec<PlayerProfileInfo>> {
    let st = app.inner().clone();
    blocking(move || {
        let active = st.snapshot_state().active_profile;
        let resolved = st.resolved_paths();
        let Some(tdir) = resolved.title_data_dir.as_deref() else {
            return Ok(Vec::new());
        };
        Ok(saves::list_profiles(Path::new(tdir), &active))
    })
    .await
}

#[tauri::command]
async fn create_profile(app: State<'_, AppState>, name: String) -> Reply<Vec<PlayerProfileInfo>> {
    let st = app.inner().clone();
    blocking(move || {
        let active = st.snapshot_state().active_profile;
        let resolved = st.resolved_paths();
        let tdir = resolved
            .title_data_dir
            .as_deref()
            .ok_or_else(|| "Title data directory is not resolved.".to_owned())?;
        saves::create_profile(Path::new(tdir), &name)?;
        Ok(saves::list_profiles(Path::new(tdir), &active))
    })
    .await
}

#[tauri::command]
async fn switch_profile(
    app: State<'_, AppState>,
    target_profile: String,
) -> Reply<SwitchProfileResult> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let running = st.runner.is_busy();
        let resolved = st.resolved_paths();
        let tdir = resolved
            .title_data_dir
            .as_deref()
            .ok_or_else(|| "Title data directory is not resolved.".to_owned())?;
        let tid = resolved
            .title_id
            .as_deref()
            .ok_or_else(|| "TitleId is not resolved from MicrosoftGame.config.".to_owned())?;
        let from_profile = st.snapshot_state().active_profile;
        let backup_id = saves::switch_profile(
            Path::new(tdir),
            &save_history_root(&st.data_dir),
            tid,
            &from_profile,
            &target_profile,
            running,
        )?;
        let clean_target = saves::validate_profile_name(&target_profile)?;
        {
            let mut guard = st.state.lock().unwrap();
            guard.active_profile = clean_target.clone();
            save_state(&st.data_dir, &guard)?;
        }
        let profiles = saves::list_profiles(Path::new(tdir), &clean_target);
        let slots = saves::list_save_slots(&Path::new(tdir).join("saves"));
        Ok(SwitchProfileResult {
            active_profile: clean_target,
            backup_snapshot_id: backup_id,
            profiles,
            slots,
        })
    })
    .await
}

#[tauri::command]
async fn list_snapshots(app: State<'_, AppState>) -> Reply<Vec<SnapshotInfo>> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let Some(tid) = resolved.title_id.as_deref() else {
            return Ok(Vec::new());
        };
        saves::list_snapshots(&save_history_root(&st.data_dir), tid)
    })
    .await
}

#[tauri::command]
async fn create_manual_snapshot(
    app: State<'_, AppState>,
    label: Option<String>,
) -> Reply<Option<SnapshotInfo>> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let saves_dir = resolved
            .saves_dir
            .as_deref()
            .ok_or_else(|| "Saves directory is not resolved.".to_owned())?;
        let tid = resolved
            .title_id
            .as_deref()
            .ok_or_else(|| "TitleId is not resolved.".to_owned())?;
        let trigger = label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("manual");
        saves::create_snapshot(
            Path::new(saves_dir),
            &save_history_root(&st.data_dir),
            tid,
            trigger,
        )
    })
    .await
}

#[tauri::command]
async fn verify_snapshot(
    app: State<'_, AppState>,
    snapshot_id: String,
) -> Reply<SnapshotVerifyResult> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let tid = resolved
            .title_id
            .as_deref()
            .ok_or_else(|| "TitleId is not resolved.".to_owned())?;
        saves::verify_snapshot(&save_history_root(&st.data_dir), tid, &snapshot_id)
    })
    .await
}

#[tauri::command]
async fn prune_old_auto_snapshots(app: State<'_, AppState>) -> Reply<usize> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let Some(tid) = resolved.title_id.as_deref() else {
            return Ok(0);
        };
        saves::prune_auto_snapshots(
            &save_history_root(&st.data_dir),
            tid,
            saves::AUTO_SNAPSHOT_KEEP_LIMIT,
        )
    })
    .await
}

#[tauri::command]
async fn restore_snapshot(app: State<'_, AppState>, snapshot_id: String) -> Reply<RestoreResult> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let running = st.runner.is_busy();
        let resolved = st.resolved_paths();
        let saves_dir = resolved
            .saves_dir
            .as_deref()
            .ok_or_else(|| "Saves directory is not resolved.".to_owned())?;
        let tid = resolved
            .title_id
            .as_deref()
            .ok_or_else(|| "TitleId is not resolved.".to_owned())?;
        saves::restore_snapshot(
            Path::new(saves_dir),
            &save_history_root(&st.data_dir),
            tid,
            &snapshot_id,
            running,
        )
    })
    .await
}

#[tauri::command]
async fn import_saves_zip(app: State<'_, AppState>, zip_path: String) -> Reply<ImportSavesResult> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let running = st.runner.is_busy();
        let resolved = st.resolved_paths();
        let saves_dir = resolved
            .saves_dir
            .as_deref()
            .ok_or_else(|| "Saves directory is not resolved.".to_owned())?;
        let tid = resolved
            .title_id
            .as_deref()
            .ok_or_else(|| "TitleId is not resolved.".to_owned())?;
        saves::import_saves_zip(
            Path::new(zip_path.trim()),
            Path::new(saves_dir),
            &save_history_root(&st.data_dir),
            tid,
            running,
        )
    })
    .await
}

#[tauri::command]
async fn import_saves_folder(
    app: State<'_, AppState>,
    source_dir: String,
) -> Reply<ImportSavesResult> {
    let st = app.inner().clone();
    blocking(move || {
        let _io = st.settings_io.lock().unwrap();
        let running = st.runner.is_busy();
        let resolved = st.resolved_paths();
        let saves_dir = resolved
            .saves_dir
            .as_deref()
            .ok_or_else(|| "Saves directory is not resolved.".to_owned())?;
        let tid = resolved
            .title_id
            .as_deref()
            .ok_or_else(|| "TitleId is not resolved.".to_owned())?;
        saves::import_saves_folder(
            Path::new(source_dir.trim()),
            Path::new(saves_dir),
            &save_history_root(&st.data_dir),
            tid,
            running,
        )
    })
    .await
}

#[tauri::command]
async fn export_saves_zip(app: State<'_, AppState>, dest_zip: String) -> Reply<ExportSavesResult> {
    let st = app.inner().clone();
    blocking(move || {
        settings_io::ensure_write_unlocked(st.runner.is_busy())?;
        let resolved = st.resolved_paths();
        let saves_dir = resolved
            .saves_dir
            .as_deref()
            .ok_or_else(|| "Saves directory is not resolved.".to_owned())?;
        let (file_count, total_bytes) =
            saves::export_saves_zip(Path::new(saves_dir), Path::new(dest_zip.trim()))?;
        Ok(ExportSavesResult {
            file_count,
            total_bytes,
        })
    })
    .await
}

#[tauri::command]
async fn hardware_info(app: State<'_, AppState>) -> Reply<HardwareInfo> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let agility_dir = doctor::resolve_agility_dir(resolved.larp_exe.as_deref().map(Path::new));
        Ok(doctor::detect_hardware_with_agility(agility_dir.as_deref()))
    })
    .await
}

#[tauri::command]
async fn doctor_run(app: State<'_, AppState>) -> Reply<DoctorReport> {
    let st = app.inner().clone();
    blocking(move || {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(doctor::run_doctor(&st.resolved_paths()));
        });
        rx.recv_timeout(std::time::Duration::from_secs(3))
            .map_err(|_| "System check timed out. Cache scan deferred.".to_owned())
    })
    .await
}

#[tauri::command]
async fn enable_dev_mode() -> Reply<DevModeResult> {
    blocking(|| Ok(doctor::enable_dev_mode())).await
}

#[tauri::command]
async fn fix_nv_profile(app: State<'_, AppState>, mb: u32) -> Reply<NvProfileResult> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let exe = resolved
            .larp_exe
            .as_deref()
            .ok_or_else(|| "larp.exe path is not configured.".to_owned())?;
        Ok(doctor::fix_nv_profile(
            Path::new(exe),
            mb,
            resolved.game_exe.as_deref().map(Path::new),
        ))
    })
    .await
}

fn resolve_launcher_pipelines_dir(
    st: &AppState,
    resolved: &ResolvedPaths,
    custom_env: &std::collections::BTreeMap<String, String>,
) -> Result<Option<PathBuf>, String> {
    let _io = st.settings_io.lock().unwrap();
    // Defense-in-depth: filter custom_env through the typed allowlist so managed path
    // overrides (including LARP_PIPELINE_CACHE_DIR) can never redirect cache cleanup/prune.
    let safe_custom = debug_vars::filter_valid_debug_vars(custom_env, None);
    doctor::resolve_child_pipelines_dir(
        resolved.cache_dir.as_deref().map(Path::new),
        resolved.larp_root.as_deref().map(Path::new),
        resolved.data_dir.as_deref().map(Path::new),
        resolved.settings_ini.as_deref().map(Path::new),
        &safe_custom,
    )
}

#[tauri::command]
async fn clean_legacy_settings(app: State<'_, AppState>) -> Reply<AllSettingsSnapshot> {
    let st = app.inner().clone();
    blocking(move || {
        if st.runner.is_hard_locked() {
            return Err(
                "Cannot modify settings while shader pre-compilation or benchmark is running."
                    .to_owned(),
            );
        }
        let resolved = st.resolved_paths();
        let agility_dir = doctor::resolve_agility_dir(resolved.larp_exe.as_deref().map(Path::new));
        let hw = doctor::detect_hardware_with_agility(agility_dir.as_deref());
        let _io = st.settings_io.lock().unwrap();
        let snap = settings_io::load_all_settings(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
        )?;
        let issues = settings_io::detect_legacy_settings_issues(&snap.settings, &snap.menu, &hw);
        if issues.is_empty() {
            return Ok(snap);
        }
        let patch = settings_io::build_legacy_settings_clean_patch(&issues);
        let updated = settings_io::save_settings_patch(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
            &patch,
            false,
        )?;
        clear_launch_overrides_for_patch(&st.data_dir, &st.state, &patch)?;
        Ok(updated)
    })
    .await
}

#[tauri::command]
async fn cache_info(app: State<'_, AppState>) -> Reply<CacheInfo> {
    let st = app.inner().clone();
    blocking(move || {
        let state_val = st.snapshot_state();
        let resolved = resolve_paths(&state_val.paths);
        let pipe_dir = resolve_launcher_pipelines_dir(&st, &resolved, &state_val.launch.custom_env)?;
        Ok(doctor::collect_cache_info_at(
            resolved.cache_dir.as_deref().map(Path::new),
            pipe_dir.as_deref(),
        ))
    })
    .await
}

#[tauri::command]
async fn clean_compiled_cache(app: State<'_, AppState>) -> Reply<CleanCacheResult> {
    let st = app.inner().clone();
    blocking(move || {
        if st.runner.is_busy() || st.runner.is_hard_locked() {
            return Err(
                "Cannot clean cache while the game, shader warm, or benchmark is running."
                    .to_owned(),
            );
        }
        let state_val = st.snapshot_state();
        let resolved = resolve_paths(&state_val.paths);
        let pipe_dir = resolve_launcher_pipelines_dir(&st, &resolved, &state_val.launch.custom_env)?;
        doctor::clean_compiled_cache_at(
            resolved.cache_dir.as_deref().map(Path::new),
            pipe_dir.as_deref(),
            resolved.game_dir.as_deref().map(Path::new),
        )
    })
    .await
}

#[tauri::command]
async fn prune_old_cache(app: State<'_, AppState>) -> Reply<CleanCacheResult> {
    let st = app.inner().clone();
    blocking(move || {
        if st.runner.is_busy() || st.runner.is_hard_locked() {
            return Err(
                "Cannot prune cache while the game, shader warm, or benchmark is running."
                    .to_owned(),
            );
        }
        let state_val = st.snapshot_state();
        let resolved = resolve_paths(&state_val.paths);
        let pipe_dir = resolve_launcher_pipelines_dir(&st, &resolved, &state_val.launch.custom_env)?;
        doctor::prune_old_cache_at(
            pipe_dir.as_deref(),
            resolved.game_dir.as_deref().map(Path::new),
            true,
        )
    })
    .await
}

#[tauri::command]
async fn open_folder(app: State<'_, AppState>, kind: OpenFolderKind) -> Reply<String> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let snapshots_dir = save_history_root(&st.data_dir);
        doctor::open_folder(kind, &resolved, &snapshots_dir)
    })
    .await
}

#[tauri::command]
async fn sdk_scan(app: State<'_, AppState>) -> Reply<SdkScanResult> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        Ok(sdk::sdk_scan(
            resolved.larp_exe.as_deref().map(Path::new),
            &st.hash_cache,
        ))
    })
    .await
}

#[tauri::command]
async fn sdk_import_folder(
    app: State<'_, AppState>,
    vendor: SdkVendor,
    source_dir: String,
) -> Reply<SdkImportResult> {
    let st = app.inner().clone();
    blocking(move || {
        settings_io::ensure_write_unlocked(st.runner.is_busy())?;
        let resolved = st.resolved_paths();
        let larp_exe = resolved
            .larp_exe
            .as_deref()
            .ok_or_else(|| "larp.exe path is not configured.".to_owned())?;
        sdk::sdk_import_folder(
            vendor,
            Path::new(source_dir.trim()),
            Path::new(larp_exe),
            resolved.game_dir.as_deref().map(Path::new),
        )
    })
    .await
}

#[tauri::command]
async fn sdk_open_official_page(vendor: SdkOfficialLink) -> Reply<String> {
    blocking(move || sdk::sdk_open_official_page(vendor)).await
}

#[tauri::command]
fn game_status(app: State<'_, AppState>) -> GameStatusPayload {
    app.runner.status()
}

#[tauri::command]
async fn start_game(
    app_handle: AppHandle,
    app: State<'_, AppState>,
    mode: LaunchMode,
) -> Reply<GameStatusPayload> {
    let st = app.inner().clone();
    blocking(move || {
        st.runner.start_game(
            app_handle,
            mode,
            st.data_dir.clone(),
            st.state.clone(),
            st.settings_io.clone(),
        )
    })
    .await
}

#[tauri::command]
async fn stop_game(app: State<'_, AppState>) -> Reply<bool> {
    let st = app.inner().clone();
    blocking(move || st.runner.stop_game()).await
}

#[tauri::command]
async fn start_warm(
    app_handle: AppHandle,
    app: State<'_, AppState>,
    shaders_only: Option<bool>,
    drawn_only: Option<bool>,
    jobs: Option<u32>,
) -> Reply<WarmProgressPayload> {
    let st = app.inner().clone();
    blocking(move || {
        let effective_jobs = jobs.filter(|&j| j > 0).or_else(|| {
            let hw = doctor::detect_hardware();
            Some(runner::recommended_warm_jobs(
                hw.total_ram_mb,
                hw.logical_cores.min(u32::MAX as usize) as u32,
            ))
        });
        st.runner.start_warm(
            app_handle,
            shaders_only,
            drawn_only,
            effective_jobs,
            st.state.clone(),
            st.settings_io.clone(),
        )
    })
    .await
}

#[tauri::command]
async fn stop_warm(app: State<'_, AppState>) -> Reply<bool> {
    let st = app.inner().clone();
    blocking(move || st.runner.stop_warm()).await
}

#[tauri::command]
async fn set_onboarding_state(
    app: State<'_, AppState>,
    first_run_completed: Option<bool>,
    setup_checklist_dismissed: Option<bool>,
) -> Reply<LauncherState> {
    let st = app.inner().clone();
    blocking(move || {
        let mut guard = st.state.lock().unwrap();
        if let Some(done) = first_run_completed {
            guard.first_run_completed = done;
        }
        if let Some(dismissed) = setup_checklist_dismissed {
            guard.setup_checklist_dismissed = dismissed;
        }
        save_state(&st.data_dir, &guard)?;
        Ok(guard.clone())
    })
    .await
}

const MAX_HERO_BANNER_BYTES: u64 = 8 * 1024 * 1024;

#[tauri::command]
async fn set_custom_hero_banner(
    app: State<'_, AppState>,
    path: Option<String>,
) -> Reply<LauncherState> {
    let st = app.inner().clone();
    blocking(move || {
        let cleaned = match path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => {
                // Validate file readability, regular file, format, and size before saving.
                let _ = paths::read_image_data_uri(Path::new(p), MAX_HERO_BANNER_BYTES)?;
                Some(p.to_owned())
            }
            None => None,
        };
        let mut guard = st.state.lock().unwrap();
        guard.custom_hero_banner_path = cleaned;
        save_state(&st.data_dir, &guard)?;
        Ok(guard.clone())
    })
    .await
}

#[tauri::command]
async fn read_custom_hero_banner(app: State<'_, AppState>) -> Reply<Option<String>> {
    let st = app.inner().clone();
    blocking(move || {
        let Some(p) = st.snapshot_state().custom_hero_banner_path else {
            return Ok(None);
        };
        let path = Path::new(&p);
        if !path.is_file() {
            return Ok(None);
        }
        paths::read_image_data_uri(path, MAX_HERO_BANNER_BYTES).map(Some)
    })
    .await
}

#[tauri::command]
async fn discover_bench_route(app: State<'_, AppState>) -> Reply<Option<BenchRouteInfo>> {
    let st = app.inner().clone();
    blocking(move || Ok(bench::discover_bench_route(&st.resolved_paths()))).await
}

#[tauri::command]
async fn validate_bench_route(route_path: String) -> Reply<BenchRouteInfo> {
    blocking(move || bench::validate_bench_route(Path::new(route_path.trim()))).await
}

#[tauri::command]
async fn list_bench_reports(app: State<'_, AppState>) -> Reply<Vec<BenchReportDto>> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let logs = resolved
            .logs_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| st.data_dir.join("logs"));
        Ok(bench::list_bench_reports(&logs))
    })
    .await
}

#[tauri::command]
async fn read_bench_report(app: State<'_, AppState>, report_path: String) -> Reply<BenchReportDto> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let logs = resolved
            .logs_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| st.data_dir.join("logs"));
        bench::read_bench_report_file(Path::new(report_path.trim()), Some(&logs))
    })
    .await
}

#[tauri::command]
async fn read_bench_screenshot(
    app: State<'_, AppState>,
    shots_dir: String,
    shot_file: String,
) -> Reply<String> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let logs = resolved
            .logs_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| st.data_dir.join("logs"));
        bench::read_bench_screenshot(&logs, shots_dir.trim(), shot_file.trim())
    })
    .await
}

#[tauri::command]
fn bench_status(app: State<'_, AppState>) -> BenchProgressPayload {
    app.runner.bench_status()
}

#[tauri::command]
async fn start_benchmark(
    app_handle: AppHandle,
    app: State<'_, AppState>,
    route_path: String,
    shots_enabled: bool,
) -> Reply<BenchProgressPayload> {
    let st = app.inner().clone();
    blocking(move || {
        st.runner.start_benchmark(
            app_handle,
            PathBuf::from(route_path.trim()),
            shots_enabled,
            st.data_dir.clone(),
            st.state.clone(),
            st.settings_io.clone(),
        )
    })
    .await
}

#[tauri::command]
async fn stop_benchmark(app: State<'_, AppState>) -> Reply<bool> {
    let st = app.inner().clone();
    blocking(move || st.runner.stop_benchmark()).await
}

#[tauri::command]
async fn virage_package_status(app: State<'_, AppState>) -> Reply<virage::ViragePackageStatus> {
    let st = app.inner().clone();
    blocking(move || Ok(virage::package_status(&st.data_dir))).await
}

#[tauri::command]
async fn virage_download_package(
    app_handle: AppHandle,
    app: State<'_, AppState>,
) -> Reply<virage::ViragePackageStatus> {
    let st = app.inner().clone();
    blocking(move || st.runner.download_virage_package(app_handle, st.data_dir.clone())).await
}

#[tauri::command]
fn virage_cancel_download(app: State<'_, AppState>) -> bool {
    app.runner.cancel_virage_download()
}

#[tauri::command]
fn virage_status(app: State<'_, AppState>) -> virage::VirageProgressPayload {
    app.runner.virage_status()
}

#[tauri::command]
async fn start_virage_benchmark(
    app_handle: AppHandle,
    app: State<'_, AppState>,
    mode: virage::VirageMode,
) -> Reply<virage::VirageProgressPayload> {
    let st = app.inner().clone();
    blocking(move || {
        st.runner.start_virage_benchmark(
            app_handle,
            mode,
            st.data_dir.clone(),
            st.state.clone(),
            st.settings_io.clone(),
        )
    })
    .await
}

#[tauri::command]
async fn stop_virage_benchmark(app: State<'_, AppState>) -> Reply<bool> {
    let st = app.inner().clone();
    blocking(move || st.runner.stop_virage_benchmark()).await
}

#[tauri::command]
async fn list_virage_sessions(
    app: State<'_, AppState>,
) -> Reply<Vec<virage::VirageSessionSummary>> {
    let st = app.inner().clone();
    blocking(move || Ok(virage::list_sessions(&st.data_dir))).await
}

#[tauri::command]
async fn open_virage_sessions_folder(app: State<'_, AppState>) -> Reply<String> {
    let st = app.inner().clone();
    blocking(move || {
        let dir = virage::sessions_root(&st.data_dir);
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed creating sessions folder {}: {e}", dir.display()))?;
        #[cfg(windows)]
        {
            std::process::Command::new("explorer.exe")
                .arg(&dir)
                .spawn()
                .map_err(|e| format!("Failed opening Explorer for {}: {e}", dir.display()))?;
        }
        Ok(dir.to_string_lossy().into_owned())
    })
    .await
}

#[tauri::command]
async fn force_quit_app(
    app_handle: AppHandle,
    app: State<'_, AppState>,
    stop_running_game: bool,
) -> Reply<()> {
    let st = app.inner().clone();
    if stop_running_game {
        blocking(move || {
            let _ = st.runner.stop_game();
            let _ = st.runner.stop_warm();
            st.force_quit.store(true, Ordering::Relaxed);
            Ok(())
        })
        .await?;
    } else {
        st.force_quit.store(true, Ordering::Relaxed);
    }
    app_handle.exit(0);
    Ok(())
}

#[tauri::command]
async fn start_presentmon_capture(app: State<'_, AppState>) -> Reply<PresentMonResult> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let pm = resolved
            .presentmon_exe
            .as_deref()
            .ok_or_else(|| "PresentMon path is not configured.".to_owned())?;
        let logs = resolved
            .logs_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| st.data_dir.join("logs"));
        runner::start_presentmon_capture(Path::new(pm), &logs)
    })
    .await
}

#[tauri::command]
async fn run_larp_recommend(app: State<'_, AppState>) -> Reply<RecommendResult> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        runner::run_larp_recommend(&resolved)
    })
    .await
}

fn assemble_tester_report(st: &AppState) -> (ResolvedPaths, String) {
    let state_val = st.snapshot_state();
    let resolved = resolve_paths(&state_val.paths);
    let doctor_report = doctor::run_doctor(&resolved);
    let settings = {
        let _io = st.settings_io.lock().unwrap();
        settings_io::load_all_settings(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
        )
        .unwrap_or_default()
    };
    let pipe_dir = resolve_launcher_pipelines_dir(st, &resolved, &state_val.launch.custom_env)
        .ok()
        .flatten();
    let cache = doctor::collect_cache_info_at(
        resolved.cache_dir.as_deref().map(Path::new),
        pipe_dir.as_deref(),
    );
    let scan = sdk::sdk_scan(resolved.larp_exe.as_deref().map(Path::new), &st.hash_cache);
    let report_md = doctor::build_tester_report(&TesterReportInput {
        app_version: env!("CARGO_PKG_VERSION"),
        larp_exe: resolved.larp_exe.as_deref().map(Path::new),
        doctor: &doctor_report,
        settings: &settings,
        launch: &state_val.launch,
        telemetry: &state_val.telemetry,
        cache: &cache,
        xess_sr_installed: scan.xess_sr_ready,
        xess_fg_installed: scan.xess_fg_ready,
    });
    (resolved, report_md)
}

#[tauri::command]
async fn build_tester_report(app: State<'_, AppState>) -> Reply<String> {
    let st = app.inner().clone();
    blocking(move || {
        let (_, report_md) = assemble_tester_report(&st);
        Ok(report_md)
    })
    .await
}

#[tauri::command]
async fn diagnose_last_crash(
    app: State<'_, AppState>,
    exit_code: Option<i32>,
) -> Reply<Option<CrashDiagnosis>> {
    let st = app.inner().clone();
    blocking(move || {
        let resolved = st.resolved_paths();
        let logs = resolved
            .logs_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| st.data_dir.join("logs"));
        let (started_epoch, pid) = match st.runner.last_run_meta() {
            Some((started, pid)) => (Some(started), Some(pid)),
            None => (st.snapshot_state().telemetry.last_played_epoch, None),
        };
        Ok(doctor::diagnose_last_crash(
            &resolved,
            &logs,
            exit_code,
            started_epoch,
            pid,
        ))
    })
    .await
}

fn main() {
    dll_search::restrict();
    tauri::Builder::default()
        // Register single-instance FIRST so duplicate launches focus the existing window.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let data_dir = launcher_data_dir();
            let _ = repair::prune(&data_dir);
            let webview_dir = data_dir.join("webview2");
            fs::create_dir_all(&webview_dir)?;

            let (mut loaded_state, startup_notice) = load_state(&data_dir);
            if loaded_state.schema_version < state::CURRENT_SCHEMA_VERSION
                || loaded_state.launch.stream_budget_override.is_some()
                || loaded_state.launch.card_budget_override.is_some()
            {
                let hw = doctor::detect_hardware();
                if state::migrate_legacy_state(&mut loaded_state, hw.is_uma, hw.vram_mb) {
                    let _ = save_state(&data_dir, &loaded_state);
                }
            }
            if !settings_io::detect_external_larp_process() {
                let resolved = resolve_paths(&loaded_state.paths);
                let logs_dir = resolved
                    .logs_dir
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| data_dir.join("logs"));
                if let Err(e) = incidents::finish(&data_dir, &logs_dir, &resolved, None) {
                    eprintln!("Startup incident recovery failed: {e}");
                    let _ = fs::remove_dir_all(logs_dir.join("incidents/active"));
                }
            }
            let startup_theme = loaded_state.ui.theme.clone();
            app.manage(AppState {
                data_dir,
                state: Arc::new(Mutex::new(loaded_state)),
                settings_io: Arc::new(Mutex::new(())),
                hash_cache: HashCache::default(),
                runner: GameRunner::default(),
                force_quit: Arc::new(AtomicBool::new(false)),
                startup_notice,
            });

            let win_cfg = &app.config().app.windows[0];
            let window = tauri::WebviewWindowBuilder::from_config(app, win_cfg)?
                .data_directory(webview_dir)
                .build()?;
            let (dark, rgb) = startup_chrome_for_theme(&startup_theme);
            apply_dwm_chrome(&window, dark, Some(rgb));
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                if !state.force_quit.load(Ordering::Relaxed) && state.runner.is_tracked_busy() {
                    api.prevent_close();
                    let status = state.runner.status();
                    let message = if state.runner.is_warm_running() {
                        "Shader pre-compilation is currently running. Stop it cleanly before quitting, or cancel."
                            .to_owned()
                    } else {
                        "larp.exe is currently running. Stop the game before quitting, or cancel."
                            .to_owned()
                    };
                    let _ = window.emit(
                        EVENT_CLOSE_REQUESTED,
                        CloseRequestedPayload {
                            running: true,
                            pid: status.pid,
                            message,
                        },
                    );
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            bootstrap,
            get_state,
            save_paths,
            save_ui_prefs,
            set_window_chrome,
            save_launch_prefs,
            reset_scoped,
            set_onboarding_state,
            set_custom_hero_banner,
            read_custom_hero_banner,
            validate_path_input,
            read_splash,
            load_all_settings,
            reload_all_settings,
            save_settings_patch,
            apply_controls_profile,
            preset_preview,
            apply_preset,
            export_settings_ini,
            import_settings_ini,
            list_save_slots,
            list_profiles,
            create_profile,
            switch_profile,
            list_snapshots,
            create_manual_snapshot,
            verify_snapshot,
            prune_old_auto_snapshots,
            restore_snapshot,
            import_saves_zip,
            import_saves_folder,
            export_saves_zip,
            hardware_info,
            doctor_run,
            clean_legacy_settings,
            enable_dev_mode,
            fix_nv_profile,
            cache_info,
            clean_compiled_cache,
            prune_old_cache,
            open_folder,
            sdk_scan,
            sdk_import_folder,
            sdk_open_official_page,
            game_status,
            start_game,
            stop_game,
            start_warm,
            stop_warm,
            discover_bench_route,
            validate_bench_route,
            list_bench_reports,
            read_bench_report,
            read_bench_screenshot,
            bench_status,
            start_benchmark,
            stop_benchmark,
            virage_package_status,
            virage_download_package,
            virage_cancel_download,
            virage_status,
            start_virage_benchmark,
            stop_virage_benchmark,
            list_virage_sessions,
            open_virage_sessions_folder,
            force_quit_app,
            start_presentmon_capture,
            run_larp_recommend,
            diagnose_last_crash,
            build_tester_report,
            report::copy_support_summary,
            report::clear_report_review,
            report::preview_report,
            report::save_report,
            repair::apply_repair,
        ])
        .run(tauri::generate_context!())
        .expect("Battlemage Unified failed to start");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_test_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "larp-launcher-main-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clear_launch_overrides_for_patch_clears_only_matching_keys_and_persists() {
        let dir = temp_test_dir("patch");
        let mut initial = LauncherState::default();
        initial.launch.skip_to_iis = true;
        initial.launch.console_override = Some("series-x".to_owned());
        initial.launch.stream_budget_override = Some(2048);
        initial.launch.card_budget_override = Some(4096);
        save_state(&dir, &initial).unwrap();
        let state = Mutex::new(initial);

        let mut unrelated = SettingsPatch::default();
        unrelated.settings.insert("upscaler".into(), "xess".into());
        assert!(!clear_launch_overrides_for_patch(&dir, &state, &unrelated).unwrap());
        let (reloaded, _) = load_state(&dir);
        assert_eq!(reloaded.launch.stream_budget_override, Some(2048));
        assert_eq!(reloaded.launch.card_budget_override, Some(4096));
        assert_eq!(reloaded.launch.console_override.as_deref(), Some("series-x"));

        let mut budget_patch = SettingsPatch::default();
        budget_patch.menu.insert("stream_budget".into(), String::new());
        assert!(clear_launch_overrides_for_patch(&dir, &state, &budget_patch).unwrap());
        let (reloaded, _) = load_state(&dir);
        assert_eq!(reloaded.launch.stream_budget_override, None);
        assert_eq!(reloaded.launch.card_budget_override, Some(4096));
        assert_eq!(reloaded.launch.console_override.as_deref(), Some("series-x"));
        assert!(reloaded.launch.skip_to_iis);

        let mut console_and_card = SettingsPatch::default();
        console_and_card.menu.insert("console".into(), "series-s".into());
        console_and_card.menu.insert("card_budget".into(), "8192".into());
        assert!(clear_launch_overrides_for_patch(&dir, &state, &console_and_card).unwrap());
        let (reloaded, _) = load_state(&dir);
        assert_eq!(reloaded.launch.console_override, None);
        assert_eq!(reloaded.launch.card_budget_override, None);
        assert!(reloaded.launch.skip_to_iis);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_launch_overrides_for_preset_clears_budgets_and_console_and_persists() {
        let dir = temp_test_dir("preset");
        let mut initial = LauncherState::default();
        initial.launch.skip_to_iis = true;
        initial.launch.console_override = Some("series-x".to_owned());
        initial.launch.stream_budget_override = Some(2048);
        initial.launch.card_budget_override = Some(6144);
        save_state(&dir, &initial).unwrap();
        let state = Mutex::new(initial);

        // Even if preset did not touch console, both budget overrides are cleared.
        assert!(clear_launch_overrides_for_preset(&dir, &state, false).unwrap());
        let (reloaded, _) = load_state(&dir);
        assert_eq!(reloaded.launch.stream_budget_override, None);
        assert_eq!(reloaded.launch.card_budget_override, None);
        assert_eq!(reloaded.launch.console_override.as_deref(), Some("series-x"));
        assert!(reloaded.launch.skip_to_iis);

        // Preset setting console clears console_override too.
        assert!(clear_launch_overrides_for_preset(&dir, &state, true).unwrap());
        let (reloaded, _) = load_state(&dir);
        assert_eq!(reloaded.launch.console_override, None);
        assert!(reloaded.launch.skip_to_iis);
        assert!(!clear_launch_overrides_for_preset(&dir, &state, true).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_launch_overrides_for_import_clears_all_override_flags_and_persists() {
        let dir = temp_test_dir("import");
        let mut initial = LauncherState::default();
        initial.launch.skip_to_iis = true;
        initial.launch.console_override = Some("series-x".to_owned());
        initial.launch.stream_budget_override = Some(2048);
        initial.launch.card_budget_override = Some(4096);
        save_state(&dir, &initial).unwrap();
        let state = Mutex::new(initial);

        assert!(clear_launch_overrides_for_import(&dir, &state).unwrap());
        let (reloaded, _) = load_state(&dir);
        assert_eq!(reloaded.launch.console_override, None);
        assert_eq!(reloaded.launch.stream_budget_override, None);
        assert_eq!(reloaded.launch.card_budget_override, None);
        assert!(reloaded.launch.skip_to_iis);
        assert!(!clear_launch_overrides_for_import(&dir, &state).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }
}
