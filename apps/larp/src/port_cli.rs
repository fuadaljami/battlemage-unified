//! VIrage #181 v1 `--port-info` and `--port-prepare` CLI support.
//!
//! Guarantees strict stdout purity (single-line UTF-8 JSON objects only;
//! all diagnostics go to stderr), zero filesystem writes on `--port-info`,
//! zero secrets/paths/usernames in JSON output, and VIrage exit codes
//! (`0` success/ready, `1` runtime failure/incomplete, `2` invalid/unsupported args).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use larp_gpu::pipeline::{
    PreparationState, PreparationStatus, WarmOptions, WarmProgress, WarmStage, WarmSummary,
    compute_preparation_state,
};
use larp_hle::settings::EffectiveSettings;

use crate::Console;

const PORT_NAME: &str = "battlemage-unified";
const SCHEMA_VERSION: u32 = 1;
/// Periodic stdout JSON heartbeat interval during `--port-prepare` (<= 5 s).
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(4);
/// Minimum physical RAM (MiB) treated as 32 GiB class (accounts for BIOS/iGPU reserve)
/// so `--port-prepare` defaults `--jobs` to all logical cores on 32 GiB+ hosts.
const FULL_CORES_RAM_MB: u64 = 31_744;

/// Non-secret metadata emitted by `--port-info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PortInfoPayload {
    pub version: String,
    pub commit: String,
    pub build_id: String,
    pub console: &'static str,
    pub settings: EffectiveSettings,
    pub preparation: PreparationStatus,
}

fn emit_stdout_json(line: &str) {
    larp_core::out::println_flushed!("{line}");
}

/// Resolves the port version string: compile-time build name when set (not `"dev"`),
/// else `CARGO_PKG_VERSION`.
pub(crate) fn port_version() -> &'static str {
    let build = crate::header::build_name();
    if build != "dev" && !build.is_empty() {
        build
    } else {
        env!("CARGO_PKG_VERSION")
    }
}

/// Computes a concise, non-path build identifier (`<build>@<commit>[-diag]`).
pub(crate) fn port_build_id(build: &str, commit: &str) -> String {
    let build = sanitize_token(build);
    let commit = sanitize_token(commit);
    if cfg!(feature = "diagnostics") {
        format!("{build}@{commit}-diag")
    } else {
        format!("{build}@{commit}")
    }
}

/// Strips/rejects any string that looks like a filesystem path, drive letter,
/// or contains path separators/control characters.
fn sanitize_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains(['\\', '/'])
        || trimmed.as_bytes().get(1) == Some(&b':')
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return "unknown".to_owned();
    }
    trimmed.to_owned()
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_preparation_obj(out: &mut String, prep: &PreparationStatus) {
    out.push_str("{\"state\":");
    push_json_str(out, prep.state.as_str());
    if let Some(v) = prep.shaders_total {
        let _ = write!(out, ",\"shaders_total\":{v}");
    }
    if let Some(v) = prep.shaders_ready {
        let _ = write!(out, ",\"shaders_ready\":{v}");
    }
    if let Some(v) = prep.pipelines_total {
        let _ = write!(out, ",\"pipelines_total\":{v}");
    }
    if let Some(v) = prep.pipelines_ready {
        let _ = write!(out, ",\"pipelines_ready\":{v}");
    }
    if let Some(v) = prep.pipelines_failed {
        let _ = write!(out, ",\"pipelines_failed\":{v}");
    }
    if let Some(v) = prep.pipelines_unsupported {
        let _ = write!(out, ",\"pipelines_unsupported\":{v}");
    }
    out.push('}');
}

/// Formats the single-line UTF-8 JSON object for `--port-info` (VIrage #181 v1).
pub(crate) fn format_port_info_json(payload: &PortInfoPayload) -> String {
    let version = sanitize_token(&payload.version);
    let commit = sanitize_token(&payload.commit);
    let build_id = sanitize_token(&payload.build_id);

    let mut out = String::with_capacity(384);
    let _ = write!(out, "{{\"schema_version\":{SCHEMA_VERSION},\"port\":");
    push_json_str(&mut out, PORT_NAME);
    out.push_str(",\"version\":");
    push_json_str(&mut out, &version);
    out.push_str(",\"commit\":");
    push_json_str(&mut out, &commit);

    out.push_str(",\"settings\":{\"console\":");
    push_json_str(&mut out, payload.console);
    out.push_str(",\"upscaler\":");
    push_json_str(&mut out, &sanitize_token(&payload.settings.upscaler));
    if let Some(mode) = payload.settings.upscaler_mode.as_deref() {
        out.push_str(",\"upscaler_mode\":");
        push_json_str(&mut out, &sanitize_token(mode));
    }
    let _ = write!(
        out,
        ",\"frame_generation\":{}",
        payload.settings.frame_generation
    );
    if let Some(mode) = payload.settings.frame_generation_mode.as_deref() {
        out.push_str(",\"frame_generation_mode\":");
        push_json_str(&mut out, &sanitize_token(mode));
    }
    if let Some(gen_name) = payload.settings.frame_generator.as_deref() {
        out.push_str(",\"frame_generator\":");
        push_json_str(&mut out, &sanitize_token(gen_name));
    }
    if let Some(fps) = payload.settings.frame_rate {
        let _ = write!(out, ",\"frame_rate\":{fps}");
    }
    if let Some(res) = payload.settings.resolution.as_deref() {
        out.push_str(",\"resolution\":");
        push_json_str(&mut out, &sanitize_token(res));
    }
    out.push_str(",\"display_mode\":");
    push_json_str(&mut out, &sanitize_token(&payload.settings.display_mode));
    if let Some(hdr) = payload.settings.hdr {
        let _ = write!(out, ",\"hdr\":{hdr}");
    }
    if let Some(sync) = payload.settings.sync_interval {
        let _ = write!(out, ",\"sync_interval\":{sync}");
    }
    out.push('}');

    out.push_str(",\"info\":{\"build_id\":");
    push_json_str(&mut out, &build_id);
    out.push('}');

    out.push_str(",\"preparation\":");
    push_preparation_obj(&mut out, &payload.preparation);
    out.push('}');
    out
}

/// Formats one single-line UTF-8 JSON progress/final object for `--port-prepare`.
pub(crate) fn format_port_prepare_json(prep: &PreparationStatus) -> String {
    let mut out = String::with_capacity(192);
    let _ = write!(out, "{{\"schema_version\":{SCHEMA_VERSION},\"preparation\":");
    push_preparation_obj(&mut out, prep);
    out.push('}');
    out
}

/// Resolves `settings.ini` strictly read-only: checks `exe.parent()/MicrosoftGame.config`
/// first when `exe` is supplied, else falls back to [`crate::warm::find_settings`].
pub(crate) fn resolve_settings_path(
    cfg: &larp_core::Config,
    exe: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(exe_path) = exe {
        let title_dir = exe_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(manifest) = std::fs::read_to_string(title_dir.join("MicrosoftGame.config")) {
            let title = larp_hle::runtime::Title::from_manifest(&manifest);
            if title.id != 0 {
                return Some(
                    cfg.data_dir
                        .join(format!("{:08X}", title.id))
                        .join("settings.ini"),
                );
            }
        }
    }
    crate::warm::find_settings(cfg)
}

/// Resolves effective console profile: `--console` > `settings::chosen_console` > `series-x`.
pub(crate) fn resolve_console_name(
    cli_console: Option<Console>,
    settings_path: Option<&Path>,
) -> &'static str {
    let effective = cli_console.unwrap_or_else(|| {
        let chosen = settings_path.and_then(larp_hle::settings::chosen_console);
        if chosen == Some(true) {
            Console::SeriesS
        } else {
            Console::SeriesX
        }
    });
    match effective {
        Console::SeriesS => "series-s",
        Console::SeriesX => "series-x",
    }
}

/// Executes `--port-info` strictly read-only (`<5s`, zero writes, exit `0`).
pub(crate) fn run_port_info(exe: Option<&Path>, cli_console: Option<Console>) -> ExitCode {
    larp_gpu::set_card_banner_to_stderr(true);
    let cfg = match larp_core::Config::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            larp_core::out::eprintln!("port-info: failed to resolve config: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    let settings_path = resolve_settings_path(&cfg, exe);
    let console = resolve_console_name(cli_console, settings_path.as_deref());
    let settings = larp_hle::settings::effective_snapshot(settings_path.as_deref());
    // Strictly read-only paths: never call `cfg.cache_subdir(...)` or `cache_dir_at(...)`.
    let pipelines_dir = crate::warm::resolve_pipelines_dir(&cfg, settings_path.as_deref());
    let shaders_dir = cfg.cache_dir.join("shaders");
    let preparation =
        larp_gpu::pipeline::inspect_preparation_in(&pipelines_dir, Some(&shaders_dir));

    let payload = PortInfoPayload {
        version: port_version().to_owned(),
        commit: crate::header::commit().to_owned(),
        build_id: port_build_id(crate::header::build_name(), crate::header::commit()),
        console,
        settings,
        preparation,
    };
    emit_stdout_json(&format_port_info_json(&payload));
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn total_phys_ram_mb() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: zeroed `MEMORYSTATUSEX` with `dwLength` set to its exact size.
    let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `mem` is valid for the duration of the call.
    if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
        mem.ullTotalPhys >> 20
    } else {
        0
    }
}

#[cfg(not(windows))]
fn total_phys_ram_mb() -> u64 {
    0
}

/// Computes the worker count for `--port-prepare`:
/// explicit `--jobs` if provided, else all logical cores on `>= 32 GiB` RAM hosts,
/// else `None` so `warm_offline` uses its RAM-safe curve.
pub(crate) fn default_prepare_jobs(
    explicit_jobs: Option<usize>,
    total_ram_mb: u64,
    logical_cores: usize,
) -> Option<usize> {
    if explicit_jobs.is_some() {
        return explicit_jobs;
    }
    if total_ram_mb >= FULL_CORES_RAM_MB {
        Some(logical_cores.max(1))
    } else {
        None
    }
}

/// Maps a final [`PreparationState`] to the VIrage #181 exit code (`0` iff `"ready"`, else `1`).
pub(crate) fn exit_code_for_preparation(state: PreparationState) -> ExitCode {
    if state == PreparationState::Ready {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Converts a completed [`WarmSummary`] into a final [`PreparationStatus`].
pub(crate) fn status_from_warm_summary(
    summary: WarmSummary,
    blobs_persisted: bool,
) -> PreparationStatus {
    if !summary.catalog_found {
        return PreparationStatus::empty();
    }
    let shaders_total = Some(summary.shaders_total);
    let shaders_ready = Some(summary.shaders_cached + summary.shaders_translated);
    let pipelines_total = Some(summary.pipelines_total);
    let pipelines_ready = if blobs_persisted {
        Some(summary.pipelines_cached + summary.pipelines_compiled)
    } else {
        Some(0)
    };
    let pipelines_failed = Some(summary.pipelines_failed);
    let pipelines_unsupported = Some(summary.pipelines_unsupported);

    let mut state = compute_preparation_state(
        true,
        shaders_total,
        shaders_ready,
        pipelines_total,
        pipelines_ready,
        pipelines_failed,
        pipelines_unsupported,
    );
    let incomplete = summary.cancelled
        || summary.pipelines_escaped
        || summary.shaders_failed > 0
        || !blobs_persisted
        || summary.shaders_done < summary.shaders_total
        || summary.pipelines_done < summary.pipelines_total;
    if incomplete && state == PreparationState::Ready {
        let any_activity = shaders_ready.is_some_and(|n| n > 0)
            || pipelines_ready.is_some_and(|n| n > 0)
            || summary.pipelines_failed > 0
            || summary.shaders_failed > 0;
        state = if any_activity {
            PreparationState::Partial
        } else {
            PreparationState::Empty
        };
    }

    PreparationStatus {
        state,
        shaders_total,
        shaders_ready,
        pipelines_total,
        pipelines_ready,
        pipelines_failed,
        pipelines_unsupported,
    }
}

#[derive(Default)]
struct PrepareProgressTracker {
    shaders_total: Option<usize>,
    shaders_ready: Option<usize>,
    shaders_failed: usize,
    pipelines_total: Option<usize>,
    pipelines_ready: Option<usize>,
    pipelines_failed: Option<usize>,
    last_emitted: Option<Instant>,
    stopped: bool,
}

impl PrepareProgressTracker {
    fn update(&mut self, progress: WarmProgress) {
        match progress.stage {
            WarmStage::Shaders => {
                self.shaders_total = Some(progress.total);
                self.shaders_ready = Some(progress.cached + progress.built);
                self.shaders_failed = progress.failed;
            }
            WarmStage::Pipelines => {
                self.pipelines_total = Some(progress.total);
                self.pipelines_ready = Some(progress.cached + progress.built);
                self.pipelines_failed = Some(progress.failed);
            }
        }
    }

    fn snapshot(&self) -> PreparationStatus {
        let any_failed = self.shaders_failed > 0 || self.pipelines_failed.is_some_and(|f| f > 0);
        let any_ready = self.shaders_ready.is_some_and(|r| r > 0)
            || self.pipelines_ready.is_some_and(|r| r > 0);
        // Never emit `"ready"` from an in-progress heartbeat; only the final
        // post-flush line can claim `"ready"`.
        let state = if any_ready || any_failed {
            PreparationState::Partial
        } else if self.shaders_total.is_some() || self.pipelines_total.is_some() {
            PreparationState::Empty
        } else {
            PreparationState::Unknown
        };
        PreparationStatus {
            state,
            shaders_total: self.shaders_total,
            shaders_ready: self.shaders_ready,
            pipelines_total: self.pipelines_total,
            pipelines_ready: self.pipelines_ready,
            pipelines_failed: self.pipelines_failed,
            pipelines_unsupported: None,
        }
    }
}

/// Runs `work` with a periodic heartbeat thread that emits single-line
/// `{"schema_version":1,"preparation":{...}}` JSON snapshots at least every
/// `heartbeat_interval`, then joins the heartbeat thread and emits one final
/// JSON line built from the completed [`WarmSummary`].
pub(crate) fn run_prepare_with_heartbeat<E, F>(
    heartbeat_interval: Duration,
    emit: &(impl Fn(&str) + Sync + Send),
    blobs_persisted_check: impl FnOnce() -> bool,
    work: F,
) -> (Result<PreparationStatus, String>, ExitCode)
where
    E: std::fmt::Display,
    F: FnOnce(&(dyn Fn(WarmProgress) + Sync)) -> Result<WarmSummary, E>,
{
    let shared = Arc::new((Mutex::new(PrepareProgressTracker::default()), Condvar::new()));
    let emit_lock = Mutex::new(());

    let emit_status = |status: &PreparationStatus| {
        let line = format_port_prepare_json(status);
        let _guard = emit_lock.lock().unwrap_or_else(|e| e.into_inner());
        emit(&line);
    };

    struct StopHeartbeat<'a> {
        shared: &'a (Mutex<PrepareProgressTracker>, Condvar),
    }

    impl Drop for StopHeartbeat<'_> {
        fn drop(&mut self) {
            let (lock, cvar) = self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            cvar.notify_all();
        }
    }

    let started_at = Instant::now();
    let result = std::thread::scope(|scope| {
        let hb_shared = Arc::clone(&shared);
        let hb_emit_lock = &emit_lock;
        let hb = std::thread::Builder::new()
            .name("larp-port-hb".into())
            .spawn_scoped(scope, move || {
                let (lock, cvar) = &*hb_shared;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !guard.stopped {
                    let anchor = guard.last_emitted.unwrap_or(started_at);
                    let wait_for = heartbeat_interval.saturating_sub(anchor.elapsed());
                    if wait_for.is_zero() {
                        let snap = guard.snapshot();
                        guard.last_emitted = Some(Instant::now());
                        drop(guard);
                        let line = format_port_prepare_json(&snap);
                        let _g = hb_emit_lock.lock().unwrap_or_else(|e| e.into_inner());
                        emit(&line);
                        guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    let (next_guard, _) = cvar
                        .wait_timeout(guard, wait_for)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
            });
        let stop_hb = StopHeartbeat { shared: &*shared };

        let on_progress = |progress: WarmProgress| {
            let (lock, _) = &*shared;
            let should_emit = {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.update(progress);
                let now = Instant::now();
                let due = guard
                    .last_emitted
                    .is_none_or(|last| now.saturating_duration_since(last) >= heartbeat_interval);
                if due {
                    guard.last_emitted = Some(now);
                    Some(guard.snapshot())
                } else {
                    None
                }
            };
            if let Some(snap) = should_emit {
                emit_status(&snap);
            }
        };

        let run_res = work(&on_progress);

        drop(stop_hb);
        if let Ok(handle) = hb {
            let _ = handle.join();
        }
        run_res
    });

    match result {
        Ok(summary) => {
            let persisted = summary.catalog_found && blobs_persisted_check();
            let final_status = status_from_warm_summary(summary, persisted);
            emit_status(&final_status);
            let code = exit_code_for_preparation(final_status.state);
            (Ok(final_status), code)
        }
        Err(err) => {
            let msg = err.to_string();
            let final_status = {
                let (lock, _) = &*shared;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut snap = guard.snapshot();
                if snap.state == PreparationState::Ready {
                    snap.state = PreparationState::Partial;
                }
                snap
            };
            emit_status(&final_status);
            (Err(msg), ExitCode::FAILURE)
        }
    }
}

/// Executes `--port-prepare`: full offline warm (`shaders_only: false, drawn_only: false`)
/// with periodic JSON heartbeats on stdout and VIrage #181 exit codes.
pub(crate) fn run_port_prepare(exe: Option<&Path>, explicit_jobs: Option<usize>) -> ExitCode {
    larp_gpu::set_card_banner_to_stderr(true);
    crate::warm::CANCELLED.store(false, Ordering::SeqCst);
    crate::warm::install_ctrl_handler();
    larp_hle::modules::placement::opt_out_ecoqos();

    let cfg = match larp_core::Config::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            larp_core::out::eprintln!("port-prepare: failed to resolve config: {err:#}");
            emit_stdout_json(&format_port_prepare_json(&PreparationStatus::unknown()));
            return ExitCode::FAILURE;
        }
    };
    let settings_path = resolve_settings_path(&cfg, exe);
    let pipelines_dir = crate::warm::resolve_pipelines_dir(&cfg, settings_path.as_deref());

    if !larp_gpu::pipeline::has_catalog(&pipelines_dir) {
        larp_core::out::eprintln!(
            "port-prepare: no shader/pipeline catalog found; run the title once to record shaders"
        );
        emit_stdout_json(&format_port_prepare_json(&PreparationStatus::empty()));
        return ExitCode::FAILURE;
    }

    let shaders_dir = match cfg.cache_subdir("shaders") {
        Ok(dir) => dir,
        Err(err) => {
            larp_core::out::eprintln!("port-prepare: failed to open shader cache: {err:#}");
            emit_stdout_json(&format_port_prepare_json(&PreparationStatus::unknown()));
            return ExitCode::FAILURE;
        }
    };
    let pipelines_dir = match larp_core::config::cache_dir_at(&pipelines_dir) {
        Ok(dir) => dir,
        Err(err) => {
            larp_core::out::eprintln!("port-prepare: failed to open pipeline cache: {err:#}");
            emit_stdout_json(&format_port_prepare_json(&PreparationStatus::unknown()));
            return ExitCode::FAILURE;
        }
    };

    larp_hle::modules::d3d12x::use_shader_cache(shaders_dir, pipelines_dir.clone());
    if let Err(err) = larp_hle::modules::d3d12x::shader_replace::open() {
        larp_core::out::eprintln!("port-prepare: failed to open shader replacements: {err}");
        emit_stdout_json(&format_port_prepare_json(&PreparationStatus::unknown()));
        return ExitCode::FAILURE;
    }

    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = default_prepare_jobs(explicit_jobs, total_phys_ram_mb(), cores);
    let options = WarmOptions {
        jobs,
        shaders_only: false,
        drawn_only: false,
    };

    let (res, code) = run_prepare_with_heartbeat(
        HEARTBEAT_INTERVAL,
        &emit_stdout_json,
        larp_gpu::pipeline::blobs_persisted,
        |on_progress| {
            larp_gpu::pipeline::warm_offline(
                &pipelines_dir,
                options,
                &crate::warm::CANCELLED,
                on_progress,
            )
        },
    );
    if let Err(err) = res {
        larp_core::out::eprintln!("port-prepare: offline warm failed: {err}");
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_settings() -> EffectiveSettings {
        EffectiveSettings {
            upscaler: "xess".to_owned(),
            upscaler_mode: Some("quality".to_owned()),
            frame_generation: false,
            frame_generation_mode: None,
            frame_generator: None,
            frame_rate: Some(120),
            resolution: Some("2560x1440".to_owned()),
            display_mode: "borderless".to_owned(),
            hdr: Some(false),
            sync_interval: None,
        }
    }

    fn assert_no_paths_or_secrets(json: &str) {
        assert!(!json.contains('\n'), "JSON must be single-line: {json}");
        assert!(!json.contains('\r'), "JSON must have no CR: {json}");
        for forbidden in [
            "C:\\",
            "D:\\",
            "E:\\",
            "G:\\",
            "C:/",
            "D:/",
            "/Users/",
            "/home/",
            "AppData",
            "LOCALAPPDATA",
            "WARM_STAGE",
            "WARM_DONE",
        ] {
            assert!(
                !json.contains(forbidden),
                "JSON leaked forbidden token {forbidden:?}: {json}"
            );
        }
        if let Ok(user) = std::env::var("USERNAME").or_else(|_| std::env::var("USER"))
            && user.len() >= 3
        {
            assert!(
                !json.contains(&user),
                "JSON leaked current username {user:?}: {json}"
            );
        }
    }

    #[test]
    fn port_info_json_omits_unknown_counts_and_redacts_paths() {
        let payload = PortInfoPayload {
            version: r"C:\Users\alice\secret".to_owned(),
            commit: "5eec2a5".to_owned(),
            build_id: r"D:\Projects\battlemage-unified".to_owned(),
            console: "series-s",
            settings: sample_settings(),
            preparation: PreparationStatus::empty(),
        };
        let json = format_port_info_json(&payload);
        assert_no_paths_or_secrets(&json);
        assert!(json.starts_with("{\"schema_version\":1,\"port\":\"battlemage-unified\","));
        assert!(json.contains("\"version\":\"unknown\""));
        assert!(json.contains("\"commit\":\"5eec2a5\""));
        assert!(json.contains("\"build_id\":\"unknown\""));
        assert!(json.contains("\"console\":\"series-s\""));
        assert!(json.contains("\"upscaler\":\"xess\""));
        assert!(json.contains("\"frame_generation\":false"));
        assert!(json.contains("\"frame_rate\":120"));
        assert!(json.contains("\"display_mode\":\"borderless\""));
        assert!(json.contains("\"preparation\":{\"state\":\"empty\"}"));
        assert!(!json.contains("shaders_total"));
        assert!(!json.contains("pipelines_total"));
        assert!(!json.contains("\"ready\""));
    }

    #[test]
    fn port_info_json_includes_known_preparation_counts() {
        let payload = PortInfoPayload {
            version: "v0.9-perf".to_owned(),
            commit: "5eec2a5".to_owned(),
            build_id: "v0.9-perf@5eec2a5".to_owned(),
            console: "series-x",
            settings: sample_settings(),
            preparation: PreparationStatus {
                state: PreparationState::Ready,
                shaders_total: Some(4000),
                shaders_ready: Some(4000),
                pipelines_total: Some(60619),
                pipelines_ready: Some(60619),
                pipelines_failed: Some(0),
                pipelines_unsupported: Some(0),
            },
        };
        let json = format_port_info_json(&payload);
        assert_no_paths_or_secrets(&json);
        assert!(json.contains(
            "\"preparation\":{\"state\":\"ready\",\"shaders_total\":4000,\"shaders_ready\":4000,\"pipelines_total\":60619,\"pipelines_ready\":60619,\"pipelines_failed\":0,\"pipelines_unsupported\":0}"
        ));
    }

    #[test]
    fn port_info_read_only_nonexistent_cache_creates_zero_files() {
        let root = std::env::temp_dir().join(format!(
            "larp-port-info-ro-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let pipelines = root.join("pipelines");
        let shaders = root.join("shaders");
        assert!(!root.exists());

        let prep = larp_gpu::pipeline::inspect_preparation_in(&pipelines, Some(&shaders));
        assert_eq!(prep.state, PreparationState::Empty);
        assert_eq!(prep.shaders_total, None);
        assert_eq!(prep.pipelines_total, None);
        assert!(
            !root.exists(),
            "read-only inspect_preparation_in must not create any directory or file"
        );
    }

    #[test]
    fn prepare_heartbeat_emits_periodic_and_final_json_and_maps_exit_codes() {
        let lines = Mutex::new(Vec::<String>::new());
        let (res, code) = run_prepare_with_heartbeat(
            Duration::from_millis(25),
            &|line| {
                lines.lock().unwrap().push(line.to_owned());
            },
            || true,
            |on_progress| -> Result<WarmSummary, &'static str> {
                on_progress(WarmProgress {
                    stage: WarmStage::Shaders,
                    done: 10,
                    total: 100,
                    cached: 5,
                    built: 5,
                    failed: 0,
                });
                std::thread::sleep(Duration::from_millis(85));
                on_progress(WarmProgress {
                    stage: WarmStage::Pipelines,
                    done: 50,
                    total: 200,
                    cached: 30,
                    built: 20,
                    failed: 0,
                });
                Ok(WarmSummary {
                    catalog_found: true,
                    shaders_done: 100,
                    shaders_total: 100,
                    shaders_cached: 50,
                    shaders_translated: 50,
                    shaders_failed: 0,
                    pipelines_done: 200,
                    pipelines_total: 200,
                    pipelines_cached: 100,
                    pipelines_compiled: 100,
                    pipelines_failed: 0,
                    pipelines_unsupported: 0,
                    pipelines_escaped: false,
                    manifest_flushed: true,
                    cancelled: false,
                    elapsed_ms: 90,
                })
            },
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(res.unwrap().state, PreparationState::Ready);

        let emitted = lines.into_inner().unwrap();
        assert!(
            emitted.len() >= 3,
            "expected initial + >=1 heartbeat + final line, got {}: {emitted:?}",
            emitted.len()
        );
        for line in &emitted {
            assert_no_paths_or_secrets(line);
            assert!(line.starts_with("{\"schema_version\":1,\"preparation\":{"));
            assert!(line.ends_with("}}"));
        }
        // Intermediate lines must never falsely claim ready.
        for mid in &emitted[..emitted.len() - 1] {
            assert!(
                !mid.contains("\"state\":\"ready\""),
                "in-progress heartbeat must never emit ready: {mid}"
            );
        }
        assert!(
            emitted
                .last()
                .unwrap()
                .contains("\"state\":\"ready\""),
            "final line must report ready: {:?}",
            emitted.last()
        );

        // Partial/failed summary maps to ExitCode::FAILURE (1).
        let failed_lines = Mutex::new(Vec::<String>::new());
        let (res_fail, code_fail) = run_prepare_with_heartbeat(
            Duration::from_millis(50),
            &|line| {
                failed_lines.lock().unwrap().push(line.to_owned());
            },
            || true,
            |_on_progress| -> Result<WarmSummary, &'static str> {
                Ok(WarmSummary {
                    catalog_found: true,
                    shaders_done: 100,
                    shaders_total: 100,
                    shaders_cached: 100,
                    shaders_translated: 0,
                    shaders_failed: 0,
                    pipelines_done: 200,
                    pipelines_total: 200,
                    pipelines_cached: 199,
                    pipelines_compiled: 0,
                    pipelines_failed: 1,
                    pipelines_unsupported: 0,
                    pipelines_escaped: false,
                    manifest_flushed: true,
                    cancelled: false,
                    elapsed_ms: 10,
                })
            },
        );
        assert_eq!(code_fail, ExitCode::FAILURE);
        assert_eq!(res_fail.unwrap().state, PreparationState::Partial);
        let fail_emitted = failed_lines.into_inner().unwrap();
        assert_eq!(fail_emitted.len(), 1);
        assert!(fail_emitted[0].contains("\"state\":\"partial\""));
        assert!(fail_emitted[0].contains("\"pipelines_failed\":1"));

        // Escaped / cancelled / missing-catalog / blobs-unpersisted all map to ExitCode::FAILURE.
        for (label, summary, persisted) in [
            (
                "missing_catalog",
                WarmSummary {
                    catalog_found: false,
                    ..WarmSummary::default()
                },
                true,
            ),
            (
                "escaped",
                WarmSummary {
                    catalog_found: true,
                    shaders_done: 10,
                    shaders_total: 10,
                    shaders_cached: 10,
                    pipelines_done: 10,
                    pipelines_total: 10,
                    pipelines_cached: 10,
                    pipelines_escaped: true,
                    ..WarmSummary::default()
                },
                true,
            ),
            (
                "cancelled",
                WarmSummary {
                    catalog_found: true,
                    shaders_done: 10,
                    shaders_total: 10,
                    shaders_cached: 10,
                    pipelines_done: 10,
                    pipelines_total: 10,
                    pipelines_cached: 10,
                    cancelled: true,
                    ..WarmSummary::default()
                },
                true,
            ),
            (
                "blobs_not_persisted",
                WarmSummary {
                    catalog_found: true,
                    shaders_done: 10,
                    shaders_total: 10,
                    shaders_cached: 10,
                    pipelines_done: 10,
                    pipelines_total: 10,
                    pipelines_cached: 10,
                    ..WarmSummary::default()
                },
                false,
            ),
        ] {
            let status = status_from_warm_summary(summary, persisted);
            assert_ne!(
                status.state,
                PreparationState::Ready,
                "{label} must never report Ready"
            );
            assert_eq!(
                exit_code_for_preparation(status.state),
                ExitCode::FAILURE,
                "{label} must exit 1"
            );
        }
    }

    #[test]
    fn default_prepare_jobs_uses_all_cores_on_32gib_and_respects_explicit_override() {
        assert_eq!(default_prepare_jobs(Some(6), 32_768, 16), Some(6));
        assert_eq!(default_prepare_jobs(None, 32_680, 16), Some(16));
        assert_eq!(default_prepare_jobs(None, 16_384, 16), None);
    }

    #[test]
    fn prepare_heartbeat_emits_without_any_progress_callbacks() {
        let lines = Mutex::new(Vec::<String>::new());
        let (res, code) = run_prepare_with_heartbeat(
            Duration::from_millis(25),
            &|line| {
                lines.lock().unwrap().push(line.to_owned());
            },
            || true,
            |_on_progress| -> Result<WarmSummary, &'static str> {
                std::thread::sleep(Duration::from_millis(120));
                Ok(WarmSummary {
                    catalog_found: true,
                    shaders_done: 10,
                    shaders_total: 10,
                    shaders_cached: 10,
                    shaders_translated: 0,
                    shaders_failed: 0,
                    pipelines_done: 20,
                    pipelines_total: 20,
                    pipelines_cached: 20,
                    pipelines_compiled: 0,
                    pipelines_failed: 0,
                    pipelines_unsupported: 0,
                    pipelines_escaped: false,
                    manifest_flushed: true,
                    cancelled: false,
                    elapsed_ms: 120,
                })
            },
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(res.unwrap().state, PreparationState::Ready);

        let emitted = lines.into_inner().unwrap();
        assert!(
            emitted.len() >= 3,
            "expected >=2 periodic heartbeats + 1 final line with zero progress callbacks, got {}: {emitted:?}",
            emitted.len()
        );
        for line in &emitted {
            assert_no_paths_or_secrets(line);
            assert!(line.starts_with("{\"schema_version\":1,\"preparation\":{"));
            assert!(line.ends_with("}}"));
        }
        for mid in &emitted[..emitted.len() - 1] {
            assert!(
                !mid.contains("\"state\":\"ready\""),
                "pre-progress heartbeat must never emit ready: {mid}"
            );
        }
        assert!(emitted.last().unwrap().contains("\"state\":\"ready\""));
    }

    #[test]
    fn prepare_heartbeat_unwinds_without_deadlock_on_work_panic() {
        let lines = Mutex::new(Vec::<String>::new());
        let started = Instant::now();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_prepare_with_heartbeat(
                Duration::from_secs(30),
                &|line| {
                    lines.lock().unwrap().push(line.to_owned());
                },
                || true,
                |_on_progress| -> Result<WarmSummary, &'static str> {
                    panic!("simulated warm panic");
                },
            )
        }));
        assert!(panic_res.is_err(), "work panic must propagate");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "panic unwind must stop heartbeat thread immediately instead of waiting on timeout"
        );
    }

    #[test]
    fn status_from_warm_summary_treats_unsupported_without_failures_as_ready() {
        let ready_with_unsupported = WarmSummary {
            catalog_found: true,
            shaders_done: 100,
            shaders_total: 100,
            shaders_cached: 100,
            shaders_translated: 0,
            shaders_failed: 0,
            pipelines_done: 200,
            pipelines_total: 200,
            pipelines_cached: 190,
            pipelines_compiled: 8,
            pipelines_failed: 0,
            pipelines_unsupported: 2,
            pipelines_escaped: false,
            manifest_flushed: true,
            cancelled: false,
            elapsed_ms: 50,
        };
        let status = status_from_warm_summary(ready_with_unsupported, true);
        assert_eq!(status.state, PreparationState::Ready);
        assert_eq!(status.pipelines_failed, Some(0));
        assert_eq!(status.pipelines_unsupported, Some(2));
        assert_eq!(exit_code_for_preparation(status.state), ExitCode::SUCCESS);
        let json = format_port_prepare_json(&status);
        assert!(json.contains("\"state\":\"ready\""));
        assert!(json.contains("\"pipelines_unsupported\":2"));

        let partial_with_failure = WarmSummary {
            pipelines_compiled: 7,
            pipelines_failed: 1,
            ..ready_with_unsupported
        };
        let failed_status = status_from_warm_summary(partial_with_failure, true);
        assert_eq!(failed_status.state, PreparationState::Partial);
        assert_eq!(failed_status.pipelines_failed, Some(1));
        assert_eq!(failed_status.pipelines_unsupported, Some(2));
        assert_eq!(
            exit_code_for_preparation(failed_status.state),
            ExitCode::FAILURE
        );
    }
}
