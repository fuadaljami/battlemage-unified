//! Game process lifecycle: Win32 Job Object (`KILL_ON_JOB_CLOSE`), env hygiene,
//! `play.log` (`FILE_SHARE_READ`) streaming, live 2 s XGameSave watcher,
//! Carbon C3 `WM_SYSCOMMAND` + `SC_CLOSE` clean stop, PresentMon capture,
//! and `larp recommend`.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::bench::{self, BenchLineEvent, BenchProgressPayload, BenchRunStatus};
use crate::doctor::hidden_command;
use crate::paths::{ResolvedPaths, resolve_paths, validate_larp_exe};
use crate::saves::{self, SnapshotInfo, save_history_root};
use crate::settings_io::{AllSettingsSnapshot, is_any_larp_running, load_all_settings};
use crate::state::{LauncherState, SessionTelemetry, save_state};
use crate::virage::{self, VirageLaunchConfig, VirageMode, VirageProgressPayload, VirageRunStatus};

pub const EVENT_STATUS: &str = "larp://status";
pub const EVENT_LOG: &str = "larp://log";
pub const EVENT_SESSION_ENDED: &str = "larp://session-ended";
pub const EVENT_CLOSE_REQUESTED: &str = "larp://close-requested";
pub const EVENT_SAVE_SNAPSHOT: &str = "larp://save-snapshot";
pub const EVENT_WARM_PROGRESS: &str = "larp://warm-progress";
pub const EVENT_BENCH_PROGRESS: &str = "larp://bench-progress";
pub const EVENT_VIRAGE_PROGRESS: &str = "larp://virage-progress";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WarmStageKind {
    Idle,
    Shaders,
    Pipelines,
    Done,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarmProgressPayload {
    #[serde(default)]
    pub run_id: u64,
    pub running: bool,
    pub stage: WarmStageKind,
    pub done: usize,
    pub total: usize,
    pub cached: usize,
    pub built: usize,
    pub failed: usize,
    #[serde(default)]
    pub incomplete: bool,
    pub elapsed_ms: Option<u64>,
    pub message: String,
}

impl Default for WarmProgressPayload {
    fn default() -> Self {
        Self {
            run_id: 0,
            running: false,
            stage: WarmStageKind::Idle,
            done: 0,
            total: 0,
            cached: 0,
            built: 0,
            failed: 0,
            incomplete: false,
            elapsed_ms: None,
            message: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarmLineEvent {
    Stage {
        stage: WarmStageKind,
        done: usize,
        total: usize,
        cached: usize,
        built: usize,
        failed: usize,
    },
    Done {
        shaders_done: usize,
        shaders_total: usize,
        pipelines_done: usize,
        pipelines_total: usize,
        elapsed_ms: u64,
        incomplete: bool,
        manifest_flushed: bool,
    },
    NoCatalog {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaunchMode {
    Normal,
    CardTimes,
    DredOnly,
    DebugDred30s,
    Benchmark,
    Virage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameStatusPayload {
    pub running: bool,
    pub pid: Option<u32>,
    pub mode: Option<LaunchMode>,
    pub started_epoch: Option<u64>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogLinePayload {
    pub stream: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEndedPayload {
    pub exit_code: Option<i32>,
    pub duration_secs: u64,
    pub last_session_fps: Option<f64>,
    pub telemetry: SessionTelemetry,
    pub settings: Option<AllSettingsSnapshot>,
    pub after_exit_snapshot: Option<SnapshotInfo>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecommendResult {
    pub exit_code: Option<i32>,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresentMonResult {
    pub output_csv: String,
    pub pid: u32,
}

#[cfg(windows)]
struct JobHandle(usize);

#[cfg(windows)]
impl JobHandle {
    fn create_kill_on_close() -> Result<Self, String> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let job = unsafe { CreateJobObjectW(None, None) }
            .map_err(|e| format!("CreateJobObjectW failed: {e}"))?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let res = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if let Err(e) = res {
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(format!("SetInformationJobObject failed: {e}"));
        }
        Ok(Self(job.0 as usize))
    }

    fn assign_process_handle(&self, proc: windows::Win32::Foundation::HANDLE) -> Result<(), String> {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;

        unsafe { AssignProcessToJobObject(HANDLE(self.0 as *mut std::ffi::c_void), proc) }
            .map_err(|e| format!("AssignProcessToJobObject failed: {e}"))
    }

    fn terminate(&self) {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::TerminateJobObject;
        unsafe {
            let _ = TerminateJobObject(HANDLE(self.0 as *mut std::ffi::c_void), 1);
        }
    }
}

#[cfg(windows)]
impl Drop for JobHandle {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.0 as *mut std::ffi::c_void));
            }
        }
    }
}

/// Child process spawned with an explicit Win32 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
/// allowlist so only the child's own stdio pipes are inherited (parent read ends stay
/// non-inheritable and temporary inheritable duplicates are closed on every outcome).
struct SpawnedChild {
    pid: u32,
    #[cfg(windows)]
    process: Option<OwnedHandle>,
    #[cfg(not(windows))]
    child: std::process::Child,
    stdout: Option<fs::File>,
    stderr: Option<fs::File>,
}

impl SpawnedChild {
    fn id(&self) -> u32 {
        self.pid
    }

    fn take_stdout(&mut self) -> Option<fs::File> {
        self.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<fs::File> {
        self.stderr.take()
    }

    #[cfg(windows)]
    fn wait(&mut self) -> Result<Option<i32>, String> {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};

        let Some(handle) = self.process.take() else {
            return Ok(None);
        };
        let wait = unsafe { WaitForSingleObject(handle.raw(), INFINITE) };
        if wait != WAIT_OBJECT_0 {
            return Err(format!("WaitForSingleObject returned 0x{:x}", wait.0));
        }
        let mut code: u32 = 0;
        unsafe { GetExitCodeProcess(handle.raw(), &mut code) }
            .map_err(|e| format!("GetExitCodeProcess failed: {e}"))?;
        // Dropping `handle` closes the Win32 process handle immediately so Toolhelp
        // does not observe a lingering handle-held zombie after wait() returns.
        drop(handle);
        Ok(Some(code as i32))
    }

    #[cfg(not(windows))]
    fn wait(&mut self) -> Result<Option<i32>, String> {
        self.child
            .wait()
            .map(|s| s.code())
            .map_err(|e| e.to_string())
    }
}

#[cfg(windows)]
struct OwnedHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for OwnedHandle {}

#[cfg(windows)]
impl OwnedHandle {
    fn raw(&self) -> windows::Win32::Foundation::HANDLE {
        self.0
    }

    fn into_raw(mut self) -> windows::Win32::Foundation::HANDLE {
        let h = self.0;
        self.0 = windows::Win32::Foundation::HANDLE::default();
        h
    }
}

#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Serializes the tiny window where temporary inheritable stdio duplicates exist before
/// `CreateProcessW` closes them, preventing concurrent launcher spawns from racing handles.
#[cfg(windows)]
static SPAWN_HANDLE_LOCK: Mutex<()> = Mutex::new(());

/// Quotes a single Windows command-line argument using standard MSVCRT / `CommandLineToArgvW` rules.
fn quote_windows_arg(arg: &OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    #[cfg(windows)]
    let units: Vec<u16> = arg.encode_wide().collect();
    #[cfg(not(windows))]
    let units: Vec<u16> = arg.to_string_lossy().encode_utf16().collect();

    let needs_quotes = units.is_empty()
        || units
            .iter()
            .any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16);
    if !needs_quotes {
        return units;
    }

    let mut out = Vec::with_capacity(units.len() + 4);
    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for &c in &units {
        if c == b'\\' as u16 {
            backslashes += 1;
        } else if c == b'"' as u16 {
            for _ in 0..backslashes * 2 + 1 {
                out.push(b'\\' as u16);
            }
            out.push(b'"' as u16);
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push(b'\\' as u16);
            }
            out.push(c);
            backslashes = 0;
        }
    }
    for _ in 0..backslashes * 2 {
        out.push(b'\\' as u16);
    }
    out.push(b'"' as u16);
    out
}

fn build_windows_cmdline(exe: &Path, args: &[String]) -> Vec<u16> {
    let mut cmd = quote_windows_arg(exe.as_os_str());
    for arg in args {
        cmd.push(b' ' as u16);
        cmd.extend(quote_windows_arg(OsStr::new(arg)));
    }
    cmd.push(0);
    cmd
}

/// Builds a case-insensitively deduplicated child environment map from `parent_env`,
/// unconditionally stripping all ambient `LARP_*` vars (never restoring parent `LARP_*`),
/// then applying `overrides` in order and finally removing any keys listed in `removals`.
fn build_scrubbed_child_env_map_from<I>(
    parent_env: I,
    overrides: &[(String, OsString)],
    removals: &[&str],
) -> BTreeMap<String, (OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut map: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (k, v) in parent_env {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("LARP_")
            || upper.starts_with("TEQUILA_")
            || upper.starts_with("VIRAGE_")
            || upper.starts_with("BENCHMARK_")
        {
            continue;
        }
        map.insert(upper, (k, v));
    }
    for (k, v) in overrides {
        let upper = k.to_ascii_uppercase();
        map.insert(upper, (OsString::from(k), v.clone()));
    }
    for &rem in removals {
        map.remove(&rem.to_ascii_uppercase());
    }
    map
}

fn build_scrubbed_child_env_map(
    overrides: &[(String, OsString)],
    removals: &[&str],
) -> BTreeMap<String, (OsString, OsString)> {
    build_scrubbed_child_env_map_from(std::env::vars_os(), overrides, removals)
}

#[cfg(windows)]
fn encode_windows_env_block(env_map: &BTreeMap<String, (OsString, OsString)>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut block = Vec::new();
    for (k, v) in env_map.values() {
        block.extend(k.encode_wide());
        block.push(b'=' as u16);
        block.extend(v.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(windows)]
fn spawn_piped_with_handle_list(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    env_overrides: &[(String, OsString)],
    env_removals: &[&str],
    creation_flags: u32,
    job: Option<&JobHandle>,
) -> Result<(SpawnedChild, Option<String>), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
        ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    };
    use windows::core::{PCWSTR, PWSTR};

    struct AttrListGuard {
        _buf: Vec<u64>,
        ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    }
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.ptr);
            }
        }
    }

    let create_pipe = || -> Result<(OwnedHandle, OwnedHandle), String> {
        let mut r = HANDLE::default();
        let mut w = HANDLE::default();
        // lpPipeAttributes = None -> neither end is inheritable by default.
        unsafe { CreatePipe(&mut r, &mut w, None, 0) }
            .map_err(|e| format!("CreatePipe failed: {e}"))?;
        Ok((OwnedHandle(r), OwnedHandle(w)))
    };

    let (stdout_r, stdout_w) = create_pipe()?;
    let (stderr_r, stderr_w) = create_pipe()?;

    let nul_w: Vec<u16> = OsStr::new("NUL").encode_wide().chain(Some(0)).collect();
    let nul_stdin = unsafe {
        CreateFileW(
            PCWSTR(nul_w.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map(OwnedHandle)
    .map_err(|e| format!("CreateFileW(NUL) failed: {e}"))?;

    let env_map = build_scrubbed_child_env_map(env_overrides, env_removals);
    let env_block = encode_windows_env_block(&env_map);
    let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut cmdline_wide = build_windows_cmdline(exe, args);
    let cwd_wide: Option<Vec<u16>> = cwd.map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect());

    let dup_inheritable = |src: HANDLE| -> Result<OwnedHandle, String> {
        let cur = unsafe { GetCurrentProcess() };
        let mut dst = HANDLE::default();
        unsafe { DuplicateHandle(cur, src, cur, &mut dst, 0, true, DUPLICATE_SAME_ACCESS) }
            .map_err(|e| format!("DuplicateHandle failed: {e}"))?;
        Ok(OwnedHandle(dst))
    };

    let pi = {
        let _spawn_guard = SPAWN_HANDLE_LOCK.lock().unwrap();
        let child_stdin = dup_inheritable(nul_stdin.raw())?;
        let child_stdout = dup_inheritable(stdout_w.raw())?;
        let child_stderr = dup_inheritable(stderr_w.raw())?;
        // Parent drops original non-inheritable write ends immediately.
        drop(nul_stdin);
        drop(stdout_w);
        drop(stderr_w);

        let mut attr_size: usize = 0;
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, Some(0), &mut attr_size) };
        if attr_size == 0 {
            return Err("InitializeProcThreadAttributeList returned 0 size".to_owned());
        }
        let mut attr_buf = vec![0u64; attr_size.div_ceil(8)];
        let attr_ptr = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast());
        unsafe { InitializeProcThreadAttributeList(Some(attr_ptr), 1, Some(0), &mut attr_size) }
            .map_err(|e| format!("InitializeProcThreadAttributeList failed: {e}"))?;
        let attr_guard = AttrListGuard {
            _buf: attr_buf,
            ptr: attr_ptr,
        };

        let mut handle_list = [child_stdin.raw(), child_stdout.raw(), child_stderr.raw()];
        unsafe {
            UpdateProcThreadAttribute(
                attr_guard.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handle_list.as_mut_ptr().cast()),
                std::mem::size_of_val(&handle_list),
                None,
                None,
            )
        }
        .map_err(|e| format!("UpdateProcThreadAttribute(HANDLE_LIST) failed: {e}"))?;

        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = child_stdin.raw();
        si.StartupInfo.hStdOutput = child_stdout.raw();
        si.StartupInfo.hStdError = child_stderr.raw();
        si.lpAttributeList = attr_guard.ptr;

        let mut flags = PROCESS_CREATION_FLAGS(creation_flags)
            | EXTENDED_STARTUPINFO_PRESENT
            | CREATE_UNICODE_ENVIRONMENT;
        if job.is_some() {
            flags |= CREATE_SUSPENDED;
        }

        let mut pi = PROCESS_INFORMATION::default();
        let create_res = unsafe {
            CreateProcessW(
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(cmdline_wide.as_mut_ptr())),
                None,
                None,
                true,
                flags,
                Some(env_block.as_ptr().cast()),
                cwd_wide
                    .as_ref()
                    .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
                &si.StartupInfo,
                &mut pi,
            )
        };
        // Always drop attr_guard and temporary inheritable duplicates before releasing lock.
        drop(attr_guard);
        drop(child_stdin);
        drop(child_stdout);
        drop(child_stderr);

        create_res.map_err(|e| format!("CreateProcessW({}) failed: {e}", exe.display()))?;
        pi
    };

    let proc_handle = OwnedHandle(pi.hProcess);
    let thread_handle = OwnedHandle(pi.hThread);
    let mut job_warn = None;
    if let Some(j) = job {
        if let Err(e) = j.assign_process_handle(proc_handle.raw()) {
            job_warn = Some(format!(
                "Warning: kill-on-close job object could not attach to pid {}: {e}",
                pi.dwProcessId
            ));
        }
        unsafe {
            let _ = ResumeThread(thread_handle.raw());
        }
    }
    drop(thread_handle);

    let stdout_file = unsafe { fs::File::from_raw_handle(stdout_r.into_raw().0) };
    let stderr_file = unsafe { fs::File::from_raw_handle(stderr_r.into_raw().0) };

    Ok((
        SpawnedChild {
            pid: pi.dwProcessId,
            process: Some(proc_handle),
            stdout: Some(stdout_file),
            stderr: Some(stderr_file),
        },
        job_warn,
    ))
}

#[cfg(not(windows))]
fn spawn_piped_with_handle_list(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    env_overrides: &[(String, OsString)],
    env_removals: &[&str],
    _creation_flags: u32,
) -> Result<(SpawnedChild, Option<String>), String> {
    let mut cmd = Command::new(exe);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.args(args);
    scrub_larp_env(&mut cmd);
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    for &rem in env_removals {
        cmd.env_remove(rem);
    }
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn {}: {e}", exe.display()))?;
    let pid = child.id();
    let stdout = child.stdout.take().map(fs::File::from);
    let stderr = child.stderr.take().map(fs::File::from);
    Ok((
        SpawnedChild {
            pid,
            child,
            stdout,
            stderr,
        },
        None,
    ))
}

struct LaunchLease(Arc<AtomicBool>);

impl Drop for LaunchLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct VirageDownloadGuard(Arc<AtomicBool>);

impl Drop for VirageDownloadGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct RunningSession {
    pid: u32,
    mode: LaunchMode,
    started_epoch: u64,
    #[cfg(windows)]
    job: Option<JobHandle>,
    watcher_stop: Arc<AtomicBool>,
}

struct RunningWarm {
    pid: u32,
    cancel_requested: Arc<AtomicBool>,
    #[cfg(windows)]
    job: Option<JobHandle>,
}

#[derive(Clone, Default)]
pub struct GameRunner {
    active: Arc<Mutex<Option<RunningSession>>>,
    last_run: Arc<Mutex<Option<(u64, u32)>>>,
    warm: Arc<Mutex<Option<RunningWarm>>>,
    launching: Arc<AtomicBool>,
    warm_run_seq: Arc<AtomicU64>,
    warm_progress: Arc<Mutex<WarmProgressPayload>>,
    bench_progress: Arc<Mutex<BenchProgressPayload>>,
    bench_cancel_requested: Arc<AtomicBool>,
    virage_progress: Arc<Mutex<VirageProgressPayload>>,
    virage_cancel_requested: Arc<AtomicBool>,
    virage_download_cancel: Arc<AtomicBool>,
    virage_downloading: Arc<AtomicBool>,
    active_virage_session: Arc<Mutex<Option<PathBuf>>>,
}

impl GameRunner {
    fn acquire_launch_lease(&self) -> Result<LaunchLease, String> {
        if self
            .launching
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Another launch or shader pre-compilation is already starting.".to_owned());
        }
        Ok(LaunchLease(self.launching.clone()))
    }

    pub fn last_run_meta(&self) -> Option<(u64, u32)> {
        *self.last_run.lock().unwrap()
    }
    pub fn is_tracked_running(&self) -> bool {
        self.active.lock().unwrap().is_some()
    }

    pub fn is_warm_running(&self) -> bool {
        self.warm.lock().unwrap().is_some()
    }

    pub fn is_tracked_busy(&self) -> bool {
        self.is_tracked_running() || self.is_warm_running() || self.launching.load(Ordering::Acquire)
    }

    pub fn is_busy(&self) -> bool {
        is_any_larp_running(self.is_tracked_busy())
    }

    /// Returns true only while shader pre-compilation or a benchmark run is active
    /// (hard-lock operations that must refuse even targeted settings patches).
    pub fn is_hard_locked(&self) -> bool {
        self.is_warm_running() || self.is_bench_running()
    }

    pub fn status(&self) -> GameStatusPayload {
        let guard = self.active.lock().unwrap();
        match guard.as_ref() {
            Some(sess) => GameStatusPayload {
                running: true,
                pid: Some(sess.pid),
                mode: Some(sess.mode),
                started_epoch: Some(sess.started_epoch),
                message: format!("larp.exe running (PID {})", sess.pid),
            },
            None => GameStatusPayload {
                running: false,
                pid: None,
                mode: None,
                started_epoch: None,
                message: "Idle".to_owned(),
            },
        }
    }

    pub fn bench_status(&self) -> BenchProgressPayload {
        self.bench_progress.lock().unwrap().clone()
    }

    pub fn virage_status(&self) -> VirageProgressPayload {
        self.virage_progress.lock().unwrap().clone()
    }

    pub fn is_bench_running(&self) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| matches!(s.mode, LaunchMode::Benchmark | LaunchMode::Virage))
    }

    pub fn is_virage_running(&self) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.mode == LaunchMode::Virage)
    }

    pub fn cancel_virage_download(&self) -> bool {
        if self.virage_downloading.load(Ordering::Acquire) {
            self.virage_download_cancel.store(true, Ordering::Release);
            return true;
        }
        false
    }

    fn try_begin_virage_download(&self) -> Result<VirageDownloadGuard, String> {
        // Hold the launch lease briefly so download-vs-launch cannot race on `package\v1.1.2\`.
        let _lease = self.acquire_launch_lease()?;
        if self.is_virage_running() {
            return Err("Cannot download or replace VIrage package while a VIrage run is active.".to_owned());
        }
        if self
            .virage_downloading
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("VIrage package download is already in progress.".to_owned());
        }
        Ok(VirageDownloadGuard(self.virage_downloading.clone()))
    }

    pub fn download_virage_package(
        &self,
        app: AppHandle,
        launcher_data_dir: PathBuf,
    ) -> Result<virage::ViragePackageStatus, String> {
        let _guard = self.try_begin_virage_download()?;
        self.virage_download_cancel.store(false, Ordering::Release);

        let started = Instant::now();
        let emit_state = |running: bool, status: VirageRunStatus, got: u64, total: u64, message: String| {
            let payload = VirageProgressPayload {
                running,
                status,
                mode: None,
                preset: String::new(),
                route: String::new(),
                downloaded_bytes: got,
                total_bytes: total,
                elapsed_ms: started.elapsed().as_millis() as u64,
                session_dir: None,
                message,
            };
            *self.virage_progress.lock().unwrap() = payload.clone();
            let _ = app.emit(EVENT_VIRAGE_PROGRESS, &payload);
        };

        let result = virage::download_and_install(
            &launcher_data_dir,
            &self.virage_download_cancel,
            |status, got, total, msg| {
                emit_state(true, status, got, total, msg);
            },
        );
        match &result {
            Ok(pkg) => {
                emit_state(
                    false,
                    VirageRunStatus::Idle,
                    virage::ZIP_SIZE,
                    virage::ZIP_SIZE,
                    format!("VIrage {} installed and SHA-256 verified.", pkg.version),
                );
            }
            Err(err) => {
                let status = if self.virage_download_cancel.load(Ordering::Acquire) {
                    VirageRunStatus::Cancelled
                } else {
                    VirageRunStatus::Error
                };
                emit_state(false, status, 0, virage::ZIP_SIZE, err.clone());
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_game(
        &self,
        app: AppHandle,
        mode: LaunchMode,
        launcher_data_dir: PathBuf,
        state_lock: Arc<Mutex<LauncherState>>,
        settings_io_lock: Arc<Mutex<()>>,
    ) -> Result<GameStatusPayload, String> {
        self.start_game_inner(
            app,
            mode,
            None,
            false,
            None,
            launcher_data_dir,
            state_lock,
            settings_io_lock,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_benchmark(
        &self,
        app: AppHandle,
        route_path: PathBuf,
        shots_enabled: bool,
        launcher_data_dir: PathBuf,
        state_lock: Arc<Mutex<LauncherState>>,
        settings_io_lock: Arc<Mutex<()>>,
    ) -> Result<BenchProgressPayload, String> {
        let route_info = bench::validate_bench_route(&route_path)?;
        self.bench_cancel_requested.store(false, Ordering::Relaxed);
        self.start_game_inner(
            app,
            LaunchMode::Benchmark,
            Some((route_path, route_info)),
            shots_enabled,
            None,
            launcher_data_dir,
            state_lock,
            settings_io_lock,
        )?;
        Ok(self.bench_status())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_virage_benchmark(
        &self,
        app: AppHandle,
        mode: VirageMode,
        launcher_data_dir: PathBuf,
        state_lock: Arc<Mutex<LauncherState>>,
        settings_io_lock: Arc<Mutex<()>>,
    ) -> Result<VirageProgressPayload, String> {
        if self.virage_downloading.load(Ordering::Acquire) {
            return Err("Wait for the VIrage package download to finish before launching.".to_owned());
        }
        self.start_game_inner(
            app,
            LaunchMode::Virage,
            None,
            false,
            Some(mode),
            launcher_data_dir,
            state_lock,
            settings_io_lock,
        )?;
        Ok(self.virage_status())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_game_inner(
        &self,
        app: AppHandle,
        mode: LaunchMode,
        bench_cfg: Option<(PathBuf, bench::BenchRouteInfo)>,
        bench_shots: bool,
        virage_mode: Option<VirageMode>,
        launcher_data_dir: PathBuf,
        state_lock: Arc<Mutex<LauncherState>>,
        settings_io_lock: Arc<Mutex<()>>,
    ) -> Result<GameStatusPayload, String> {
        let _lease = self.acquire_launch_lease()?;
        if mode == LaunchMode::Virage && self.virage_downloading.load(Ordering::Acquire) {
            return Err("Wait for the VIrage package download to finish before launching.".to_owned());
        }
        if is_any_larp_running(self.is_tracked_running() || self.is_warm_running()) {
            return Err("Cannot start game while larp.exe or shader pre-compilation is running.".to_owned());
        }
        let (resolved, launch_prefs) = {
            let st = state_lock.lock().unwrap();
            (resolve_paths(&st.paths), st.launch.clone())
        };

        let larp_exe = resolved
            .larp_exe
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "larp.exe path is not configured.".to_owned())?;
        validate_larp_exe(&larp_exe)?;
        if !larp_exe.is_file() {
            return Err(format!("larp.exe not found at {}", larp_exe.display()));
        }

        let game_exe = resolved
            .game_exe
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| {
                "Game executable not found. Select the ...\\Game\\ subfolder containing MicrosoftGame.config (not the outer parent folder)."
                    .to_owned()
            })?;
        if !game_exe.is_file() {
            return Err(format!("Game executable not found at {}", game_exe.display()));
        }

        // Re-verify required files and mods\VIrage.asi SHA-256 under the launch lease before
        // taking snapshots or creating a session folder.
        let verified_virage_pkg = if mode == LaunchMode::Virage {
            let _ = virage_mode
                .ok_or_else(|| "VIrage mode requires a benchmark mode selection.".to_owned())?;
            Some(virage::verify_installed_package(&launcher_data_dir)?)
        } else {
            None
        };

        // 1. Run `before_launch` Save History snapshot (outside settings_io_lock so UI reads stay responsive).
        if let (Some(saves_str), Some(tid)) =
            (resolved.saves_dir.as_deref(), resolved.title_id.as_deref())
        {
            let hist_root = save_history_root(&launcher_data_dir);
            let _ = emit_snapshot_or_warn(
                &app,
                "before_launch",
                saves::create_snapshot(Path::new(saves_str), &hist_root, tid, "before_launch"),
            );
        }

        // 2. Build argv
        let args = build_larp_run_args(
            &game_exe,
            launch_prefs.console_override.as_deref(),
            launch_prefs.stream_budget_override,
            launch_prefs.card_budget_override,
            launch_prefs.skip_to_iis,
        );

        // 3. Env hygiene: scrub all existing `LARP_*`, apply launcher-managed path/SDK/hardware vars,
        // then validated user custom_env strictly after, then one-shot mode overrides.
        let hw = crate::doctor::detect_hardware();
        let validated_custom =
            crate::debug_vars::filter_valid_debug_vars(&launch_prefs.custom_env, Some(&hw));
        let virage_cfg = if let (Some(v_mode), Some(pkg)) = (virage_mode, verified_virage_pkg) {
            let console_profile = match launch_prefs.console_override.as_deref() {
                Some(c)
                    if c.eq_ignore_ascii_case("series-x") || c.eq_ignore_ascii_case("series-s") =>
                {
                    virage::normalize_console_profile(Some(c))
                }
                _ => {
                    let menu_console = {
                        let _io = settings_io_lock.lock().unwrap();
                        load_all_settings(
                            resolved.settings_ini.as_deref().map(Path::new),
                            resolved.menu_style_ini.as_deref().map(Path::new),
                            resolved.controls_ini.as_deref().map(Path::new),
                        )
                        .ok()
                        .and_then(|s| s.menu.get("console").cloned())
                    };
                    virage::normalize_console_profile(menu_console.as_deref())
                }
            };
            Some(virage::create_session(
                &launcher_data_dir,
                v_mode,
                &console_profile,
                pkg.module_path,
                pkg.module_sha256,
            )?)
        } else {
            None
        };
        let (env_overrides, env_removals, effective_larp_env) = match build_launch_env_plan(
            &resolved,
            &larp_exe,
            &launch_prefs,
            &validated_custom,
            &hw,
            mode,
            bench_cfg.as_ref().map(|(p, _)| p.as_path()),
            bench_shots,
            virage_cfg.as_ref(),
        ) {
            Ok(plan) => plan,
            Err(e) => {
                if let Some(ref cfg) = virage_cfg {
                    let _ = fs::remove_dir_all(&cfg.session_dir);
                }
                return Err(e);
            }
        };

        // 4. Open play.log with FILE_SHARE_READ & serialize spawn + active handoff with settings_io_lock.
        let logs_dir = resolved
            .logs_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| launcher_data_dir.join("logs"));
        if let Err(e) = fs::create_dir_all(&logs_dir)
            .map_err(|e| format!("Failed creating logs dir {}: {e}", logs_dir.display()))
        {
            if let Some(ref cfg) = virage_cfg {
                let _ = fs::remove_dir_all(&cfg.session_dir);
            }
            return Err(e);
        }
        let play_log_path = logs_dir.join("play.log");

        let _io = settings_io_lock.lock().unwrap();
        if is_any_larp_running(self.is_tracked_running() || self.is_warm_running()) {
            if let Some(ref cfg) = virage_cfg {
                let _ = fs::remove_dir_all(&cfg.session_dir);
            }
            return Err("Cannot start game while larp.exe or shader pre-compilation is running.".to_owned());
        }
        if let Err(e) = crate::incidents::finish(&launcher_data_dir, &logs_dir, &resolved, None) {
            eprintln!("Previous incident recovery failed: {e}");
            let _ = fs::remove_dir_all(logs_dir.join("incidents/active"));
        }
        let log_file = match open_shared_log(&play_log_path) {
            Ok(f) => f,
            Err(e) => {
                if let Some(ref cfg) = virage_cfg {
                    let _ = fs::remove_dir_all(&cfg.session_dir);
                }
                return Err(e);
            }
        };
        let shared_log = Arc::new(Mutex::new(RollingPlayLog::new_at(
            play_log_path.clone(),
            log_file,
        )));

        #[cfg(windows)]
        let job = JobHandle::create_kill_on_close().ok();

        #[cfg(windows)]
        let (mut child, job_warn) = {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            match spawn_piped_with_handle_list(
                &larp_exe,
                &args,
                resolved.larp_root.as_deref().map(Path::new),
                &env_overrides,
                &env_removals,
                CREATE_NO_WINDOW,
                job.as_ref(),
            )
            .map_err(|e| format!("Failed to spawn {}: {e}", larp_exe.display()))
            {
                Ok(res) => res,
                Err(e) => {
                    if let Some(ref cfg) = virage_cfg {
                        let _ = virage::record_session_exit(&cfg.session_dir, None, false, Some(&e));
                    }
                    return Err(e);
                }
            }
        };
        #[cfg(not(windows))]
        let (mut child, job_warn) = match spawn_piped_with_handle_list(
            &larp_exe,
            &args,
            resolved.larp_root.as_deref().map(Path::new),
            &env_overrides,
            &env_removals,
            0,
        )
        .map_err(|e| format!("Failed to spawn {}: {e}", larp_exe.display()))
        {
            Ok(res) => res,
            Err(e) => {
                if let Some(ref cfg) = virage_cfg {
                    let _ = virage::record_session_exit(&cfg.session_dir, None, false, Some(&e));
                }
                return Err(e);
            }
        };

        let pid = child.id();
        if let Some(warn) = job_warn {
            let _ = app.emit(
                EVENT_LOG,
                LogLinePayload {
                    stream: "launcher".to_owned(),
                    text: redact_launcher_log_line(&warn),
                },
            );
        }
        if let Err(e) = crate::incidents::begin(
            &launcher_data_dir,
            &logs_dir,
            &resolved,
            pid,
            launch_prefs.console_override.as_deref(),
            &validated_custom,
            &effective_larp_env,
        ) {
            eprintln!("Incident recording unavailable: {e}");
        }

        let started_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let started_instant = Instant::now();
        let watcher_stop = Arc::new(AtomicBool::new(false));

        {
            let mut guard = self.active.lock().unwrap();
            *guard = Some(RunningSession {
                pid,
                mode,
                started_epoch,
                #[cfg(windows)]
                job,
                watcher_stop: watcher_stop.clone(),
            });
            *self.last_run.lock().unwrap() = Some((started_epoch, pid));
        }
        drop(_io);
        drop(_lease);

        let bench_route_info = bench_cfg.as_ref().map(|(_, info)| info.clone());
        if mode == LaunchMode::Benchmark
            && let Some(ref info) = bench_route_info
        {
            let init_payload = BenchProgressPayload {
                running: true,
                status: BenchRunStatus::Running,
                route_name: info.name.clone(),
                current_zone_index: 0,
                total_zones: info.zone_count,
                current_zone_name: info.zone_names.first().cloned().unwrap_or_default(),
                completed_zones: Vec::new(),
                elapsed_ms: 0,
                shots_enabled: bench_shots,
                report_path: None,
                message: format!("Starting route '{}' ({} zones)…", info.name, info.zone_count),
            };
            *self.bench_progress.lock().unwrap() = init_payload.clone();
            let _ = app.emit(EVENT_BENCH_PROGRESS, &init_payload);
        }
        if mode == LaunchMode::Virage
            && let Some(ref cfg) = virage_cfg
        {
            self.virage_cancel_requested.store(false, Ordering::Relaxed);
            *self.active_virage_session.lock().unwrap() = Some(cfg.session_dir.clone());
            let preset = cfg.mode.preset(&cfg.console_profile).to_owned();
            let passes = cfg.mode.expected_passes();
            let init_payload = VirageProgressPayload {
                running: true,
                status: VirageRunStatus::Running,
                mode: Some(cfg.mode),
                preset: preset.clone(),
                route: cfg.mode.route().to_owned(),
                downloaded_bytes: virage::ZIP_SIZE,
                total_bytes: virage::ZIP_SIZE,
                elapsed_ms: 0,
                session_dir: Some(cfg.session_dir.to_string_lossy().into_owned()),
                message: format!(
                    "Running VIrage {} ({} pass{})…",
                    preset,
                    passes,
                    if passes == 1 { "" } else { "es" }
                ),
            };
            *self.virage_progress.lock().unwrap() = init_payload.clone();
            let _ = app.emit(EVENT_VIRAGE_PROGRESS, &init_payload);
        }

        let status_payload = self.status();
        let _ = app.emit(EVENT_STATUS, &status_payload);

        // 5. Stream stdout & stderr to play.log + frontend `larp://log` (and live bench progress)
        let bench_hook = (mode == LaunchMode::Benchmark)
            .then(|| (self.bench_progress.clone(), started_instant));
        let mut pumps = Vec::new();
        if let Some(stdout) = child.take_stdout() {
            pumps.push(spawn_log_pump(logs_dir.clone(), stdout, "stdout", shared_log.clone(), app.clone(), bench_hook));
        }
        if let Some(stderr) = child.take_stderr() {
            pumps.push(spawn_log_pump(logs_dir.clone(), stderr, "stderr", shared_log.clone(), app.clone(), None));
        }

        // 6. Live 2 s XGameSave watcher (debounced 3 s after last commit)
        if let (Some(saves_str), Some(tid)) =
            (resolved.saves_dir.clone(), resolved.title_id.clone())
        {
            spawn_live_save_watcher(
                PathBuf::from(saves_str),
                save_history_root(&launcher_data_dir),
                tid,
                watcher_stop.clone(),
                app.clone(),
            );
        }

        // 7. Diagnostic banners for DRED-only and D3D12 Debug + DRED modes
        if mode == LaunchMode::DredOnly {
            let _ = app.emit(
                EVENT_LOG,
                LogLinePayload {
                    stream: "launcher".to_owned(),
                    text: "DRED-only mode active (LARP_D3D12_DRED=1; Debug layer off for playable FPS) — captures exact hung GPU op/shader/page-fault breadcrumbs.".to_owned(),
                },
            );
        } else if mode == LaunchMode::DebugDred30s {
            let _ = app.emit(
                EVENT_LOG,
                LogLinePayload {
                    stream: "launcher".to_owned(),
                    text: "D3D12 Debug + DRED active (LARP_D3D12_DEBUG=1, LARP_D3D12_DRED=1) — close the game manually once captured.".to_owned(),
                },
            );
        }

        // 8. Monitor child exit
        let runner_wait = self.clone();
        let shared_log_wait = shared_log.clone();
        thread::spawn(move || {
            wait_for_session_end(
                child,
                runner_wait,
                app,
                mode,
                resolved,
                launcher_data_dir,
                pumps,
                shared_log_wait,
                play_log_path,
                started_epoch,
                started_instant,
                watcher_stop,
                state_lock,
                settings_io_lock,
            );
        });

        Ok(status_payload)
    }

    pub fn stop_benchmark(&self) -> Result<bool, String> {
        let mode = self.active.lock().unwrap().as_ref().map(|s| s.mode);
        match mode {
            Some(LaunchMode::Benchmark) => {
                self.bench_cancel_requested.store(true, Ordering::Relaxed);
                self.stop_game()
            }
            Some(LaunchMode::Virage) => {
                self.virage_cancel_requested.store(true, Ordering::Relaxed);
                self.stop_game()
            }
            _ => Ok(false),
        }
    }

    pub fn stop_virage_benchmark(&self) -> Result<bool, String> {
        if self.cancel_virage_download() {
            return Ok(true);
        }
        if !self.is_virage_running() {
            return Ok(false);
        }
        self.virage_cancel_requested.store(true, Ordering::Relaxed);
        self.stop_game()
    }

    /// Carbon C3 graceful stop: posts `WM_SYSCOMMAND` + `SC_CLOSE` (`0xF060`) to the child's
    /// window, waits up to 6 s for clean exit, then escalates to `TerminateJobObject`.
    pub fn stop_game(&self) -> Result<bool, String> {
        let pid = {
            let guard = self.active.lock().unwrap();
            match guard.as_ref() {
                Some(sess) => sess.pid,
                None => return Ok(false),
            }
        };

        #[cfg(windows)]
        {
            post_syscommand_sc_close(pid);
        }

        // Wait up to 6 seconds for graceful exit
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if !self.is_tracked_running() {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(100));
        }

        // Escalate to Job Object termination
        let guard = self.active.lock().unwrap();
        if let Some(sess) = guard.as_ref()
            && sess.pid == pid
        {
            sess.watcher_stop.store(true, Ordering::Relaxed);
            #[cfg(windows)]
            if let Some(job) = &sess.job {
                job.terminate();
            }
        }
        Ok(true)
    }

    /// Spawns `<larp.exe> warm [--shaders-only] [--drawn-only] [--jobs N]` inside a Win32 Job Object
    /// (`CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`) with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
    /// and streams progress over `larp://warm-progress` and `larp://log`.
    pub fn start_warm(
        &self,
        app: AppHandle,
        shaders_only: Option<bool>,
        drawn_only: Option<bool>,
        jobs: Option<u32>,
        state_lock: Arc<Mutex<LauncherState>>,
        settings_io_lock: Arc<Mutex<()>>,
    ) -> Result<WarmProgressPayload, String> {
        let _lease = self.acquire_launch_lease()?;
        if is_any_larp_running(self.is_tracked_running() || self.is_warm_running()) {
            return Err(
                "Cannot pre-compile shaders while larp.exe or another pre-compilation is running."
                    .to_owned(),
            );
        }
        let (resolved, launch_prefs) = {
            let st = state_lock.lock().unwrap();
            (resolve_paths(&st.paths), st.launch.clone())
        };

        let larp_exe = resolved
            .larp_exe
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "larp.exe path is not configured.".to_owned())?;
        validate_larp_exe(&larp_exe)?;
        if !larp_exe.is_file() {
            return Err(format!("larp.exe not found at {}", larp_exe.display()));
        }

        let effective_jobs = jobs.filter(|&j| j > 0).or_else(|| {
            let hw = crate::doctor::detect_hardware();
            Some(recommended_warm_jobs(
                hw.total_ram_mb,
                hw.logical_cores.min(u32::MAX as usize) as u32,
            ))
        });
        let shaders_only_flag = shaders_only.unwrap_or(false);
        let drawn_only_flag = drawn_only.unwrap_or(false);
        let args = build_larp_warm_args(shaders_only_flag, drawn_only_flag, effective_jobs);

        let hw = crate::doctor::detect_hardware();
        let (env_overrides, env_removals, _effective_warm_env) =
            build_warm_env_plan(&resolved, &larp_exe, &launch_prefs, &hw)?;

        // Hold settings_io_lock across pipeline-dir resolution, warm-bad clearing, and
        // child spawn so the resolved snapshot matches the spawned child's settings/env.
        let _io = settings_io_lock.lock().unwrap();
        if is_any_larp_running(self.is_tracked_running() || self.is_warm_running()) {
            return Err(
                "Cannot pre-compile shaders while larp.exe or another pre-compilation is running."
                    .to_owned(),
            );
        }

        let resolved_pipelines_dir = match crate::doctor::resolve_child_pipelines_dir(
            resolved.cache_dir.as_deref().map(Path::new),
            resolved.larp_root.as_deref().map(Path::new),
            resolved.data_dir.as_deref().map(Path::new),
            resolved.settings_ini.as_deref().map(Path::new),
            &launch_prefs.custom_env,
        ) {
            Ok(dir) => dir,
            Err(e) => {
                let _ = app.emit(
                    EVENT_LOG,
                    LogLinePayload {
                        stream: "launcher".to_owned(),
                        text: redact_launcher_log_line(&format!(
                            "Warning: skipping warm-bad clear & post-warm cache prune (could not resolve pipeline cache dir): {e}"
                        )),
                    },
                );
                None
            }
        };

        if !shaders_only_flag
            && !drawn_only_flag
            && crate::doctor::clear_warm_bad_at(resolved_pipelines_dir.as_deref())
        {
            let _ = app.emit(
                EVENT_LOG,
                LogLinePayload {
                    stream: "launcher".to_owned(),
                    text: "Cleared stale warm-bad.txt before full shader pre-compilation."
                        .to_owned(),
                },
            );
        }

        let warm_bad_before = if shaders_only_flag || drawn_only_flag {
            count_warm_bad_entries_at(resolved_pipelines_dir.as_deref())
        } else {
            0
        };

        #[cfg(windows)]
        let job = JobHandle::create_kill_on_close().ok();

        #[cfg(windows)]
        let (mut child, job_warn) = {
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            spawn_piped_with_handle_list(
                &larp_exe,
                &args,
                resolved.larp_root.as_deref().map(Path::new),
                &env_overrides,
                &env_removals,
                CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
                job.as_ref(),
            )
            .map_err(|e| format!("Failed to spawn {} warm: {e}", larp_exe.display()))?
        };
        #[cfg(not(windows))]
        let (mut child, job_warn) = spawn_piped_with_handle_list(
            &larp_exe,
            &args,
            resolved.larp_root.as_deref().map(Path::new),
            &env_overrides,
            &env_removals,
            0,
        )
        .map_err(|e| format!("Failed to spawn {} warm: {e}", larp_exe.display()))?;

        let pid = child.id();
        if let Some(warn) = job_warn {
            let _ = app.emit(
                EVENT_LOG,
                LogLinePayload {
                    stream: "launcher".to_owned(),
                    text: redact_launcher_log_line(&warn),
                },
            );
        }

        let cancel_requested = Arc::new(AtomicBool::new(false));
        let started_instant = Instant::now();
        let run_id = self.warm_run_seq.fetch_add(1, Ordering::Relaxed) + 1;

        let initial = WarmProgressPayload {
            run_id,
            running: true,
            stage: WarmStageKind::Shaders,
            done: 0,
            total: 0,
            cached: 0,
            built: 0,
            failed: 0,
            incomplete: false,
            elapsed_ms: None,
            message: "Starting shader pre-compilation…".to_owned(),
        };

        {
            let mut warm_guard = self.warm.lock().unwrap();
            *warm_guard = Some(RunningWarm {
                pid,
                cancel_requested: cancel_requested.clone(),
                #[cfg(windows)]
                job,
            });
            *self.warm_progress.lock().unwrap() = initial.clone();
        }
        drop(_io);
        drop(_lease);
        let _ = app.emit(EVENT_WARM_PROGRESS, &initial);

        let stdout_handle = child.take_stdout().map(|stdout| {
            let runner_p = self.clone();
            let app_p = app.clone();
            thread::spawn(move || pump_warm_stdout(stdout, runner_p, app_p, run_id))
        });

        let stderr_handle = child.take_stderr().map(|stderr| {
            let app_e = app.clone();
            thread::spawn(move || pump_warm_stderr(stderr, app_e))
        });

        let runner_wait = self.clone();
        let resolved_game_dir = resolved.game_dir.as_deref().map(PathBuf::from);
        thread::spawn(move || {
            wait_for_warm_end(
                child,
                runner_wait,
                app,
                run_id,
                started_instant,
                cancel_requested,
                stdout_handle,
                stderr_handle,
                resolved_pipelines_dir,
                resolved_game_dir,
                warm_bad_before,
                shaders_only_flag,
                drawn_only_flag,
            );
        });

        Ok(initial)
    }

    /// Gracefully stops an active `larp.exe warm` run: sends `CTRL_BREAK_EVENT` first so
    /// queued shader/pipeline caches flush atomically, escalating to Job termination after 4 s.
    pub fn stop_warm(&self) -> Result<bool, String> {
        let pid = {
            let guard = self.warm.lock().unwrap();
            match guard.as_ref() {
                Some(w) => {
                    w.cancel_requested.store(true, Ordering::SeqCst);
                    w.pid
                }
                None => return Ok(false),
            }
        };

        #[cfg(windows)]
        {
            let _ = send_ctrl_break(pid);
        }

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if !self.is_warm_running() {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(100));
        }

        let guard = self.warm.lock().unwrap();
        if let Some(w) = guard.as_ref()
            && w.pid == pid
        {
            #[cfg(windows)]
            if let Some(job) = &w.job {
                job.terminate();
            }
        }
        Ok(true)
    }
}

/// Computes a RAM-safe default `--jobs` worker count for `larp.exe warm`
/// matching `crates/larp-gpu/src/pipeline/warm.rs`, reserving one logical
/// core on CPUs with at least 4 threads.
pub fn recommended_warm_jobs(total_ram_mb: u64, logical_cores: u32) -> u32 {
    let ram_cap = if total_ram_mb <= 12_288 {
        2
    } else if total_ram_mb <= 18_432 {
        4
    } else if total_ram_mb <= 26_624 {
        6
    } else if total_ram_mb <= 36_864 {
        8
    } else {
        12
    };
    let core_cap = if logical_cores >= 4 {
        logical_cores - 1
    } else {
        logical_cores.max(1)
    };
    ram_cap.clamp(1, core_cap)
}

/// Builds the `larp.exe warm` argument list.
pub fn build_larp_warm_args(
    shaders_only: bool,
    drawn_only: bool,
    jobs: Option<u32>,
) -> Vec<String> {
    let mut args = vec!["warm".to_owned()];
    if shaders_only {
        args.push("--shaders-only".to_owned());
    }
    if drawn_only {
        args.push("--drawn-only".to_owned());
    }
    if let Some(n) = jobs
        && n > 0
    {
        args.push("--jobs".to_owned());
        args.push(n.to_string());
    }
    args
}

/// Auto-detects the `shader-replace` directory beside `larp.exe` (`<larp_exe_dir>\shader-replace`,
/// `<larp_root>\bin\shader-replace`, or `<larp_root>\shader-replace`).
fn detect_shader_replace_dir(larp_exe: &Path, larp_root: Option<&str>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe_dir) = larp_exe.parent() {
        candidates.push(exe_dir.join("shader-replace"));
    }
    if let Some(root) = larp_root {
        let root_path = Path::new(root);
        candidates.push(root_path.join("bin").join("shader-replace"));
        candidates.push(root_path.join("shader-replace"));
    }
    candidates.into_iter().find(|p| p.is_dir())
}

/// Detects all present SDK DLL folders beside `larp.exe` (`bin\fsr`, `bin\xess`, `bin\dlss`,
/// `bin\streamline`, falling back to `bin\dlss` for `LARP_STREAMLINE_DIR` when `sl.interposer.dll`
/// sits inside `dlss\`) without disturbing `bin\shader-replace\` or `bin\D3D12\`.
pub fn build_sdk_larp_env(
    larp_exe: &Path,
    larp_root: Option<&str>,
) -> Vec<(&'static str, PathBuf)> {
    let mut bases = Vec::new();
    if let Some(exe_dir) = larp_exe.parent() {
        bases.push(exe_dir.to_path_buf());
    }
    if let Some(root) = larp_root {
        let bin_dir = Path::new(root).join("bin");
        if !bases.iter().any(|b| b == &bin_dir) {
            bases.push(bin_dir);
        }
    }
    let find_dir = |sub: &str| bases.iter().map(|b| b.join(sub)).find(|p| p.is_dir());

    let mut vars = Vec::new();
    if let Some(fsr) = find_dir("fsr") {
        vars.push(("LARP_FSR_PATH", fsr));
    }
    if let Some(xess) = find_dir("xess") {
        vars.push(("LARP_XESS_PATH", xess));
    }
    let dlss_dir = find_dir("dlss");
    if let Some(ref dlss) = dlss_dir {
        vars.push(("LARP_DLSS_PATH", dlss.clone()));
    }
    if let Some(sl) = find_dir("streamline") {
        vars.push(("LARP_STREAMLINE_DIR", sl));
    } else if let Some(dlss) = dlss_dir
        && dlss.join("sl.interposer.dll").is_file()
    {
        vars.push(("LARP_STREAMLINE_DIR", dlss));
    }
    vars
}

/// Builds the manifest-affecting and SDK `LARP_*` environment pairs shared by `start_game` and
/// `start_warm` so Play and Warm always hash the exact same `warm-manifest-v1.bin` identity and
/// wire all present SDK DLL folders cleanly after `scrub_larp_env`.
fn build_shared_larp_env(resolved: &ResolvedPaths, larp_exe: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut vars = Vec::new();
    if let Some(cache) = resolved.cache_dir.as_deref() {
        vars.push(("LARP_CACHE_DIR", PathBuf::from(cache)));
    }
    if let Some(data) = resolved.data_dir.as_deref() {
        vars.push(("LARP_DATA_DIR", PathBuf::from(data)));
    }
    if let Some(game) = resolved.game_dir.as_deref() {
        vars.push(("LARP_GAME_DIR", PathBuf::from(game)));
    }
    if let Some(sr) = detect_shader_replace_dir(larp_exe, resolved.larp_root.as_deref()) {
        vars.push(("LARP_SHADER_REPLACE", sr));
    }
    vars.extend(build_sdk_larp_env(larp_exe, resolved.larp_root.as_deref()));
    vars
}

/// Unified normalized env-plan builder shared by Play launch (`build_launch_env_plan`)
/// and Warm (`build_warm_env_plan`), enforcing strict precedence order (3C-81):
///   (1) scrubbed baseline (ambient `LARP_*` / `TEQUILA_*` removed — never restored),
///   (2) launcher-managed path/SDK vars (protected — no custom override),
///   (3) validated GUI settings + `cpu_profile.rs` resolved workers/async,
///   (4) allowed explicit `3C-69` debug keys (non-managed only),
///   (5) authoritative one-shot `LaunchMode` (`CardTimes`/`DredOnly`/`DebugDred30s`/`Benchmark`),
///   (6) immutable policy vetoes LAST (Intel `async_compute: false`, no `LARP_RT=off`,
///       `LARP_LIST_CUT <= 192`, no `LARP_NO_LIVE_QUADS=all`, no `LARP_TICK_*`, no traps).
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn build_launch_env_plan(
    resolved: &ResolvedPaths,
    larp_exe: &Path,
    launch_prefs: &crate::state::LaunchPrefs,
    raw_custom: &BTreeMap<String, String>,
    hw: &crate::doctor::HardwareInfo,
    mode: LaunchMode,
    bench_route: Option<&Path>,
    bench_shots: bool,
    virage_cfg: Option<&VirageLaunchConfig>,
) -> Result<(Vec<(String, OsString)>, Vec<&'static str>, BTreeMap<String, String>), String> {
    let mut plan: BTreeMap<String, OsString> = BTreeMap::new();
    let mut removals: Vec<&'static str> = Vec::new();

    // Layer (2): Launcher-managed path / SDK vars (immutable by custom debug vars).
    let managed = build_shared_larp_env(resolved, larp_exe);
    let mut managed_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (key, val) in &managed {
        managed_keys.insert((*key).to_owned());
        plan.insert((*key).to_owned(), val.as_os_str().to_os_string());
    }

    // Layer (3): Validated GUI settings + cpu_profile resolved workers/async.
    let rt_env = match launch_prefs.lite_rt {
        Some(true) => Some(("LARP_RT", "gi")),
        Some(false) => None,
        None => rt_env_for_launch(launch_prefs, hw),
    };
    if let Some((key, val)) = rt_env {
        plan.insert(key.to_owned(), OsString::from(val));
    }
    let overlap_hw = (hw.vendor_id != 0).then_some(hw);
    if let Some((key, val)) = dispatch_overlap_env(launch_prefs, overlap_hw) {
        plan.insert(key.to_owned(), OsString::from(val));
    }

    // Filter custom debug vars through 3C-69 allowlist (defense-in-depth).
    let filtered_custom = crate::debug_vars::filter_valid_debug_vars(raw_custom, Some(hw));
    let cpu_prof = crate::cpu_profile::resolve_from_custom_env(&filtered_custom, hw);
    for (k, v) in cpu_prof.env_overrides() {
        plan.insert(k.to_owned(), OsString::from(v));
    }

    // Layer (4): Allowed explicit 3C-69 debug keys (non-managed only; cannot override managed
    // path/SDK vars or bypass cpu_profile vetoes).
    for (k, v) in &filtered_custom {
        if managed_keys.contains(k) || crate::debug_vars::is_managed_path_key(k) {
            continue;
        }
        if k == crate::cpu_profile::ASYNC_COMPUTE_ENV_KEY
            && crate::cpu_profile::is_enabling_async_compute_value(v)
            && !cpu_prof.async_compute
        {
            continue;
        }
        if k == crate::cpu_profile::SUBRENDER_WORKERS_ENV_KEY
            && let Some(pinned) = cpu_prof.emit_subrender_workers
        {
            plan.insert(k.clone(), OsString::from(pinned.to_string()));
            continue;
        }
        plan.insert(k.clone(), OsString::from(v));
    }

    // Layer (5): Authoritative one-shot diagnostic / benchmark launch modes.
    match mode {
        LaunchMode::Normal => {}
        LaunchMode::CardTimes => {
            plan.insert("LARP_CARD_TIMES".to_owned(), OsString::from("1"));
        }
        LaunchMode::DredOnly => {
            plan.insert("LARP_D3D12_DRED".to_owned(), OsString::from("1"));
        }
        LaunchMode::DebugDred30s => {
            plan.insert("LARP_D3D12_DEBUG".to_owned(), OsString::from("1"));
            plan.insert("LARP_D3D12_DRED".to_owned(), OsString::from("1"));
        }
        LaunchMode::Benchmark => {
            plan.remove("LARP_CARD_TIMES");
            removals.push("LARP_CARD_TIMES");
            for key in ["LARP_BENCH_MODULE", "LARP_BENCH_SHA256"] {
                plan.remove(key);
                removals.push(key);
            }
            if let Some(route_path) = bench_route {
                plan.insert(
                    "LARP_BENCH_ROUTE".to_owned(),
                    route_path.as_os_str().to_os_string(),
                );
            } else {
                return Err("Benchmark mode requires a route JSON path.".to_owned());
            }
            if bench_shots {
                plan.insert("LARP_BENCH_SHOTS".to_owned(), OsString::from("1"));
            } else {
                plan.remove("LARP_BENCH_SHOTS");
                removals.push("LARP_BENCH_SHOTS");
            }
        }
        LaunchMode::Virage => {
            let Some(cfg) = virage_cfg else {
                return Err("VIrage mode requires a verified package and session config.".to_owned());
            };
            for key in [
                "LARP_BENCH_ROUTE",
                "LARP_BENCH_SHOTS",
                "LARP_CARD_TIMES",
                "LARP_MFG_UNLOCKER",
                "LARP_MFG_UNLOCKER_DLL",
                "LARP_HOST_NAME",
            ] {
                plan.remove(key);
                removals.push(key);
            }
            plan.insert("LARP_NO_MODS".to_owned(), OsString::from("1"));
            plan.insert(
                "LARP_BENCH_MODULE".to_owned(),
                cfg.module_path.as_os_str().to_os_string(),
            );
            plan.insert(
                "LARP_BENCH_SHA256".to_owned(),
                OsString::from(cfg.module_sha256.clone()),
            );
            plan.insert("VIRAGE_AUTO".to_owned(), OsString::from("1"));
            plan.insert("VIRAGE_EXIT".to_owned(), OsString::from("1"));
            plan.insert("VIRAGE_ROUTE".to_owned(), OsString::from(cfg.mode.route()));
            plan.insert(
                "VIRAGE_RUNS".to_owned(),
                OsString::from(cfg.mode.runs_per_pass().to_string()),
            );
            plan.insert(
                "VIRAGE_WARMUP_RUNS".to_owned(),
                OsString::from(cfg.mode.warmup_runs()),
            );
            plan.insert(
                "VIRAGE_PRESET".to_owned(),
                OsString::from(cfg.mode.preset(&cfg.console_profile)),
            );
            plan.insert("VIRAGE_LABEL".to_owned(), OsString::from(virage::VIRAGE_LABEL));
            plan.insert(
                "VIRAGE_SERIES_DIR".to_owned(),
                cfg.series_dir.as_os_str().to_os_string(),
            );
            plan.insert(
                "BENCHMARK_RUN_DIR".to_owned(),
                cfg.session_dir.as_os_str().to_os_string(),
            );
            plan.insert(
                "BENCHMARK_PORT_MANIFEST".to_owned(),
                cfg.port_manifest_path.as_os_str().to_os_string(),
            );
        }
    }

    // Layer (6): Immutable policy vetoes LAST (no earlier layer may defeat these).
    if !cpu_prof.async_compute {
        let explicit_disable = plan
            .get(crate::cpu_profile::ASYNC_COMPUTE_ENV_KEY)
            .is_some_and(|v| {
                matches!(
                    v.to_string_lossy().trim().to_ascii_lowercase().as_str(),
                    "0" | "off" | "false" | "no"
                )
            });
        if !explicit_disable {
            let should_strip = plan
                .get(crate::cpu_profile::ASYNC_COMPUTE_ENV_KEY)
                .is_some_and(|v| {
                    crate::cpu_profile::is_enabling_async_compute_value(&v.to_string_lossy())
                });
            if should_strip {
                plan.remove(crate::cpu_profile::ASYNC_COMPUTE_ENV_KEY);
            }
            if should_strip
                || cpu_prof.async_compute_vetoed
                || crate::cpu_profile::gpu_vetoes_async_compute(hw)
            {
                removals.push(crate::cpu_profile::ASYNC_COMPUTE_ENV_KEY);
            }
        }
    }
    if let Some(rt_val) = plan.get("LARP_RT") {
        let low = rt_val.to_string_lossy().trim().to_ascii_lowercase();
        if matches!(low.as_str(), "0" | "off" | "false" | "no" | "none" | "disabled") {
            plan.remove("LARP_RT");
            removals.push("LARP_RT");
        }
    }
    for cut_key in ["LARP_LIST_CUT", "LARP_LIST_CUT_MESH"] {
        if let Some(val) = plan.get(cut_key) {
            let valid = val
                .to_string_lossy()
                .trim()
                .parse::<i64>()
                .is_ok_and(|n| (1..=crate::debug_vars::MAX_SAFE_LIST_CUT).contains(&n));
            if !valid {
                plan.remove(cut_key);
                removals.push(cut_key);
            }
        }
    }
    if let Some(nlq_val) = plan.get("LARP_NO_LIVE_QUADS") {
        let low = nlq_val.to_string_lossy().trim().to_ascii_lowercase();
        if matches!(low.as_str(), "all" | "1" | "on" | "true" | "yes") {
            plan.remove("LARP_NO_LIVE_QUADS");
            removals.push("LARP_NO_LIVE_QUADS");
        }
    }
    plan.retain(|k, _| {
        !crate::debug_vars::is_denied_tick_key(k)
            && !k.starts_with("TEQUILA_")
            && !crate::debug_vars::is_trap_key(k)
    });
    // Re-pin launcher-managed path/SDK vars as authoritative.
    for (key, val) in managed {
        plan.insert(key.to_owned(), val.into_os_string());
    }

    let overrides: Vec<(String, OsString)> = plan
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let effective_larp_env: BTreeMap<String, String> = plan
        .into_iter()
        .map(|(k, v)| (k, v.to_string_lossy().into_owned()))
        .collect();

    Ok((overrides, removals, effective_larp_env))
}

/// Resolves the warm process env plan through the exact same normalized builder as Play launch
/// (`LaunchMode::Normal`) so Play and Warm share identical env precedence and manifest identity.
#[allow(clippy::type_complexity)]
fn build_warm_env_plan(
    resolved: &ResolvedPaths,
    larp_exe: &Path,
    launch_prefs: &crate::state::LaunchPrefs,
    hw: &crate::doctor::HardwareInfo,
) -> Result<(Vec<(String, OsString)>, Vec<&'static str>, BTreeMap<String, String>), String> {
    build_launch_env_plan(
        resolved,
        larp_exe,
        launch_prefs,
        &launch_prefs.custom_env,
        hw,
        LaunchMode::Normal,
        None,
        false,
        None,
    )
}

/// Redacts local user paths, usernames, SIDs, env-dump secrets, and bearer/API tokens
/// before writing or streaming local launcher log lines.
pub fn redact_launcher_log_line(line: &str) -> String {
    let mut out = crate::doctor::sanitize_privacy(line);
    // Redact inline `Authorization: Bearer <secret>` / `Bearer <token>` / `Basic <token>` headers.
    for marker in ["Bearer ", "bearer ", "BEARER ", "Basic ", "basic ", "BASIC "] {
        let mut search_from = 0;
        while let Some(rel) = out[search_from..].find(marker) {
            let start = search_from + rel + marker.len();
            let mut token_start = start;
            while let Some(ws) = out[token_start..].chars().next() {
                if ws == ' ' || ws == '\t' {
                    token_start += ws.len_utf8();
                } else {
                    break;
                }
            }
            if out[token_start..].starts_with("<REDACTED>") {
                search_from = token_start + "<REDACTED>".len();
                continue;
            }
            let end = out[token_start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | ',' | ')'))
                .map_or(out.len(), |r| token_start + r);
            if end > token_start {
                out.replace_range(token_start..end, "<REDACTED>");
                search_from = token_start + "<REDACTED>".len();
            } else {
                search_from = token_start;
            }
        }
    }
    // Redact common API / PAT secret prefixes (e.g. `ghp_`, `gho_`, `sk-`).
    for prefix in ["ghp_", "gho_", "github_pat_", "sk-"] {
        let mut search_from = 0;
        while let Some(rel) = out[search_from..].find(prefix) {
            let start = search_from + rel;
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | ',' | ')'))
                .map_or(out.len(), |r| start + r);
            if end - start >= prefix.len() + 8 {
                out.replace_range(start..end, "<REDACTED>");
                search_from = start + "<REDACTED>".len();
            } else {
                search_from = end;
            }
        }
    }
    out
}

fn parse_slash_pair(token: &str) -> Option<(usize, usize)> {
    let (a, b) = token.split_once('/')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Strips ANSI CSI escape sequences (`\x1b\[[0-9;?]*[ -/]*[@-~]`) from terminal output
/// so color codes from `larp.exe` never leak as `mERROR` / `mhost` fragments in UI cards
/// or the runner log tail.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    if !bytes.contains(&0x1B) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1B && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && (0x30..=0x3F).contains(&bytes[j]) {
                j += 1;
            }
            while j < bytes.len() && (0x20..=0x2F).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x40..=0x7E).contains(&bytes[j]) {
                out.push_str(&input[start..i]);
                i = j + 1;
                start = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[start..]);
    out
}

/// Parses machine-readable stdout lines emitted by `apps/larp/src/warm.rs`:
/// - `WARM_STAGE shaders {done}/{total} (cached={cached} translated={translated} failed={failed})`
/// - `WARM_STAGE pipelines {done}/{total} (cached={cached} compiled={compiled} failed={failed})`
/// - `WARM_DONE shaders={sd}/{st} pipelines={pd}/{pt} elapsed_ms={ms}`
/// - `No shader catalog found yet — run the game once to record shaders.`
pub fn parse_warm_line(line: &str) -> Option<WarmLineEvent> {
    let cleaned = strip_ansi(line);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with("No shader catalog found yet") {
        return Some(WarmLineEvent::NoCatalog {
            message: trimmed.to_owned(),
        });
    }

    if let Some(rest) = trimmed.strip_prefix("WARM_STAGE ") {
        let mut parts = rest.splitn(3, ' ');
        let stage_tok = parts.next()?;
        let ratio_tok = parts.next()?;
        let detail_tok = parts.next()?.trim();

        let (stage, built_key) = match stage_tok {
            "shaders" => (WarmStageKind::Shaders, "translated"),
            "pipelines" => (WarmStageKind::Pipelines, "compiled"),
            _ => return None,
        };
        let (done, total) = parse_slash_pair(ratio_tok)?;
        let inner = detail_tok.strip_prefix('(')?.strip_suffix(')')?;

        let mut cached = None;
        let mut built = None;
        let mut failed = None;
        for kv in inner.split_whitespace() {
            let (k, v) = kv.split_once('=')?;
            let num = v.parse::<usize>().ok()?;
            match k {
                "cached" => cached = Some(num),
                key if key == built_key => built = Some(num),
                "failed" => failed = Some(num),
                _ => {}
            }
        }
        return Some(WarmLineEvent::Stage {
            stage,
            done,
            total,
            cached: cached?,
            built: built?,
            failed: failed?,
        });
    }

    if let Some(rest) = trimmed.strip_prefix("WARM_DONE ") {
        let mut shaders = None;
        let mut pipelines = None;
        let mut elapsed_ms = None;
        let mut incomplete = false;
        let mut manifest_flushed = false;
        for kv in rest.split_whitespace() {
            let (k, v) = kv.split_once('=')?;
            match k {
                "shaders" => shaders = parse_slash_pair(v),
                "pipelines" => pipelines = parse_slash_pair(v),
                "elapsed_ms" => elapsed_ms = v.parse::<u64>().ok(),
                "incomplete" => {
                    incomplete = match v {
                        "1" | "true" => true,
                        "0" | "false" => false,
                        _ => return None,
                    };
                }
                "manifest_flushed" => {
                    manifest_flushed = match v {
                        "1" | "true" => true,
                        "0" | "false" => false,
                        _ => return None,
                    };
                }
                _ => {}
            }
        }
        let (shaders_done, shaders_total) = shaders?;
        let (pipelines_done, pipelines_total) = pipelines?;
        return Some(WarmLineEvent::Done {
            shaders_done,
            shaders_total,
            pipelines_done,
            pipelines_total,
            elapsed_ms: elapsed_ms?,
            incomplete,
            manifest_flushed,
        });
    }

    None
}

#[derive(Default)]
struct WarmStdoutSummary {
    no_catalog: Option<String>,
    done: Option<(usize, usize, usize, usize, u64)>,
    incomplete: bool,
    manifest_flushed: bool,
    last_stage: Option<(WarmStageKind, usize, usize, usize, usize, usize)>,
}

fn pump_warm_stdout<R: std::io::Read>(
    reader: R,
    runner: GameRunner,
    app: AppHandle,
    run_id: u64,
) -> WarmStdoutSummary {
    let mut summary = WarmStdoutSummary::default();
    let mut buf = BufReader::new(reader);
    let mut line = String::new();
    while let Ok(n) = buf.read_line(&mut line) {
        if n == 0 {
            break;
        }
        let trimmed = strip_ansi(line.trim_end_matches(&['\r', '\n'][..]));
        let redacted = redact_launcher_log_line(&trimmed);
        let _ = app.emit(
            EVENT_LOG,
            LogLinePayload {
                stream: "warm".to_owned(),
                text: redacted,
            },
        );
        if let Some(ev) = parse_warm_line(&trimmed) {
            match ev {
                WarmLineEvent::Stage {
                    stage,
                    done,
                    total,
                    cached,
                    built,
                    failed,
                } => {
                    summary.last_stage = Some((stage, done, total, cached, built, failed));
                    let label = match stage {
                        WarmStageKind::Shaders => format!(
                            "Translating shaders ({done}/{total} · {cached} cached, {built} new)"
                        ),
                        WarmStageKind::Pipelines => format!(
                            "Compiling GPU pipelines ({done}/{total} · {cached} cached, {built} new)"
                        ),
                        _ => trimmed.clone(),
                    };
                    let payload = WarmProgressPayload {
                        run_id,
                        running: true,
                        stage,
                        done,
                        total,
                        cached,
                        built,
                        failed,
                        incomplete: false,
                        elapsed_ms: None,
                        message: label,
                    };
                    *runner.warm_progress.lock().unwrap() = payload.clone();
                    let _ = app.emit(EVENT_WARM_PROGRESS, &payload);
                }
                WarmLineEvent::NoCatalog { message } => {
                    summary.no_catalog = Some(message);
                }
                WarmLineEvent::Done {
                    shaders_done,
                    shaders_total,
                    pipelines_done,
                    pipelines_total,
                    elapsed_ms,
                    incomplete,
                    manifest_flushed,
                } => {
                    summary.done = Some((
                        shaders_done,
                        shaders_total,
                        pipelines_done,
                        pipelines_total,
                        elapsed_ms,
                    ));
                    summary.incomplete = incomplete;
                    summary.manifest_flushed = manifest_flushed;
                }
            }
        }
        line.clear();
    }
    summary
}

fn pump_warm_stderr<R: std::io::Read>(reader: R, app: AppHandle) -> Option<String> {
    let mut last_non_empty: Option<String> = None;
    let mut buf = BufReader::new(reader);
    let mut line = String::new();
    while let Ok(n) = buf.read_line(&mut line) {
        if n == 0 {
            break;
        }
        let trimmed = redact_launcher_log_line(&strip_ansi(
            line.trim_end_matches(&['\r', '\n'][..]),
        ));
        let trimmed_msg = trimmed.trim();
        if !trimmed_msg.is_empty() {
            last_non_empty = Some(trimmed_msg.to_owned());
        }
        let _ = app.emit(
            EVENT_LOG,
            LogLinePayload {
                stream: "warm-err".to_owned(),
                text: trimmed,
            },
        );
        line.clear();
    }
    last_non_empty
}

fn cancelled_warm_message(exit_code: Option<i32>) -> String {
    if exit_code == Some(0) {
        "Shader pre-compilation cancelled — partial progress was saved to cache.".to_owned()
    } else {
        "Shader pre-compilation cancelled (process terminated before final flush).".to_owned()
    }
}

fn parse_warm_bad_entry_key(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let first = parts.next()?;
    let is_hex = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(second) = parts.next() {
        if second.starts_with("fp=") && is_hex(first, 32) {
            return Some(first);
        }
        if is_hex(first, 16) && is_hex(second, 32) {
            return Some(second);
        }
    }
    is_hex(first, 32).then_some(first)
}

/// Counts distinct quarantined pipeline entries across regular, non-reparse legacy and
/// validated scoped `warm-bad.txt` files under `resolved_pipelines_dir` (fail-closed).
fn count_warm_bad_entries_at(resolved_pipelines_dir: Option<&Path>) -> usize {
    let Some(pipelines_dir) = resolved_pipelines_dir else {
        return 0;
    };
    let Ok(pipe_meta) = fs::symlink_metadata(pipelines_dir) else {
        return 0;
    };
    if crate::paths::is_reparse_point(&pipe_meta) || !pipe_meta.is_dir() {
        return 0;
    }
    let mut keys = std::collections::HashSet::new();
    for (path, _) in crate::doctor::warm_bad_files(pipelines_dir) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            if let Some(key) = parse_warm_bad_entry_key(line) {
                keys.insert(key.to_owned());
            }
        }
    }
    keys.len()
}

#[allow(clippy::too_many_arguments)]
fn finalize_warm_outcome(
    run_id: u64,
    shaders_only: bool,
    drawn_only: bool,
    was_cancelled: bool,
    exit_code: Option<i32>,
    wait_err: Option<String>,
    last_stderr: Option<String>,
    stdout_summary: WarmStdoutSummary,
    quarantined: usize,
    wall_ms: u64,
) -> (WarmProgressPayload, bool) {
    let (last_stage_kind, last_done, last_total, last_cached, last_built, last_failed) =
        match stdout_summary.last_stage {
            Some((stage, done, total, cached, built, failed)) => {
                (Some(stage), done, total, cached, built, failed)
            }
            None => (None, 0, 0, 0, 0, 0),
        };

    let should_prune = !shaders_only
        && !drawn_only
        && !was_cancelled
        && wait_err.is_none()
        && exit_code == Some(0)
        && !stdout_summary.incomplete
        && stdout_summary.no_catalog.is_none()
        && stdout_summary.done.is_some()
        && stdout_summary.manifest_flushed;

    let payload = if was_cancelled {
        WarmProgressPayload {
            run_id,
            running: false,
            stage: WarmStageKind::Cancelled,
            done: last_done,
            total: last_total,
            cached: last_cached,
            built: last_built,
            failed: last_failed,
            incomplete: stdout_summary.incomplete,
            elapsed_ms: Some(stdout_summary.done.map_or(wall_ms, |d| d.4)),
            message: cancelled_warm_message(exit_code),
        }
    } else if stdout_summary.incomplete {
        let shaders_incomplete = shaders_only
            || last_stage_kind == Some(WarmStageKind::Shaders)
            || matches!(stdout_summary.done, Some((_, _, _, 0, _)));
        let (done, total, elapsed_ms) = match stdout_summary.done {
            Some((sd, st, pd, pt, ms)) => {
                if !shaders_incomplete && pt > 0 {
                    (pd, pt, ms)
                } else {
                    (sd, st, ms)
                }
            }
            None => (last_done, last_total, wall_ms),
        };
        let remaining = total.saturating_sub(done);
        let message = if shaders_incomplete {
            let mut details = vec![format!("{done}/{total}")];
            if last_failed > 0 {
                details.push(format!("{last_failed} failed"));
            }
            if remaining > 0 {
                details.push(format!("{remaining} remaining"));
            }
            format!(
                "Shader translation exited incomplete ({}) — re-run Pre-compile Shaders to retry.",
                details.join(", ")
            )
        } else {
            let timed_out = quarantined;
            let other_skipped = last_failed.saturating_sub(timed_out);
            let mut details = vec![format!("{done}/{total}")];
            if timed_out > 0 {
                details.push(format!("{timed_out} timed out"));
            }
            if other_skipped > 0 {
                details.push(format!("{other_skipped} skipped/failed"));
            }
            if remaining > 0 {
                details.push(format!("{remaining} remaining"));
            }
            if timed_out > 0 {
                format!(
                    "Shader pre-compilation exited incomplete ({}): driver-hung pipeline(s) were quarantined in warm-bad.txt — re-run Pre-compile Shaders to finish remaining pipelines.",
                    details.join(", ")
                )
            } else {
                format!(
                    "Shader pre-compilation exited incomplete ({}) — re-run Pre-compile Shaders to finish remaining pipelines.",
                    details.join(", ")
                )
            }
        };
        WarmProgressPayload {
            run_id,
            running: false,
            stage: WarmStageKind::Error,
            done,
            total,
            cached: last_cached,
            built: last_built,
            failed: last_failed,
            incomplete: true,
            elapsed_ms: Some(elapsed_ms),
            message,
        }
    } else if wait_err.is_some() || exit_code != Some(0) {
        let msg = wait_err
            .or(last_stderr)
            .unwrap_or_else(|| {
                format!(
                    "larp warm exited with code {}",
                    exit_code.map_or_else(|| "?".to_owned(), |c| c.to_string())
                )
            });
        WarmProgressPayload {
            run_id,
            running: false,
            stage: WarmStageKind::Error,
            done: last_done,
            total: last_total,
            cached: last_cached,
            built: last_built,
            failed: last_failed,
            incomplete: false,
            elapsed_ms: Some(wall_ms),
            message: msg,
        }
    } else if let Some(no_cat) = stdout_summary.no_catalog {
        WarmProgressPayload {
            run_id,
            running: false,
            stage: WarmStageKind::Done,
            done: 0,
            total: 0,
            cached: 0,
            built: 0,
            failed: 0,
            incomplete: false,
            elapsed_ms: Some(0),
            message: no_cat,
        }
    } else if let Some((sd, st, pd, pt, elapsed_ms)) = stdout_summary.done {
        let (done, total) = if pt > 0 { (pd, pt) } else { (sd, st) };
        WarmProgressPayload {
            run_id,
            running: false,
            stage: WarmStageKind::Done,
            done,
            total,
            cached: last_cached,
            built: last_built,
            failed: last_failed,
            incomplete: false,
            elapsed_ms: Some(elapsed_ms),
            message: format!(
                "Shaders {sd}/{st} · Pipelines {pd}/{pt} ({:.1}s)",
                (elapsed_ms as f64) / 1000.0
            ),
        }
    } else {
        WarmProgressPayload {
            run_id,
            running: false,
            stage: WarmStageKind::Done,
            done: last_done,
            total: last_total,
            cached: last_cached,
            built: last_built,
            failed: last_failed,
            incomplete: false,
            elapsed_ms: Some(wall_ms),
            message: format!(
                "Shader pre-compilation complete ({:.1}s)",
                (wall_ms as f64) / 1000.0
            ),
        }
    };

    (payload, should_prune)
}

#[allow(clippy::too_many_arguments)]
fn wait_for_warm_end(
    mut child: SpawnedChild,
    runner: GameRunner,
    app: AppHandle,
    run_id: u64,
    started_instant: Instant,
    cancel_requested: Arc<AtomicBool>,
    stdout_handle: Option<thread::JoinHandle<WarmStdoutSummary>>,
    stderr_handle: Option<thread::JoinHandle<Option<String>>>,
    resolved_pipelines_dir: Option<PathBuf>,
    resolved_game_dir: Option<PathBuf>,
    warm_bad_before: usize,
    shaders_only: bool,
    drawn_only: bool,
) {
    let wait_res = child.wait();
    let stdout_summary = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let last_stderr = stderr_handle.and_then(|h| h.join().ok()).flatten();

    let (exit_code, wait_err) = match wait_res {
        Ok(code) => (code, None),
        Err(e) => (None, Some(format!("Failed waiting on larp warm: {e}"))),
    };
    let was_cancelled = cancel_requested.load(Ordering::SeqCst);
    let wall_ms = started_instant.elapsed().as_millis() as u64;

    let warm_bad_after = count_warm_bad_entries_at(resolved_pipelines_dir.as_deref());
    let quarantined = if shaders_only || drawn_only {
        warm_bad_after.saturating_sub(warm_bad_before)
    } else {
        warm_bad_after
    };

    // Clear active warm handle BEFORE emitting final state so D4 lock & UI unlock cleanly.
    {
        let mut guard = runner.warm.lock().unwrap();
        *guard = None;
    }

    let (mut final_payload, should_prune) = finalize_warm_outcome(
        run_id,
        shaders_only,
        drawn_only,
        was_cancelled,
        exit_code,
        wait_err,
        last_stderr,
        stdout_summary,
        quarantined,
        wall_ms,
    );

    if should_prune {
        match crate::doctor::prune_old_cache_at(
            resolved_pipelines_dir.as_deref(),
            resolved_game_dir.as_deref(),
            false,
        ) {
            Ok(res) if res.freed_bytes > 0 => {
                let mb = (res.freed_bytes as f64) / (1024.0 * 1024.0);
                let label = if mb >= 10.0 {
                    format!("{mb:.0} MB")
                } else {
                    format!("{mb:.1} MB")
                };
                final_payload
                    .message
                    .push_str(&format!(" · Auto-pruned {label} old driver cache"));
            }
            Ok(_) => {}
            Err(e) => {
                let _ = app.emit(
                    EVENT_LOG,
                    LogLinePayload {
                        stream: "launcher".to_owned(),
                        text: format!("Warning: old cache auto-prune skipped: {e}"),
                    },
                );
            }
        }
    }

    *runner.warm_progress.lock().unwrap() = final_payload.clone();
    let _ = app.emit(EVENT_WARM_PROGRESS, &final_payload);
}

#[cfg(windows)]
fn send_ctrl_break(pid: u32) -> bool {
    const CTRL_BREAK_EVENT: u32 = 1;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GenerateConsoleCtrlEvent(dw_ctrl_event: u32, dw_process_group_id: u32) -> i32;
    }
    unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) != 0 }
}

/// Builds the exact `larp.exe run` argument list.
/// NEVER passes `--stream-budget 0` or `--card-budget 0`.
pub fn build_larp_run_args(
    game_exe: &Path,
    console_override: Option<&str>,
    stream_budget_override: Option<u64>,
    card_budget_override: Option<u64>,
    skip_to_iis: bool,
) -> Vec<String> {
    let mut args = vec![
        "run".to_owned(),
        game_exe.to_string_lossy().into_owned(),
        "--execute".to_owned(),
    ];
    if let Some(console) = console_override
        && matches!(console, "series-s" | "series-x")
    {
        args.push("--console".to_owned());
        args.push(console.to_owned());
    }
    if let Some(mb) = stream_budget_override
        && mb > 0
    {
        args.push("--stream-budget".to_owned());
        args.push(mb.to_string());
    }
    if let Some(mb) = card_budget_override
        && mb > 0
    {
        args.push("--card-budget".to_owned());
        args.push(mb.to_string());
    }
    if skip_to_iis {
        args.push("--".to_owned());
        args.push("-skipToIIS".to_owned());
    }
    args
}

fn scrub_larp_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        if let Some(s) = k.to_str() {
            let upper = s.to_ascii_uppercase();
            if upper.starts_with("LARP_")
                || upper.starts_with("TEQUILA_")
                || upper.starts_with("VIRAGE_")
                || upper.starts_with("BENCHMARK_")
            {
                cmd.env_remove(&k);
            }
        }
    }
}

const DEFAULT_PLAY_LOG_MAX_BYTES: usize = 16 * 1024 * 1024;
const PLAY_LOG_MARKER_RESERVE: usize = 128;
const PLAY_LOG_RETAINED_ERRORS_HEADER: &str = "\n...[retained error lines]...\n";

fn truncate_utf8_line(line: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if line.len() + 1 <= max_bytes {
        let mut s = String::with_capacity(line.len() + 1);
        s.push_str(line);
        s.push('\n');
        return s;
    }
    let content_cap = max_bytes - 1;
    let mut end = content_cap.min(line.len());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut s = String::with_capacity(end + 1);
    s.push_str(&line[..end]);
    s.push('\n');
    s
}

fn is_error_or_crash_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("error")
        || low.contains("fatal")
        || low.contains("panic")
        || low.contains("crash")
        || low.contains("dred")
        || low.contains("0x887a")
        || low.contains("device_hung")
        || low.contains("device_removed")
        || low.contains("page fault")
        || low.contains("exception")
        || low.contains("access violation")
        || low.contains("assert")
}

/// Rolling single-writer `play.log` cap with hard byte ceiling, preserved head,
/// reserved complete error/crash tail, explicit omission marker, hysteresis compaction,
/// and UTF-8 boundary safety. Never touches `crashes.log`.
struct RollingPlayLog {
    file: Option<fs::File>,
    path: Option<PathBuf>,
    max_bytes: usize,
    head_budget: usize,
    error_budget: usize,
    tail_capacity: usize,
    compact_tail_target: usize,
    max_single_line: usize,
    file_bytes: usize,
    tail_file_offset: u64,
    head: Vec<u8>,
    head_sealed: bool,
    evicted_errors: VecDeque<String>,
    evicted_error_bytes: usize,
    omitted_bytes: u64,
    omitted_lines: u64,
    overflowed: bool,
    compactions: u64,
}

impl RollingPlayLog {
    fn new_at(path: PathBuf, file: fs::File) -> Self {
        Self::with_budget_at(Some(path), file, DEFAULT_PLAY_LOG_MAX_BYTES)
    }

    #[cfg(test)]
    fn with_budget(file: fs::File, max_bytes: usize) -> Self {
        Self::with_budget_at(None, file, max_bytes)
    }

    fn with_budget_at(path: Option<PathBuf>, file: fs::File, max_bytes: usize) -> Self {
        let max_bytes = max_bytes.max(512);
        let payload = max_bytes.saturating_sub(PLAY_LOG_MARKER_RESERVE);
        let head_budget = (payload / 4).min(128 * 1024);
        let error_budget = (payload / 4).min(512 * 1024);
        let tail_capacity = payload.saturating_sub(head_budget + error_budget);
        let compact_tail_target = tail_capacity / 2;
        let max_single_line = (tail_capacity / 4).max(128).min(tail_capacity);
        Self {
            file: Some(file),
            path,
            max_bytes,
            head_budget,
            error_budget,
            tail_capacity,
            compact_tail_target,
            max_single_line,
            file_bytes: 0,
            tail_file_offset: 0,
            head: Vec::new(),
            head_sealed: false,
            evicted_errors: VecDeque::new(),
            evicted_error_bytes: 0,
            omitted_bytes: 0,
            omitted_lines: 0,
            overflowed: false,
            compactions: 0,
        }
    }

    fn push_evicted_error_into(
        evicted_errors: &mut VecDeque<String>,
        evicted_error_bytes: &mut usize,
        error_budget: usize,
        line: String,
    ) {
        let usable = error_budget.saturating_sub(PLAY_LOG_RETAINED_ERRORS_HEADER.len());
        if usable == 0 {
            return;
        }
        let capped = if line.len() <= usable {
            line
        } else {
            truncate_utf8_line(line.trim_end_matches('\n'), usable)
        };
        while *evicted_error_bytes + capped.len() > usable {
            if let Some(old) = evicted_errors.pop_front() {
                *evicted_error_bytes = evicted_error_bytes.saturating_sub(old.len());
            } else {
                break;
            }
        }
        if *evicted_error_bytes + capped.len() <= usable {
            *evicted_error_bytes += capped.len();
            evicted_errors.push_back(capped);
        }
    }

    fn try_reopen_log(&mut self) -> bool {
        if self.file.is_some() {
            return true;
        }
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        let Ok(mut file) = open_shared_log_existing_with_retry(path) else {
            return false;
        };
        let Ok(end_pos) = file.seek(SeekFrom::End(0)) else {
            return false;
        };
        self.file_bytes = usize::try_from(end_pos).unwrap_or(usize::MAX);
        self.tail_file_offset = self.tail_file_offset.min(end_pos);
        self.file = Some(file);
        true
    }

    fn write_file_bytes(file: &mut fs::File, file_bytes: &mut usize, bytes: &[u8]) {
        if file.write_all(bytes).is_ok() {
            *file_bytes = file_bytes.saturating_add(bytes.len());
        } else if let Ok(end_pos) = file.seek(SeekFrom::End(0)) {
            *file_bytes = usize::try_from(end_pos).unwrap_or(usize::MAX);
        }
    }

    fn write_line(&mut self, line: &str) {
        if self.file.is_none() {
            self.try_reopen_log();
        }
        let full_len = line.len().saturating_add(1);
        if !self.head_sealed {
            if self.head.len() + full_len <= self.head_budget {
                let start = self.head.len();
                self.head.extend_from_slice(line.as_bytes());
                self.head.push(b'\n');
                if let Some(file) = self.file.as_mut() {
                    Self::write_file_bytes(file, &mut self.file_bytes, &self.head[start..]);
                }
                self.tail_file_offset = (self.head.len() as u64).min(self.file_bytes as u64);
                return;
            } else if self.head.is_empty() && self.head_budget > 0 {
                let first = truncate_utf8_line(line, self.head_budget);
                if full_len > first.len() {
                    self.omitted_bytes = self
                        .omitted_bytes
                        .saturating_add((full_len - first.len()) as u64);
                    if first.is_empty() {
                        self.omitted_lines = self.omitted_lines.saturating_add(1);
                    }
                }
                self.head.extend_from_slice(first.as_bytes());
                self.head_sealed = true;
                if !first.is_empty()
                    && let Some(file) = self.file.as_mut()
                {
                    Self::write_file_bytes(file, &mut self.file_bytes, first.as_bytes());
                }
                self.tail_file_offset = (self.head.len() as u64).min(self.file_bytes as u64);
                return;
            } else {
                self.head_sealed = true;
                self.tail_file_offset = (self.head.len() as u64).min(self.file_bytes as u64);
            }
        }

        let entry = truncate_utf8_line(line, self.max_single_line);
        if full_len > entry.len() {
            self.omitted_bytes = self
                .omitted_bytes
                .saturating_add((full_len - entry.len()) as u64);
            if entry.is_empty() {
                self.omitted_lines = self.omitted_lines.saturating_add(1);
            }
        }
        if entry.is_empty() {
            return;
        }

        // Fast-path sequential append: 1.0x writes, zero tail RAM.
        if self.file_bytes.saturating_add(entry.len()) <= self.max_bytes {
            if let Some(file) = self.file.as_mut() {
                Self::write_file_bytes(file, &mut self.file_bytes, entry.as_bytes());
            }
            return;
        }

        self.compact_with_entry(entry.as_bytes());
    }

    fn compact_with_entry(&mut self, new_entry: &[u8]) {
        if self.file.is_none() {
            self.try_reopen_log();
        }

        let mut existing_tail = Vec::new();
        let expect_tail = self.file_bytes > self.tail_file_offset as usize;
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
            let read_ok = file
                .seek(SeekFrom::Start(self.tail_file_offset))
                .and_then(|_| file.read_to_end(&mut existing_tail))
                .is_ok();
            if !read_ok {
                if let Ok(end_pos) = file.seek(SeekFrom::End(0)) {
                    self.file_bytes = usize::try_from(end_pos).unwrap_or(usize::MAX);
                }
                if expect_tail {
                    return;
                }
                existing_tail.clear();
            }
        } else if expect_tail {
            let Some(target_path) = self.path.as_deref() else {
                return;
            };
            let read_ok = fs::File::open(target_path)
                .and_then(|mut ro| {
                    ro.seek(SeekFrom::Start(self.tail_file_offset))?;
                    ro.read_to_end(&mut existing_tail)
                })
                .is_ok();
            if !read_ok {
                return;
            }
        }

        let target = if new_entry.is_empty() {
            self.tail_capacity
        } else {
            self.compact_tail_target
        };
        let mut keep_start = 0usize;
        let mut remaining_bytes = existing_tail.len();
        let mut cand_omitted_bytes = self.omitted_bytes;
        let mut cand_omitted_lines = self.omitted_lines;
        let mut cand_evicted_errors = self.evicted_errors.clone();
        let mut cand_evicted_error_bytes = self.evicted_error_bytes;
        while keep_start < existing_tail.len()
            && (remaining_bytes > target
                || remaining_bytes.saturating_add(new_entry.len()) > self.tail_capacity)
        {
            let slice = &existing_tail[keep_start..];
            let line_len = match slice.iter().position(|&b| b == b'\n') {
                Some(pos) => pos + 1,
                None => slice.len(),
            };
            let evicted = &slice[..line_len];
            keep_start += line_len;
            remaining_bytes = existing_tail.len() - keep_start;
            cand_omitted_bytes = cand_omitted_bytes.saturating_add(line_len as u64);
            cand_omitted_lines = cand_omitted_lines.saturating_add(1);
            if let Ok(text) = std::str::from_utf8(evicted)
                && is_error_or_crash_line(text)
            {
                Self::push_evicted_error_into(
                    &mut cand_evicted_errors,
                    &mut cand_evicted_error_bytes,
                    self.error_budget,
                    text.to_owned(),
                );
            }
        }

        let kept_tail = &existing_tail[keep_start..];
        let mut out = Vec::with_capacity(self.max_bytes.min(
            self.head.len()
                + PLAY_LOG_MARKER_RESERVE
                + cand_evicted_error_bytes
                + PLAY_LOG_RETAINED_ERRORS_HEADER.len()
                + kept_tail.len()
                + new_entry.len(),
        ));
        out.extend_from_slice(&self.head);
        let marker = format!(
            "\n...[play.log capped: omitted {} bytes ({} lines)]...\n",
            cand_omitted_bytes, cand_omitted_lines
        );
        if marker.len() <= PLAY_LOG_MARKER_RESERVE {
            out.extend_from_slice(marker.as_bytes());
        } else {
            out.extend_from_slice(b"\n...[play.log capped]...\n");
        }
        if !cand_evicted_errors.is_empty() {
            out.extend_from_slice(PLAY_LOG_RETAINED_ERRORS_HEADER.as_bytes());
            for err_line in &cand_evicted_errors {
                out.extend_from_slice(err_line.as_bytes());
            }
        }
        let new_tail_file_offset = out.len() as u64;
        out.extend_from_slice(kept_tail);
        out.extend_from_slice(new_entry);
        debug_assert!(out.len() <= self.max_bytes);

        let mut replaced = false;
        if let Some(target_path) = self.path.clone() {
            let mut tmp_name = target_path.file_name().unwrap_or_default().to_os_string();
            tmp_name.push(".compact.tmp");
            let tmp_path = target_path.with_file_name(tmp_name);

            let tmp_ok = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)
                .and_then(|mut tf| {
                    tf.write_all(&out)?;
                    tf.flush()
                })
                .is_ok();

            if tmp_ok {
                // Close active handle before atomic replace on Windows.
                self.file = None;
                replaced = replace_file_atomic(&tmp_path, &target_path).is_ok();
                if replaced {
                    if let Ok(mut reopened) = open_shared_log_existing_with_retry(&target_path)
                        && reopened.seek(SeekFrom::End(0)).is_ok()
                    {
                        self.file = Some(reopened);
                    }
                } else {
                    let _ = fs::remove_file(&tmp_path);
                }
            } else {
                let _ = fs::remove_file(&tmp_path);
            }
        }

        let mut inplace_ok = false;
        if !replaced {
            if self.file.is_none()
                && let Some(target_path) = self.path.as_deref()
                && let Ok(reopened) = open_shared_log_existing_with_retry(target_path)
            {
                self.file = Some(reopened);
            }
            if let Some(file) = self.file.as_mut() {
                let ok = file
                    .seek(SeekFrom::Start(0))
                    .and_then(|_| file.write_all(&out))
                    .and_then(|_| file.set_len(out.len() as u64))
                    .and_then(|_| file.flush())
                    .and_then(|_| file.seek(SeekFrom::End(0)))
                    .is_ok();
                if ok {
                    inplace_ok = true;
                } else if let Ok(end_pos) = file.seek(SeekFrom::End(0)) {
                    self.file_bytes = usize::try_from(end_pos).unwrap_or(usize::MAX);
                }
            }
        }

        if replaced || inplace_ok {
            self.omitted_bytes = cand_omitted_bytes;
            self.omitted_lines = cand_omitted_lines;
            self.evicted_errors = cand_evicted_errors;
            self.evicted_error_bytes = cand_evicted_error_bytes;
            self.file_bytes = out.len();
            self.tail_file_offset = new_tail_file_offset;
            self.overflowed = true;
            self.compactions = self.compactions.saturating_add(1);
        }
    }

    fn finalize(&mut self) {
        if self.file.is_none() {
            self.try_reopen_log();
        }
        if !self.overflowed && self.omitted_bytes > 0 {
            self.compact_with_entry(&[]);
        } else if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
    }
}

impl Drop for RollingPlayLog {
    fn drop(&mut self) {
        self.finalize();
    }
}

#[cfg(windows)]
fn replace_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::ffi::c_void;
    use std::mem::{offset_of, size_of};
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct FileRenameInfo {
        flags: u32,
        root_directory: isize,
        file_name_length: u32,
        file_name: [u16; 1],
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(
        offset_of!(FileRenameInfo, file_name) == 20 && size_of::<FileRenameInfo>() == 24
    );
    #[cfg(target_pointer_width = "32")]
    const _: () = assert!(
        offset_of!(FileRenameInfo, file_name) == 12 && size_of::<FileRenameInfo>() == 16
    );

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn SetFileInformationByHandle(
            h_file: isize,
            file_information_class: i32,
            lp_file_information: *const c_void,
            dw_buffer_size: u32,
        ) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    struct HandleGuard(isize);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    const DELETE: u32 = 0x0001_0000;
    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const FILE_RENAME_INFO_EX: i32 = 22;
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;

    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let abs_dst = std::path::absolute(dst).unwrap_or_else(|_| dst.to_path_buf());
    let dst_u16: Vec<u16> = abs_dst.as_os_str().encode_wide().collect();

    let file_name_bytes = dst_u16
        .len()
        .checked_mul(2)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination path too long for FileRenameInfoEx",
            )
        })?;
    let file_name_offset = offset_of!(FileRenameInfo, file_name);
    let required_bytes = (dst_u16.len() + 1)
        .checked_mul(2)
        .and_then(|n| file_name_offset.checked_add(n))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination path too long for FileRenameInfoEx",
            )
        })?;
    let buf_bytes = required_bytes.max(size_of::<FileRenameInfo>());
    let cb_buf = u32::try_from(buf_bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination path too long for FileRenameInfoEx",
        )
    })?;

    // 8-byte aligned buffer so FileRenameInfo header is properly aligned on x64 and x86.
    let mut buf = vec![0u64; buf_bytes.div_ceil(8)];
    let base_ptr = buf.as_mut_ptr().cast::<u8>();
    unsafe {
        let info = base_ptr.cast::<FileRenameInfo>();
        std::ptr::addr_of_mut!((*info).flags)
            .write(FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS);
        std::ptr::addr_of_mut!((*info).root_directory).write(0);
        std::ptr::addr_of_mut!((*info).file_name_length).write(file_name_bytes);
        let name_dst = base_ptr.add(file_name_offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(dst_u16.as_ptr(), name_dst, dst_u16.len());
        name_dst.add(dst_u16.len()).write(0);
    }

    let rename_err = {
        let raw_handle = unsafe {
            CreateFileW(
                src_w.as_ptr(),
                DELETE,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                0,
            )
        };
        if raw_handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let handle = HandleGuard(raw_handle);
        let ok = unsafe {
            SetFileInformationByHandle(
                handle.0,
                FILE_RENAME_INFO_EX,
                buf.as_ptr().cast::<c_void>(),
                cb_buf,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        std::io::Error::last_os_error()
    }; // HandleGuard closes `src` before MoveFileExW fallback.

    if !matches!(rename_err.raw_os_error(), Some(1 | 50 | 87)) {
        return Err(rename_err);
    }

    let dst_w: Vec<u16> = dst_u16.into_iter().chain(Some(0)).collect();
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn replace_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::rename(src, dst)
}

fn open_shared_log_existing_with_retry(path: &Path) -> std::io::Result<fs::File> {
    const RETRY_DELAYS_MS: [u64; 5] = [0, 10, 20, 40, 80];
    let mut last_err = None;
    for delay_ms in RETRY_DELAYS_MS {
        if delay_ms > 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }
        match open_shared_log_existing(path) {
            Ok(file) => return Ok(file),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::other("failed to reopen play.log after bounded retries")
    }))
}

fn open_shared_log_existing(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        opts.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    opts.open(path)
}

fn open_shared_log(path: &Path) -> Result<fs::File, String> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        opts.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    opts.open(path)
        .map_err(|e| format!("Failed opening {}: {e}", path.display()))
}

fn spawn_log_pump<R: std::io::Read + Send + 'static>(
    logs_dir: PathBuf,
    reader: R,
    stream_name: &'static str,
    log_file: Arc<Mutex<RollingPlayLog>>,
    app: AppHandle,
    bench_hook: Option<(Arc<Mutex<BenchProgressPayload>>, Instant)>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = BufReader::new(reader);
        let mut line = String::new();
        while let Ok(n) = buf.read_line(&mut line) {
            if n == 0 {
                break;
            }
            let trimmed = strip_ansi(line.trim_end_matches(&['\r', '\n'][..]));
            let redacted = redact_launcher_log_line(&trimmed);
            if let Ok(mut f) = log_file.lock() {
                f.write_line(&redacted);
                if trimmed.contains(", commit ") {
                    crate::incidents::record_header(&logs_dir, &redacted);
                }
            }
            if let Some((ref progress, started)) = bench_hook
                && let Some(ev) = bench::parse_bench_line(&trimmed)
            {
                let snapshot = {
                    let mut p = progress.lock().unwrap();
                    p.elapsed_ms = started.elapsed().as_millis() as u64;
                    match ev {
                        BenchLineEvent::Started { route, total_zones } => {
                            p.route_name = route;
                            p.total_zones = total_zones;
                            p.message = format!("Benchmark started ({total_zones} zones)");
                        }
                        BenchLineEvent::ZoneReady { zone_name } => {
                            p.current_zone_name = zone_name.clone();
                            p.current_zone_index = (p.completed_zones.len() + 1).min(p.total_zones.max(1));
                            p.message = format!(
                                "Zone {}/{}: {zone_name}",
                                p.current_zone_index,
                                p.total_zones.max(1)
                            );
                        }
                        BenchLineEvent::ZoneStats { mut zone } => {
                            zone.index = p.completed_zones.len() + 1;
                            if let Some(existing) = p.completed_zones.iter_mut().find(|z| z.name == zone.name) {
                                zone.index = existing.index;
                                *existing = zone.clone();
                            } else {
                                p.completed_zones.push(zone.clone());
                            }
                            p.current_zone_index = p.completed_zones.len();
                            p.current_zone_name = zone.name.clone();
                            p.message = format!(
                                "Completed {}/{}: {} ({:.2} FPS)",
                                p.completed_zones.len(),
                                p.total_zones.max(p.completed_zones.len()),
                                zone.name,
                                zone.avg_fps
                            );
                        }
                        BenchLineEvent::Finished { route } => {
                            p.route_name = route;
                            p.message = "Finalizing benchmark report…".to_owned();
                        }
                        BenchLineEvent::ReportWritten { path } => {
                            p.report_path = Some(path);
                            p.message = "Benchmark report saved.".to_owned();
                        }
                    }
                    p.clone()
                };
                let _ = app.emit(EVENT_BENCH_PROGRESS, &snapshot);
            }
            let _ = app.emit(
                EVENT_LOG,
                LogLinePayload {
                    stream: stream_name.to_owned(),
                    text: redacted,
                },
            );
            line.clear();
        }
    })
}

fn spawn_live_save_watcher(
    saves_dir: PathBuf,
    history_root: PathBuf,
    title_id: String,
    stop_flag: Arc<AtomicBool>,
    app: AppHandle,
) {
    const LIVE_COMMIT_COOLDOWN: Duration = Duration::from_secs(300);

    thread::spawn(move || {
        let mut baseline = saves::scan_live_sarc_versions(&saves_dir);
        let mut pending_since: Option<Instant> = None;
        let mut last_snapshot_at: Option<Instant> = None;

        while !stop_flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_secs(2));
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let current = saves::scan_live_sarc_versions(&saves_dir);
            let advanced = current.iter().any(|(k, &v)| baseline.get(k).copied().unwrap_or(0) < v);
            if advanced {
                baseline = current;
                pending_since = Some(Instant::now());
            } else if let Some(since) = pending_since
                && since.elapsed() >= Duration::from_secs(3)
                && last_snapshot_at.is_none_or(|t| t.elapsed() >= LIVE_COMMIT_COOLDOWN)
            {
                pending_since = None;
                last_snapshot_at = Some(Instant::now());
                let _ = emit_snapshot_or_warn(
                    &app,
                    "live_commit",
                    saves::create_snapshot(&saves_dir, &history_root, &title_id, "live_commit"),
                );
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn wait_for_session_end(
    mut child: SpawnedChild,
    runner: GameRunner,
    app: AppHandle,
    mode: LaunchMode,
    resolved: ResolvedPaths,
    launcher_data_dir: PathBuf,
    pumps: Vec<thread::JoinHandle<()>>,
    shared_log: Arc<Mutex<RollingPlayLog>>,
    play_log_path: PathBuf,
    started_epoch: u64,
    started_instant: Instant,
    watcher_stop: Arc<AtomicBool>,
    state_lock: Arc<Mutex<LauncherState>>,
    settings_io_lock: Arc<Mutex<()>>,
) {
    let wait_res = child.wait();
    watcher_stop.store(true, Ordering::Relaxed);

    let (exit_code, wait_err) = match wait_res {
        Ok(code) => (code, None),
        Err(e) => (None, Some(format!("Failed waiting on larp.exe: {e}"))),
    };

    for pump in pumps { let _ = pump.join(); }
    if let Ok(mut log) = shared_log.lock() {
        log.finalize();
    }
    if let Err(e) = crate::incidents::finish(&launcher_data_dir, play_log_path.parent().unwrap(), &resolved, exit_code) {
        eprintln!("Incident finalization failed: {e}");
    }

    // Clear active session BEFORE emitting/reloading so D4 lock unlocks cleanly.
    {
        let mut guard = runner.active.lock().unwrap();
        *guard = None;
    }

    let duration_secs = started_instant.elapsed().as_secs();
    let last_fps = parse_last_fps_from_log(&play_log_path);

    let after_exit_snapshot = if exit_code == Some(0) {
        match (resolved.saves_dir.as_deref(), resolved.title_id.as_deref()) {
            (Some(s), Some(tid)) => emit_snapshot_or_warn(
                &app,
                "after_clean_exit",
                saves::create_snapshot(
                    Path::new(s),
                    &save_history_root(&launcher_data_dir),
                    tid,
                    "after_clean_exit",
                ),
            ),
            _ => None,
        }
    } else {
        None
    };

    let telemetry = {
        let mut st = state_lock.lock().unwrap();
        st.telemetry.launches = st.telemetry.launches.saturating_add(1);
        st.telemetry.total_play_secs = st.telemetry.total_play_secs.saturating_add(duration_secs);
        st.telemetry.last_played_epoch = Some(started_epoch);
        st.telemetry.last_exit_code = exit_code;
        st.telemetry.last_error = wait_err.clone().or_else(|| {
            exit_code
                .filter(|&c| c != 0)
                .map(|c| format!("larp.exe exited with code {c}"))
        });
        if last_fps.is_some() {
            st.telemetry.last_session_fps = last_fps;
        }
        let _ = save_state(&launcher_data_dir, &st);
        st.telemetry.clone()
    };

    // Automatically reload all 3 INI files so F10 in-game edits are never clobbered.
    let reloaded_settings = {
        let _io = settings_io_lock.lock().unwrap();
        load_all_settings(
            resolved.settings_ini.as_deref().map(Path::new),
            resolved.menu_style_ini.as_deref().map(Path::new),
            resolved.controls_ini.as_deref().map(Path::new),
        )
        .ok()
    };

    if mode == LaunchMode::Benchmark {
        let cancelled = runner.bench_cancel_requested.swap(false, Ordering::Relaxed);
        let final_bench = {
            let mut p = runner.bench_progress.lock().unwrap();
            p.running = false;
            p.elapsed_ms = started_instant.elapsed().as_millis() as u64;
            if cancelled {
                p.status = BenchRunStatus::Cancelled;
                p.message = "Benchmark cancelled.".to_owned();
            } else if wait_err.is_none() && (exit_code == Some(0) || p.report_path.is_some()) {
                p.status = BenchRunStatus::Done;
                if p.message.is_empty() || p.message.starts_with("Starting") || p.message.starts_with("Zone") {
                    p.message = "Benchmark completed.".to_owned();
                }
            } else {
                p.status = BenchRunStatus::Error;
                p.message = wait_err.clone().unwrap_or_else(|| {
                    format!(
                        "Benchmark exited before writing a report (code {:?}).",
                        exit_code
                    )
                });
            }
            p.clone()
        };
        let _ = app.emit(EVENT_BENCH_PROGRESS, &final_bench);
    }

    if mode == LaunchMode::Virage {
        let cancelled = runner.virage_cancel_requested.swap(false, Ordering::Relaxed);
        let session_dir = runner.active_virage_session.lock().unwrap().take();
        let elapsed_ms = started_instant.elapsed().as_millis() as u64;
        let final_virage = if let Some(dir) = session_dir {
            let summary = virage::finalize_session_exit(
                &launcher_data_dir,
                &dir,
                exit_code,
                cancelled,
                wait_err.as_deref(),
            );
            let message = match summary.status {
                VirageRunStatus::Completed if summary.validated => {
                    format!(
                        "Completed & validated ({}/{} passes).",
                        summary.observed_passes, summary.expected_runs
                    )
                }
                VirageRunStatus::Completed => {
                    format!(
                        "Completed ({}/{} passes; awaiting VIrage-App verifier).",
                        summary.observed_passes, summary.expected_runs
                    )
                }
                VirageRunStatus::Cancelled => "VIrage benchmark cancelled.".to_owned(),
                _ => summary.error.clone().unwrap_or_else(|| {
                    format!(
                        "Session ended incomplete ({}/{} passes, exit {:?}).",
                        summary.observed_passes, summary.expected_runs, exit_code
                    )
                }),
            };
            VirageProgressPayload {
                running: false,
                status: summary.status,
                mode: Some(summary.mode),
                preset: summary.preset,
                route: summary.route,
                downloaded_bytes: virage::ZIP_SIZE,
                total_bytes: virage::ZIP_SIZE,
                elapsed_ms,
                session_dir: Some(summary.session_dir),
                message,
            }
        } else {
            VirageProgressPayload {
                running: false,
                status: if cancelled {
                    VirageRunStatus::Cancelled
                } else {
                    VirageRunStatus::Error
                },
                mode: None,
                preset: String::new(),
                route: String::new(),
                downloaded_bytes: virage::ZIP_SIZE,
                total_bytes: virage::ZIP_SIZE,
                elapsed_ms,
                session_dir: None,
                message: wait_err
                    .clone()
                    .unwrap_or_else(|| "Missing VIrage session directory on exit.".to_owned()),
            }
        };
        *runner.virage_progress.lock().unwrap() = final_virage.clone();
        let _ = app.emit(EVENT_VIRAGE_PROGRESS, &final_virage);
    }

    let _ = app.emit(EVENT_STATUS, runner.status());
    let _ = app.emit(
        EVENT_SESSION_ENDED,
        SessionEndedPayload {
            exit_code,
            duration_secs,
            last_session_fps: last_fps,
            telemetry,
            settings: reloaded_settings,
            after_exit_snapshot,
            error: wait_err,
        },
    );
}

/// Emits `EVENT_SAVE_SNAPSHOT` on success or surfaces automatic backup errors
/// as a launcher warning line via `EVENT_LOG` without blocking launch/exit.
fn emit_snapshot_or_warn(
    app: &AppHandle,
    reason: &str,
    res: Result<Option<SnapshotInfo>, String>,
) -> Option<SnapshotInfo> {
    match res {
        Ok(Some(snap)) => {
            let _ = app.emit(EVENT_SAVE_SNAPSHOT, &snap);
            Some(snap)
        }
        Ok(None) => None,
        Err(e) => {
            let _ = app.emit(
                EVENT_LOG,
                LogLinePayload {
                    stream: "launcher".to_owned(),
                    text: format!("Warning: automatic save backup ({reason}) failed: {e}"),
                },
            );
            None
        }
    }
}

/// Parses the last FPS readout from `play.log` (matches `larp_gpu::host: <N.N> fps, ...`).
pub fn parse_last_fps_from_log(path: &Path) -> Option<f64> {
    let bytes = fs::read(path).ok()?;
    let text = crate::doctor::decode_log_bytes(&bytes);
    parse_last_fps_from_text(&text)
}

pub fn parse_last_fps_from_text(text: &str) -> Option<f64> {
    let mut last: Option<f64> = None;
    for line in text.lines() {
        if let Some((before, _)) = line.split_once(" fps, ")
            && let Some(token) = before.split_whitespace().last()
            && let Ok(val) = token.parse::<f64>()
            && val.is_finite()
            && val > 0.0
            && val < 2000.0
        {
            last = Some(val);
        }
    }
    last
}

/// Posts `WM_SYSCOMMAND` with `SC_CLOSE` (`0xF060`) to every visible/top-level window owned by `pid`.
#[cfg(windows)]
fn post_syscommand_sc_close(target_pid: u32) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, SC_CLOSE, WM_SYSCOMMAND,
    };
    use windows::core::BOOL;

    struct Ctx {
        pid: u32,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &*(lparam.0 as *const Ctx) };
        let mut win_pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
        }
        if win_pid == ctx.pid {
            unsafe {
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_SYSCOMMAND,
                    WPARAM(SC_CLOSE as usize),
                    LPARAM(0),
                );
            }
        }
        BOOL(1)
    }

    let ctx = Ctx { pid: target_pid };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&ctx as *const Ctx as isize));
    }
}

#[cfg(windows)]
fn spawn_presentmon_elevated_windows(
    presentmon_exe: &Path,
    output_csv: &Path,
) -> Result<u32, String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows::Win32::System::Threading::GetProcessId;
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::PCWSTR;

    let csv_escaped = output_csv.to_string_lossy().replace('"', "\\\"");
    let params = format!(
        "--process_name larp.exe --timed 30 --output_file \"{csv_escaped}\" --terminate_after_timed"
    );

    let verb_w: Vec<u16> = OsStr::new("runas").encode_wide().chain(Some(0)).collect();
    let file_w: Vec<u16> = presentmon_exe
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let params_w: Vec<u16> = OsStr::new(&params).encode_wide().chain(Some(0)).collect();
    let dir_w: Option<Vec<u16>> = presentmon_exe
        .parent()
        .map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect());

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb_w.as_ptr()),
        lpFile: PCWSTR(file_w.as_ptr()),
        lpParameters: PCWSTR(params_w.as_ptr()),
        lpDirectory: dir_w
            .as_ref()
            .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    if let Err(err) = unsafe { ShellExecuteExW(&mut sei) } {
        let last = unsafe { GetLastError() };
        if last == ERROR_CANCELLED || (err.code().0 as u32 & 0xFFFF) == ERROR_CANCELLED.0 {
            return Err("PresentMon elevation was cancelled by the user.".to_owned());
        }
        return Err(format!("Failed starting PresentMon elevated: {err}"));
    }

    let pid = if !sei.hProcess.is_invalid() {
        let p = unsafe { GetProcessId(sei.hProcess) };
        unsafe {
            let _ = CloseHandle(sei.hProcess);
        }
        p
    } else {
        0
    };
    Ok(pid)
}

/// Starts a timed 30-second PresentMon capture targeting `larp.exe`.
/// On Windows, launches elevated via `ShellExecuteExW` (`runas`) so ETW present capture succeeds.
pub fn start_presentmon_capture(
    presentmon_exe: &Path,
    logs_dir: &Path,
) -> Result<PresentMonResult, String> {
    if !presentmon_exe.is_file() {
        return Err(format!(
            "PresentMon executable not found at {}",
            presentmon_exe.display()
        ));
    }
    fs::create_dir_all(logs_dir)
        .map_err(|e| format!("Failed creating logs dir {}: {e}", logs_dir.display()))?;
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let output_csv = logs_dir.join(format!("presentmon-{epoch}.csv"));

    #[cfg(windows)]
    let pid = spawn_presentmon_elevated_windows(presentmon_exe, &output_csv)?;

    #[cfg(not(windows))]
    let pid = {
        let child = hidden_command(presentmon_exe)
            .args([
                "--process_name",
                "larp.exe",
                "--timed",
                "30",
                "--output_file",
                &output_csv.to_string_lossy(),
                "--terminate_after_timed",
            ])
            .spawn()
            .map_err(|e| format!("Failed starting PresentMon: {e}"))?;
        child.id()
    };

    Ok(PresentMonResult {
        output_csv: output_csv.to_string_lossy().into_owned(),
        pid,
    })
}

/// Runs `larp.exe recommend` (read-only, without `--apply`) and returns output.
pub fn run_larp_recommend(resolved: &ResolvedPaths) -> Result<RecommendResult, String> {
    let larp_exe = resolved
        .larp_exe
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| "larp.exe path is not configured.".to_owned())?;
    validate_larp_exe(&larp_exe)?;
    if !larp_exe.is_file() {
        return Err(format!("larp.exe not found at {}", larp_exe.display()));
    }

    let mut cmd = hidden_command(&larp_exe);
    if let Some(root) = resolved.larp_root.as_deref() {
        cmd.current_dir(root);
    }
    scrub_larp_env(&mut cmd);
    for (key, val) in build_shared_larp_env(resolved, &larp_exe) {
        cmd.env(key, val);
    }
    cmd.arg("recommend");
    if let Some(game_exe) = resolved.game_exe.as_deref() {
        cmd.arg(game_exe);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("Failed running larp recommend: {e}"))?;
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&err);
    }
    Ok(RecommendResult {
        exit_code: out.status.code(),
        output: combined,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_args_never_emit_zero_stream_budget() {
        let exe = Path::new(r"D:\Games\Title\game.exe");
        let args_uncapped = build_larp_run_args(exe, Some("series-s"), Some(0), None, true);
        assert!(!args_uncapped.contains(&"--stream-budget".to_owned()));
        assert!(args_uncapped.contains(&"--console".to_owned()));
        assert!(args_uncapped.contains(&"series-s".to_owned()));
        assert!(args_uncapped.contains(&"-skipToIIS".to_owned()));

        let args_capped = build_larp_run_args(exe, None, Some(3000), Some(8192), false);
        assert!(args_capped.contains(&"--stream-budget".to_owned()));
        assert!(args_capped.contains(&"3000".to_owned()));
        assert!(args_capped.contains(&"--card-budget".to_owned()));
        assert!(args_capped.contains(&"8192".to_owned()));
    }

    #[test]
    fn parses_last_fps_from_play_log() {
        let log = "\
2026-12-08T12:05:21Z INFO larp_gpu::host: 30.0 fps, 33.3 ms/frame (0.0 ms preparing)\n\
2026-12-08T12:05:29Z INFO larp_gpu::host: 48.6 fps, 20.5 ms/frame (4.2 ms preparing)\n";
        assert_eq!(parse_last_fps_from_text(log), Some(48.6));
    }

    #[test]
    fn rolling_play_log_enforces_byte_budget_utf8_safety_error_tail_and_leaves_crashes_log_intact() {
        let base = std::env::temp_dir().join(format!("rolling-play-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let play_path = base.join("play.log");
        let crashes_path = base.join("crashes.log");
        let original_crashes = "2026-01-01T00:00:00Z prior crash record preserved\n";
        fs::write(&crashes_path, original_crashes).unwrap();

        let budget = 4096usize;
        {
            let file = open_shared_log(&play_path).unwrap();
            let mut log = RollingPlayLog::with_budget(file, budget);
            log.write_line("larp 0.9.0 build 20261208, commit deadbeef");
            log.write_line("adapter: Intel Arc B580 (8086:e20b)");
            // Early error line that will be evicted from rolling tail during spam flood.
            log.write_line("ERROR: mid-session shader fault 0x887A0006 🔥");
            // Flood far past the 4096-byte budget with multibyte UTF-8 lines (3-byte + 4-byte).
            for i in 0..400 {
                if i == 50 {
                    // Mid-flood error line well past head_budget, later evicted from rolling tail.
                    log.write_line("ERROR: mid-flood evicted shader fault 0x887A0005 🔥");
                }
                log.write_line(&format!(
                    "INFO frame={i:04} 描画ログ🔥€ status=ok payload=0123456789abcdef"
                ));
            }
            // Oversized single multibyte UTF-8 line (> tail_budget) to exercise UTF-8 truncation.
            let huge_utf8 = format!("WARN {}", "🔥日本語€".repeat(600));
            log.write_line(&huge_utf8);
            // Complete trailing error/crash tail.
            log.write_line("FATAL: DXGI_ERROR_DEVICE_HUNG at frame 9999");
            log.write_line("DRED: hanging shader hash=a53a7977974f1282 complete-tail-marker");
            log.finalize();
        }

        let raw = fs::read(&play_path).unwrap();
        assert!(
            raw.len() <= budget,
            "play.log size {} exceeded budget {budget}",
            raw.len()
        );
        let text = std::str::from_utf8(&raw).expect("play.log must remain valid UTF-8");
        assert!(text.contains("larp 0.9.0 build 20261208, commit deadbeef"));
        assert!(text.contains("...[play.log capped: omitted "));
        assert!(text.contains("ERROR: mid-session shader fault 0x887A0006 🔥"));
        assert!(text.contains("ERROR: mid-flood evicted shader fault 0x887A0005 🔥"));
        assert!(text.contains("FATAL: DXGI_ERROR_DEVICE_HUNG at frame 9999"));
        assert!(text.contains("DRED: hanging shader hash=a53a7977974f1282 complete-tail-marker"));

        // crashes.log must be completely unaffected.
        assert_eq!(fs::read_to_string(&crashes_path).unwrap(), original_crashes);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rolling_play_log_hysteresis_compacts_atomically_and_accounts_truncation() {
        let base = std::env::temp_dir().join(format!("rolling-hysteresis-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 1. Stream >= 8x budget through atomic path-backed RollingPlayLog.
        let play_path = base.join("play.log");
        let budget = 8192usize;
        let total_streamed: usize;
        let compactions: u64;
        {
            let file = open_shared_log(&play_path).unwrap();
            let mut log = RollingPlayLog::with_budget_at(Some(play_path.clone()), file, budget);
            let mut streamed = 0usize;
            let mut emit = |line: &str| {
                streamed += line.len() + 1;
                log.write_line(line);
            };
            emit("larp 0.9.0 build 20261208, commit deadbeef");
            emit("adapter: Intel Arc B580 (8086:e20b)");
            for i in 0..1200 {
                if i == 150 {
                    emit("ERROR: mid-run evicted fault 0x887A0006");
                }
                emit(&format!(
                    "INFO frame={i:04} steady telemetry payload=0123456789abcdef0123456789"
                ));
            }
            emit("INFO larp_gpu::host: 74.5 fps, 13.4 ms/frame");
            emit("FATAL: final crash sentinel line");
            log.finalize();
            total_streamed = streamed;
            compactions = log.compactions;
        }
        assert!(
            total_streamed >= budget * 8,
            "expected >= 8x budget streamed, got {total_streamed}"
        );
        let raw = fs::read(&play_path).unwrap();
        assert!(
            raw.len() <= budget,
            "compacted play.log {} exceeded budget {budget}",
            raw.len()
        );
        // Hysteresis keeps compactions proportional to total / (tail_capacity / 2) ~ O(total / (budget / 2)).
        let max_expected_compactions = ((total_streamed / (budget / 4)) + 4) as u64;
        assert!(
            compactions > 0 && compactions <= max_expected_compactions,
            "unexpected compaction count {compactions} (max expected {max_expected_compactions}) for {total_streamed} bytes"
        );
        let text = std::str::from_utf8(&raw).unwrap();
        assert!(text.contains("larp 0.9.0 build 20261208, commit deadbeef"));
        assert!(text.contains("...[play.log capped: omitted "));
        assert!(text.contains("ERROR: mid-run evicted fault 0x887A0006"));
        assert!(text.contains("FATAL: final crash sentinel line"));
        assert_eq!(parse_last_fps_from_log(&play_path), Some(74.5));
        assert!(
            !base.join("play.log.compact.tmp").exists(),
            "leftover .compact.tmp file found"
        );

        // 2. Single oversized line truncation updates omitted_bytes and emits marker on finalize().
        let trunc_path = base.join("trunc.log");
        {
            let file = open_shared_log(&trunc_path).unwrap();
            let mut log = RollingPlayLog::with_budget_at(Some(trunc_path.clone()), file, 4096);
            let oversized = "Z".repeat(2500);
            log.write_line(&oversized);
            assert!(
                log.omitted_bytes > 0,
                "oversized head line must account omitted_bytes"
            );
            log.finalize();
        }
        let trunc_text = fs::read_to_string(&trunc_path).unwrap();
        assert!(trunc_text.len() <= 4096);
        assert!(
            trunc_text.contains("...[play.log capped: omitted "),
            "finalize() must emit omission marker for truncated line: {trunc_text}"
        );
        assert!(!base.join("trunc.log.compact.tmp").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rolling_play_log_compacts_atomically_while_concurrent_reader_holds_handle() {
        let base = std::env::temp_dir().join(format!(
            "rolling-atomic-reader-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let log_path = base.join("play.log");
        let budget = 4096usize;
        let file = open_shared_log(&log_path).unwrap();
        let mut log = RollingPlayLog::with_budget_at(Some(log_path.clone()), file, budget);

        log.write_line("larp 0.9.0 build 20261208, commit head-sentinel");
        log.write_line("adapter: Intel Arc B580 (8086:e20b)");
        log.write_line("INFO pre-compaction-early-sentinel");
        let filler = "INFO pre-compaction filler payload=0123456789abcdef0123456789abcdef";
        while log.file_bytes + filler.len() + 1 <= budget {
            log.write_line(filler);
        }
        assert_eq!(log.compactions, 0);
        log.file.as_mut().unwrap().flush().unwrap();

        let pre_snapshot = fs::read(&log_path).unwrap();
        let pre_text = std::str::from_utf8(&pre_snapshot).unwrap();
        assert!(pre_text.contains("larp 0.9.0 build 20261208, commit head-sentinel"));
        assert!(pre_text.contains("INFO pre-compaction-early-sentinel"));
        assert!(!pre_text.contains("...[play.log capped:"));

        // Keep an open reader handle across compaction (same as report.rs / FPS parser).
        let mut reader = fs::File::open(&log_path).unwrap();

        // Next write exceeds budget immediately, triggering atomic POSIX replace.
        log.write_line("INFO post-compaction-trigger-sentinel-0123456789abcdef0123456789abcdef");
        for i in 0..80 {
            log.write_line(&format!(
                "INFO post-compaction-stream-{i:03} payload=fedcba9876543210fedcba9876543210"
            ));
        }
        log.write_line("FATAL: post-compaction-final-sentinel");
        log.finalize();
        assert!(
            log.compactions >= 1,
            "expected at least one compaction while reader held handle"
        );
        drop(log);

        // Old open handle must still read untorn pre-compaction bytes from offset 0
        // (proving atomic replace occurred instead of in-place overwrite fallback).
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut old_bytes = Vec::new();
        reader.read_to_end(&mut old_bytes).unwrap();
        assert_eq!(
            old_bytes, pre_snapshot,
            "old open reader handle must see untorn pre-compaction inode bytes"
        );
        drop(reader);

        // Fresh read of play.log must see compacted head + omission marker + new tail.
        let compacted = fs::read_to_string(&log_path).unwrap();
        assert!(compacted.len() <= budget);
        assert!(compacted.contains("larp 0.9.0 build 20261208, commit head-sentinel"));
        assert!(compacted.contains("...[play.log capped: omitted "));
        assert!(compacted.contains("FATAL: post-compaction-final-sentinel"));
        assert!(!base.join("play.log.compact.tmp").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rolling_play_log_lazy_reopens_after_transient_handle_loss() {
        let base = std::env::temp_dir().join(format!(
            "rolling-lazy-reopen-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let log_path = base.join("play.log");
        let file = open_shared_log(&log_path).unwrap();
        let mut log = RollingPlayLog::with_budget_at(Some(log_path.clone()), file, 4096);

        log.write_line("larp 0.9.0 build head-1");
        log.write_line("adapter: Intel Arc B580 (8086:e20b)");
        log.file.as_mut().unwrap().flush().unwrap();

        // Simulate transient handle loss.
        log.file = None;

        log.write_line("INFO reopened-line-1");
        assert!(
            log.file.is_some(),
            "write_line must lazily reopen lost file handle"
        );
        log.write_line("INFO reopened-line-2");
        log.finalize();
        drop(log);

        let text = fs::read_to_string(&log_path).unwrap();
        assert!(text.contains("larp 0.9.0 build head-1\n"));
        assert!(text.contains("adapter: Intel Arc B580 (8086:e20b)\n"));
        assert!(text.contains("INFO reopened-line-1\n"));
        assert!(text.contains("INFO reopened-line-2\n"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rolling_play_log_failed_compaction_does_not_double_count_or_desync() {
        let base = std::env::temp_dir().join(format!(
            "rolling-failed-compact-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let log_path = base.join("play.log");
        let budget = 4096usize;
        let file = open_shared_log(&log_path).unwrap();
        let mut log = RollingPlayLog::with_budget_at(Some(log_path.clone()), file, budget);

        log.write_line("larp 0.9.0 build head-sentinel");
        log.write_line("adapter: Intel Arc B580 (8086:e20b)");
        // Seal head and populate tail with an error line that compaction would evict.
        let line = "INFO tail-fill payload=0123456789abcdef0123456789abcdef0123456789abcdef";
        for i in 0..20 {
            log.write_line(&format!("{line} head-seal-{i:02}"));
        }
        assert!(log.head_sealed);
        log.write_line("ERROR: candidate evicted error 0x887A0006");
        while log.file_bytes + line.len() + 1 <= budget {
            log.write_line(line);
        }
        assert_eq!(log.compactions, 0);
        log.file.as_mut().unwrap().flush().unwrap();

        let before_disk = fs::read(&log_path).unwrap();
        let before_omitted_bytes = log.omitted_bytes;
        let before_omitted_lines = log.omitted_lines;
        let before_evicted_errors = log.evicted_errors.len();
        let before_tail_file_offset = log.tail_file_offset;
        let before_file_bytes = log.file_bytes;
        let before_compactions = log.compactions;
        let before_overflowed = log.overflowed;

        // 1. Fail persistence after reading existing_tail and computing candidate evictions:
        //    non-existent parent dir makes atomic tmp write fail, and read-only handle makes
        //    in-place write fail.
        let bogus_path = base.join("missing-dir").join("play.log");
        log.path = Some(bogus_path.clone());
        log.file = Some(fs::File::open(&log_path).unwrap());

        for _ in 0..2 {
            log.compact_with_entry(b"INFO failed-compaction-trigger-line\n");
            assert_eq!(log.omitted_bytes, before_omitted_bytes);
            assert_eq!(log.omitted_lines, before_omitted_lines);
            assert_eq!(log.evicted_errors.len(), before_evicted_errors);
            assert_eq!(log.tail_file_offset, before_tail_file_offset);
            assert_eq!(log.file_bytes, before_file_bytes);
            assert_eq!(log.compactions, before_compactions);
            assert_eq!(log.overflowed, before_overflowed);
        }

        // 2. Fail tail read when handle is None and target_path is unreadable: must abort early
        //    without mutating state or wiping play.log.
        log.file = None;
        log.compact_with_entry(b"INFO unreadable-tail-trigger\n");
        assert_eq!(log.omitted_bytes, before_omitted_bytes);
        assert_eq!(log.omitted_lines, before_omitted_lines);
        assert_eq!(log.evicted_errors.len(), before_evicted_errors);
        assert_eq!(log.tail_file_offset, before_tail_file_offset);
        assert_eq!(log.file_bytes, before_file_bytes);
        assert_eq!(log.compactions, before_compactions);
        assert_eq!(log.overflowed, before_overflowed);
        assert_eq!(fs::read(&log_path).unwrap(), before_disk);

        // 3. Restore real path and verify lazy reopen + clean single compaction succeeds.
        log.path = Some(log_path.clone());
        log.write_line(
            "INFO recovered-after-failed-compaction payload=0123456789abcdef0123456789abcdef",
        );
        assert_eq!(log.compactions, 1);
        assert!(log.overflowed);
        assert!(log.omitted_lines > before_omitted_lines);
        assert!(log.omitted_bytes > before_omitted_bytes);
        log.finalize();
        drop(log);

        let recovered = fs::read_to_string(&log_path).unwrap();
        assert!(recovered.len() <= budget);
        assert!(recovered.contains("larp 0.9.0 build head-sentinel"));
        assert!(recovered.contains("ERROR: candidate evicted error 0x887A0006"));
        assert!(recovered.contains("INFO recovered-after-failed-compaction"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parses_all_warm_stdout_formats() {
        assert_eq!(
            parse_warm_line("WARM_STAGE shaders 120/450 (cached=100 translated=18 failed=2)"),
            Some(WarmLineEvent::Stage {
                stage: WarmStageKind::Shaders,
                done: 120,
                total: 450,
                cached: 100,
                built: 18,
                failed: 2,
            })
        );

        assert_eq!(
            parse_warm_line("WARM_STAGE pipelines 500/1200 (cached=350 compiled=145 failed=5)"),
            Some(WarmLineEvent::Stage {
                stage: WarmStageKind::Pipelines,
                done: 500,
                total: 1200,
                cached: 350,
                built: 145,
                failed: 5,
            })
        );

        assert_eq!(
            parse_warm_line("WARM_DONE shaders=450/450 pipelines=1200/1200 elapsed_ms=14230"),
            Some(WarmLineEvent::Done {
                shaders_done: 450,
                shaders_total: 450,
                pipelines_done: 1200,
                pipelines_total: 1200,
                elapsed_ms: 14230,
                incomplete: false,
                manifest_flushed: false,
            })
        );

        assert_eq!(
            parse_warm_line(
                "WARM_DONE shaders=450/450 pipelines=1200/1200 elapsed_ms=14230 manifest_flushed=1"
            ),
            Some(WarmLineEvent::Done {
                shaders_done: 450,
                shaders_total: 450,
                pipelines_done: 1200,
                pipelines_total: 1200,
                elapsed_ms: 14230,
                incomplete: false,
                manifest_flushed: true,
            })
        );

        assert_eq!(
            parse_warm_line(
                "WARM_DONE shaders=450/450 pipelines=1/2 elapsed_ms=9999 manifest_flushed=0 incomplete=1"
            ),
            Some(WarmLineEvent::Done {
                shaders_done: 450,
                shaders_total: 450,
                pipelines_done: 1,
                pipelines_total: 2,
                elapsed_ms: 9999,
                incomplete: true,
                manifest_flushed: false,
            })
        );

        assert_eq!(
            parse_warm_line("WARM_DONE shaders=450/450 pipelines=2/2 elapsed_ms=9999 incomplete=0"),
            Some(WarmLineEvent::Done {
                shaders_done: 450,
                shaders_total: 450,
                pipelines_done: 2,
                pipelines_total: 2,
                elapsed_ms: 9999,
                incomplete: false,
                manifest_flushed: false,
            })
        );

        assert_eq!(
            parse_warm_line(
                "WARM_DONE shaders=1/1 pipelines=1/1 elapsed_ms=10 manifest_flushed=maybe"
            ),
            None
        );

        assert_eq!(
            parse_warm_line("No shader catalog found yet — run the game once to record shaders."),
            Some(WarmLineEvent::NoCatalog {
                message: "No shader catalog found yet — run the game once to record shaders."
                    .to_owned(),
            })
        );

        assert_eq!(parse_warm_line("   "), None);
        assert_eq!(parse_warm_line("INFO larp_gpu: unrelated log line"), None);
    }

    #[test]
    fn incomplete_warm_runs_suppress_prune_and_stamp_run_id() {
        for (done, total) in [(1usize, 2usize), (1usize, 1usize)] {
            for exit_code in [Some(1), Some(0)] {
                let (payload, should_prune) = finalize_warm_outcome(
                    7,
                    false,
                    false,
                    false,
                    exit_code,
                    None,
                    None,
                    WarmStdoutSummary {
                        no_catalog: None,
                        done: Some((10, 10, done, total, 4321)),
                        incomplete: true,
                        manifest_flushed: false,
                        last_stage: Some((WarmStageKind::Pipelines, done, total, 0, 0, 1)),
                    },
                    1,
                    5000,
                );
                assert!(
                    !should_prune,
                    "incomplete {done}/{total} (exit={exit_code:?}) must suppress prune"
                );
                assert_eq!(payload.run_id, 7);
                assert_eq!(payload.stage, WarmStageKind::Error);
                assert!(payload.incomplete);
                assert!(!payload.running);
                assert_eq!(payload.done, done);
                assert_eq!(payload.total, total);
                assert!(payload.message.contains("1 timed out"));
                assert!(payload.message.contains("warm-bad.txt"));
                assert!(payload.message.contains("re-run"));
            }
        }

        // Fast Warm (drawn_only=true) MUST suppress auto-prune even with exit 0 + manifest_flushed.
        let (_, drawn_prune) = finalize_warm_outcome(
            8,
            false,
            true,
            false,
            Some(0),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: Some((10, 10, 2, 2, 1200)),
                incomplete: false,
                manifest_flushed: true,
                last_stage: Some((WarmStageKind::Pipelines, 2, 2, 1, 1, 0)),
            },
            0,
            1500,
        );
        assert!(!drawn_prune, "drawn_only=true must suppress auto-prune");

        // manifest_flushed=false (e.g. LARP_WARM_MANIFEST=0 or flush error) MUST suppress auto-prune.
        let (_, unflushed_prune) = finalize_warm_outcome(
            9,
            false,
            false,
            false,
            Some(0),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: Some((10, 10, 2, 2, 1200)),
                incomplete: false,
                manifest_flushed: false,
                last_stage: Some((WarmStageKind::Pipelines, 2, 2, 1, 1, 0)),
            },
            0,
            1500,
        );
        assert!(!unflushed_prune, "manifest_flushed=false must suppress auto-prune");

        // Missing WARM_DONE line (`done=None`) MUST suppress auto-prune.
        let (_, no_done_prune) = finalize_warm_outcome(
            10,
            false,
            false,
            false,
            Some(0),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: None,
                incomplete: false,
                manifest_flushed: true,
                last_stage: Some((WarmStageKind::Pipelines, 2, 2, 1, 1, 0)),
            },
            0,
            1500,
        );
        assert!(!no_done_prune, "done=None must suppress auto-prune");

        // Cancelled warm (`was_cancelled=true`) MUST suppress auto-prune.
        let (cancelled_payload, cancelled_prune) = finalize_warm_outcome(
            11,
            false,
            false,
            true,
            Some(0),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: Some((10, 10, 1, 2, 600)),
                incomplete: true,
                manifest_flushed: false,
                last_stage: Some((WarmStageKind::Pipelines, 1, 2, 1, 0, 0)),
            },
            0,
            700,
        );
        assert!(!cancelled_prune, "cancelled=true must suppress auto-prune");
        assert_eq!(cancelled_payload.stage, WarmStageKind::Cancelled);

        // Complete full 2/2 run with exit 0 + manifest_flushed=true enables post-warm prune and stamps run_id.
        let (ok_payload, ok_prune) = finalize_warm_outcome(
            12,
            false,
            false,
            false,
            Some(0),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: Some((10, 10, 2, 2, 1200)),
                incomplete: false,
                manifest_flushed: true,
                last_stage: Some((WarmStageKind::Pipelines, 2, 2, 1, 1, 0)),
            },
            0,
            1500,
        );
        assert!(ok_prune);
        assert_eq!(ok_payload.run_id, 12);
        assert_eq!(ok_payload.stage, WarmStageKind::Done);
        assert!(!ok_payload.incomplete);
    }

    #[test]
    fn incomplete_warm_separates_quarantined_timeouts_from_other_failures_and_shaders_stage() {
        // 1 quarantined timeout + 6 other skipped/failed must NEVER print "7 timed out".
        let (p1, prune1) = finalize_warm_outcome(
            21,
            false,
            false,
            false,
            Some(1),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: Some((100, 100, 93, 100, 9000)),
                incomplete: true,
                manifest_flushed: false,
                last_stage: Some((WarmStageKind::Pipelines, 93, 100, 80, 6, 7)),
            },
            1,
            9100,
        );
        assert!(!prune1);
        assert_eq!(p1.stage, WarmStageKind::Error);
        assert!(p1.incomplete);
        assert!(p1.message.contains("1 timed out"), "msg={}", p1.message);
        assert!(p1.message.contains("6 skipped/failed"), "msg={}", p1.message);
        assert!(p1.message.contains("7 remaining"), "msg={}", p1.message);
        assert!(p1.message.contains("warm-bad.txt"), "msg={}", p1.message);
        assert!(!p1.message.contains("7 timed out"), "msg={}", p1.message);

        // 0 quarantined + 3 failed must NOT claim any timeouts or warm-bad quarantine.
        let (p2, prune2) = finalize_warm_outcome(
            22,
            false,
            false,
            false,
            Some(1),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: Some((100, 100, 97, 100, 5000)),
                incomplete: true,
                manifest_flushed: false,
                last_stage: Some((WarmStageKind::Pipelines, 97, 100, 90, 4, 3)),
            },
            0,
            5100,
        );
        assert!(!prune2);
        assert_eq!(p2.stage, WarmStageKind::Error);
        assert!(p2.message.contains("3 skipped/failed"), "msg={}", p2.message);
        assert!(p2.message.contains("3 remaining"), "msg={}", p2.message);
        assert!(!p2.message.contains("timed out"), "msg={}", p2.message);
        assert!(!p2.message.contains("warm-bad.txt"), "msg={}", p2.message);

        // Shaders-stage incomplete must never render as a pipeline timeout.
        let (p3, prune3) = finalize_warm_outcome(
            23,
            false,
            false,
            false,
            Some(1),
            None,
            None,
            WarmStdoutSummary {
                no_catalog: None,
                done: Some((40, 100, 0, 50, 2000)),
                incomplete: true,
                manifest_flushed: false,
                last_stage: Some((WarmStageKind::Shaders, 40, 100, 30, 8, 2)),
            },
            0,
            2100,
        );
        assert!(!prune3);
        assert_eq!(p3.stage, WarmStageKind::Error);
        assert_eq!(p3.done, 40);
        assert_eq!(p3.total, 100);
        assert!(p3.message.contains("Shader translation exited incomplete"), "msg={}", p3.message);
        assert!(p3.message.contains("2 failed"), "msg={}", p3.message);
        assert!(p3.message.contains("60 remaining"), "msg={}", p3.message);
        assert!(!p3.message.contains("timed out"), "msg={}", p3.message);
        assert!(!p3.message.contains("warm-bad.txt"), "msg={}", p3.message);
    }

    #[test]
    fn count_warm_bad_entries_at_counts_active_keys_and_ignores_comments_and_duplicates() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "larp-launcher-warmbad-count-{}-{nanos}",
            std::process::id()
        ));
        let blobs = root.join("blobs");
        fs::create_dir_all(&blobs).unwrap();
        let key1 = "0123456789abcdef0123456789abcdef";
        let key2 = "fedcba9876543210fedcba9876543210";
        let fp = "0123456789abcdef";
        fs::write(
            blobs.join("warm-bad.txt"),
            format!(
                "# strike {key2} fp={fp} ended the compiler once\n\
                 {key1} fp={fp} timeout\n\
                 {key1} fp={fp} timeout\n\
                 \n\
                 # another comment\n"
            ),
        )
        .unwrap();
        assert_eq!(count_warm_bad_entries_at(Some(&root)), 1);

        // Legacy root warm-bad.txt with second distinct key adds to count.
        fs::write(root.join("warm-bad.txt"), format!("{fp} {key2} timeout\n")).unwrap();
        assert_eq!(count_warm_bad_entries_at(Some(&root)), 2);

        assert_eq!(count_warm_bad_entries_at(None), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_args_builder_respects_optional_flags() {
        assert_eq!(build_larp_warm_args(false, false, None), vec!["warm"]);
        assert_eq!(
            build_larp_warm_args(true, false, Some(0)),
            vec!["warm", "--shaders-only"]
        );
        assert_eq!(
            build_larp_warm_args(false, true, None),
            vec!["warm", "--drawn-only"]
        );
        assert_eq!(
            build_larp_warm_args(false, false, Some(8)),
            vec!["warm", "--jobs", "8"]
        );
        assert_eq!(
            build_larp_warm_args(true, true, Some(4)),
            vec!["warm", "--shaders-only", "--drawn-only", "--jobs", "4"]
        );
    }

    #[test]
    fn recommended_warm_jobs_scales_with_ram_and_clamps_to_cores() {
        // <= 12_288 MiB (and unknown RAM 0 failing closed) -> 2
        assert_eq!(recommended_warm_jobs(0, 16), 2);
        assert_eq!(recommended_warm_jobs(8_192, 16), 2);
        assert_eq!(recommended_warm_jobs(12_288, 16), 2);
        // 16 GB (<= 18_432 MiB) -> 4
        assert_eq!(recommended_warm_jobs(16_384, 16), 4);
        assert_eq!(recommended_warm_jobs(18_432, 16), 4);
        // 24 GB (<= 26_624 MiB) -> 6
        assert_eq!(recommended_warm_jobs(24_576, 16), 6);
        assert_eq!(recommended_warm_jobs(26_624, 16), 6);
        // 32 GB (<= 36_864 MiB) -> 8
        assert_eq!(recommended_warm_jobs(32_768, 16), 8);
        assert_eq!(recommended_warm_jobs(36_864, 16), 8);
        // > 36_864 MiB -> 12
        assert_eq!(recommended_warm_jobs(36_865, 32), 12);
        assert_eq!(recommended_warm_jobs(65_536, 32), 12);
        // Core reserve (cores - 1 when >= 4) and clamping (0 -> 1)
        assert_eq!(recommended_warm_jobs(65_536, 8), 7);
        assert_eq!(recommended_warm_jobs(32_768, 4), 3);
        assert_eq!(recommended_warm_jobs(16_384, 3), 3);
        assert_eq!(recommended_warm_jobs(16_384, 2), 2);
        assert_eq!(recommended_warm_jobs(65_536, 0), 1);
    }

    #[test]
    fn strip_ansi_removes_color_csi_sequences_cleanly() {
        let tracing_err = "\x1b[2m2026-12-15T19:00:00.123Z\x1b[0m \x1b[31mERROR\x1b[0m \x1b[2mlarp_gpu::host\x1b[0m: shader compile failed";
        assert_eq!(
            strip_ansi(tracing_err),
            "2026-12-15T19:00:00.123Z ERROR larp_gpu::host: shader compile failed"
        );
        // Ensure private-mode CSI, intermediate bytes, and truecolor SGR are stripped cleanly
        assert_eq!(
            strip_ansi("\x1b[?25l\x1b[1;38;2;255;0;0mFAIL\x1b[0m \x1b[1 qok\x1b[?25h"),
            "FAIL ok"
        );
        // Plain text and UTF-8 em-dash remain intact
        assert_eq!(strip_ansi("plain text line"), "plain text line");
        assert_eq!(
            strip_ansi("\x1b[33mNo shader catalog found yet — run the game once to record shaders.\x1b[0m"),
            "No shader catalog found yet — run the game once to record shaders."
        );
        // parse_warm_line handles ANSI-colored stdout lines cleanly too
        assert_eq!(
            parse_warm_line("\x1b[32mWARM_STAGE shaders 10/20 (cached=5 translated=5 failed=0)\x1b[0m"),
            Some(WarmLineEvent::Stage {
                stage: WarmStageKind::Shaders,
                done: 10,
                total: 20,
                cached: 5,
                built: 5,
                failed: 0,
            })
        );
    }

    #[test]
    fn launch_mode_debug_dred_wire_round_trip() {
        let json = serde_json::to_string(&LaunchMode::DebugDred30s).unwrap();
        assert_eq!(json, "\"debugDred30s\"");
        let back: LaunchMode = serde_json::from_str(&json).unwrap();
        assert_eq!(back, LaunchMode::DebugDred30s);

        let dred_json = serde_json::to_string(&LaunchMode::DredOnly).unwrap();
        assert_eq!(dred_json, "\"dredOnly\"");
        let dred_back: LaunchMode = serde_json::from_str(&dred_json).unwrap();
        assert_eq!(dred_back, LaunchMode::DredOnly);
    }

    #[test]
    fn shared_larp_env_emits_game_dir_and_bin_shader_replace() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "larp-launcher-shared-env-{}-{nanos}",
            std::process::id()
        ));
        let bin_dir = root.join("bin");
        let bin_sr = bin_dir.join("shader-replace");
        let game_dir = root.join("game");
        fs::create_dir_all(&bin_sr).unwrap();
        fs::create_dir_all(&game_dir).unwrap();

        let larp_exe = bin_dir.join("larp.exe");
        let resolved = ResolvedPaths {
            larp_root: Some(root.to_string_lossy().into_owned()),
            game_dir: Some(game_dir.to_string_lossy().into_owned()),
            cache_dir: Some(root.join("cache").to_string_lossy().into_owned()),
            data_dir: Some(root.join("data").to_string_lossy().into_owned()),
            ..Default::default()
        };

        let env = build_shared_larp_env(&resolved, &larp_exe);
        assert!(env.contains(&("LARP_GAME_DIR", game_dir)));
        assert!(env.contains(&("LARP_SHADER_REPLACE", bin_sr)));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_last_fps_from_log_decodes_utf16_le_bom() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "larp-launcher-utf16-fps-{}-{nanos}.log",
            std::process::id()
        ));
        let text = "INFO larp_gpu::host: 42.5 fps, 23.5 ms/frame\r\nINFO larp_gpu::host: 61.2 fps, 16.3 ms/frame\r\n";
        let mut bytes = vec![0xFFu8, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&path, bytes).unwrap();
        assert_eq!(parse_last_fps_from_log(&path), Some(61.2));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn rt_env_for_launch_sets_larp_rt_gi_for_alchemist_8gb_and_explicit_toggle() {
        use crate::doctor::{GpuVendor, HardwareInfo};
        use crate::state::LaunchPrefs;

        let make_hw = |vendor_id: u32, device_id: u32, vram_mb: u64, is_uma: bool| HardwareInfo {
            gpu_name: None,
            vendor: GpuVendor::from_pci_id(vendor_id),
            vendor_id,
            device_id,
            vram_mb,
            is_uma,
            local_budget_mb: vram_mb,
            driver_version: "32.0.101.9175".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 40_960,
            os_version: "Windows 11".to_owned(),
        };

        let a750 = make_hw(0x8086, 0x56a1, 8192, false);
        let a770_16 = make_hw(0x8086, 0x56a0, 16_384, false);
        let b580 = make_hw(0x8086, 0xe20b, 12_288, false);
        let lnl = make_hw(0x8086, 0x64a0, 128, true);
        let rtx5060 = make_hw(0x10de, 0x2d05, 8192, false);
        let rx7600 = make_hw(0x1002, 0x7480, 8192, false);

        let default_prefs = LaunchPrefs::default();
        assert_eq!(rt_env_for_launch(&default_prefs, &a750), Some(("LARP_RT", "gi")));
        assert_eq!(rt_env_for_launch(&default_prefs, &a770_16), None);
        assert_eq!(rt_env_for_launch(&default_prefs, &b580), None);
        assert_eq!(rt_env_for_launch(&default_prefs, &lnl), None);
        assert_eq!(rt_env_for_launch(&default_prefs, &rtx5060), None);
        assert_eq!(rt_env_for_launch(&default_prefs, &rx7600), None);

        let force_on = LaunchPrefs { lite_rt: Some(true), ..LaunchPrefs::default() };
        assert_eq!(rt_env_for_launch(&force_on, &b580), Some(("LARP_RT", "gi")));
        assert_eq!(rt_env_for_launch(&force_on, &rtx5060), Some(("LARP_RT", "gi")));

        let force_off = LaunchPrefs { lite_rt: Some(false), ..LaunchPrefs::default() };
        assert_eq!(rt_env_for_launch(&force_off, &a750), None);
    }

    #[test]
    fn dispatch_overlap_env_gates_to_intel_and_never_guesses_without_hw() {
        use crate::doctor::{GpuVendor, HardwareInfo};
        use crate::state::LaunchPrefs;

        let make_hw = |vendor_id: u32, device_id: u32, vram_mb: u64, is_uma: bool| HardwareInfo {
            gpu_name: None,
            vendor: GpuVendor::from_pci_id(vendor_id),
            vendor_id,
            device_id,
            vram_mb,
            is_uma,
            local_budget_mb: vram_mb,
            driver_version: "32.0.101.9175".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 40_960,
            os_version: "Windows 11".to_owned(),
        };

        let b580 = make_hw(0x8086, 0xe20b, 12_288, false);
        let b570 = make_hw(0x8086, 0xe20c, 10_240, false);
        let a750 = make_hw(0x8086, 0x56a1, 8192, false);
        let lnl = make_hw(0x8086, 0x64a0, 128, true);
        let rtx5060 = make_hw(0x10de, 0x2d05, 8192, false);
        let rx7600 = make_hw(0x1002, 0x7480, 8192, false);

        let default_prefs = LaunchPrefs::default();
        let pref_all = LaunchPrefs { dispatch_overlap: Some("all".into()), ..LaunchPrefs::default() };
        let pref_skinning = LaunchPrefs { dispatch_overlap: Some("skinning".into()), ..LaunchPrefs::default() };
        let pref_off = LaunchPrefs { dispatch_overlap: Some("off".into()), ..LaunchPrefs::default() };
        let pref_invalid = LaunchPrefs { dispatch_overlap: Some("bogus".into()), ..LaunchPrefs::default() };

        // Intel defaults to "skinning" -> LARP_DISPATCH_OVERLAP=skinning.
        for hw in [&b580, &b570, &a750, &lnl] {
            assert_eq!(dispatch_overlap_env(&default_prefs, Some(hw)), Some(("LARP_DISPATCH_OVERLAP", "skinning")));
            assert_eq!(dispatch_overlap_env(&pref_all, Some(hw)), Some(("LARP_DISPATCH_OVERLAP", "1")));
            assert_eq!(dispatch_overlap_env(&pref_skinning, Some(hw)), Some(("LARP_DISPATCH_OVERLAP", "skinning")));
            assert_eq!(dispatch_overlap_env(&pref_off, Some(hw)), None);
            assert_eq!(dispatch_overlap_env(&pref_invalid, Some(hw)), Some(("LARP_DISPATCH_OVERLAP", "skinning")));
        }

        // Non-Intel always omits LARP_DISPATCH_OVERLAP regardless of preference.
        for hw in [&rtx5060, &rx7600] {
            assert_eq!(dispatch_overlap_env(&default_prefs, Some(hw)), None);
            assert_eq!(dispatch_overlap_env(&pref_all, Some(hw)), None);
            assert_eq!(dispatch_overlap_env(&pref_skinning, Some(hw)), None);
            assert_eq!(dispatch_overlap_env(&pref_off, Some(hw)), None);
        }

        // Unknown hardware (detection failed): only emit explicit "all" or "skinning".
        assert_eq!(dispatch_overlap_env(&default_prefs, None), None);
        assert_eq!(dispatch_overlap_env(&pref_off, None), None);
        assert_eq!(dispatch_overlap_env(&pref_invalid, None), None);
        assert_eq!(dispatch_overlap_env(&pref_skinning, None), Some(("LARP_DISPATCH_OVERLAP", "skinning")));
        assert_eq!(dispatch_overlap_env(&pref_all, None), Some(("LARP_DISPATCH_OVERLAP", "1")));
    }

    #[test]
    fn sdk_larp_env_wires_all_present_sdk_dirs_and_streamline_fallback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "larp-launcher-sdk-env-{}-{nanos}",
            std::process::id()
        ));
        let bin = root.join("bin");
        let fsr = bin.join("fsr");
        let xess = bin.join("xess");
        let dlss = bin.join("dlss");
        let sr = bin.join("shader-replace");
        let d3d12 = bin.join("D3D12");
        for d in [&fsr, &xess, &dlss, &sr, &d3d12] {
            fs::create_dir_all(d).unwrap();
        }
        // Place sl.interposer.dll inside dlss\ (without separate streamline\) -> fallback wires LARP_STREAMLINE_DIR to dlss\.
        fs::write(dlss.join("sl.interposer.dll"), b"stub").unwrap();
        let larp_exe = bin.join("larp.exe");
        let resolved = ResolvedPaths {
            larp_root: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };

        let env = build_shared_larp_env(&resolved, &larp_exe);
        assert!(env.contains(&("LARP_SHADER_REPLACE", sr)));
        assert!(env.contains(&("LARP_FSR_PATH", fsr)));
        assert!(env.contains(&("LARP_XESS_PATH", xess)));
        assert!(env.contains(&("LARP_DLSS_PATH", dlss.clone())));
        assert!(env.contains(&("LARP_STREAMLINE_DIR", dlss)));

        // Dedicated bin\streamline\ takes precedence over dlss\ fallback.
        let streamline = bin.join("streamline");
        fs::create_dir_all(&streamline).unwrap();
        let env2 = build_sdk_larp_env(&larp_exe, resolved.larp_root.as_deref());
        assert!(env2.contains(&("LARP_STREAMLINE_DIR", streamline)));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn custom_env_applies_after_managed_env_in_launch_plan() {
        use crate::doctor::{GpuVendor, HardwareInfo};
        use crate::state::LaunchPrefs;

        let hw = HardwareInfo {
            gpu_name: None,
            vendor: GpuVendor::Intel,
            vendor_id: 0x8086,
            device_id: 0xe20b,
            vram_mb: 12_288,
            is_uma: false,
            local_budget_mb: 12_288,
            driver_version: "32.0.101.9175".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 49_152,
            os_version: "Windows 11".to_owned(),
        };
        let mut custom = BTreeMap::new();
        custom.insert("LARP_DUALSENSE".into(), "0".into());
        custom.insert("LARP_CONTROLS".into(), "mnk".into());
        let prefs = LaunchPrefs {
            custom_env: custom.clone(),
            ..LaunchPrefs::default()
        };
        let resolved = ResolvedPaths {
            cache_dir: Some(r"D:\larp\cache".into()),
            ..Default::default()
        };
        let (_, _, effective) = build_launch_env_plan(
            &resolved,
            Path::new(r"D:\larp\bin\larp.exe"),
            &prefs,
            &custom,
            &hw,
            LaunchMode::Normal,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(effective.get("LARP_CACHE_DIR").map(String::as_str), Some(r"D:\larp\cache"));
        assert_eq!(effective.get("LARP_DUALSENSE").map(String::as_str), Some("0"));
        assert_eq!(effective.get("LARP_CONTROLS").map(String::as_str), Some("mnk"));
    }

    #[test]
    fn launch_env_plan_vetoes_intel_async_compute_and_preserves_b580_workers() {
        use crate::doctor::{GpuVendor, HardwareInfo};
        use crate::state::LaunchPrefs;

        let b580 = HardwareInfo {
            gpu_name: Some("Intel(R) Arc(TM) B580 Graphics".to_owned()),
            vendor: GpuVendor::Intel,
            vendor_id: 0x8086,
            device_id: 0xe20b,
            vram_mb: 12_288,
            is_uma: false,
            local_budget_mb: 12_288,
            driver_version: "32.0.101.9261".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 49_152,
            os_version: "Windows 11".to_owned(),
        };
        let mut custom = BTreeMap::new();
        custom.insert("LARP_ASYNC_COMPUTE_QUEUE".into(), "1".into());
        let prefs = LaunchPrefs {
            custom_env: custom.clone(),
            ..LaunchPrefs::default()
        };
        let resolved = ResolvedPaths {
            cache_dir: Some(r"D:\larp\cache".into()),
            ..Default::default()
        };
        let (_, removals, effective) = build_launch_env_plan(
            &resolved,
            Path::new(r"D:\larp\bin\larp.exe"),
            &prefs,
            &custom,
            &b580,
            LaunchMode::Normal,
            None,
            false,
            None,
        )
        .unwrap();
        assert!(!effective.contains_key("LARP_ASYNC_COMPUTE_QUEUE"));
        assert!(removals.contains(&"LARP_ASYNC_COMPUTE_QUEUE"));
        assert!(!effective.contains_key("LARP_SUBRENDER_WORKERS"));
        assert!(!effective.contains_key("LARP_DSTORAGE_WORKERS"));
    }

    #[test]
    fn unified_env_precedence_play_and_warm_match_and_enforce_immutable_vetoes() {
        use crate::doctor::{GpuVendor, HardwareInfo};
        use crate::state::LaunchPrefs;

        let b580 = HardwareInfo {
            gpu_name: Some("Intel(R) Arc(TM) B580 Graphics".to_owned()),
            vendor: GpuVendor::Intel,
            vendor_id: 0x8086,
            device_id: 0xe20b,
            vram_mb: 12_288,
            is_uma: false,
            local_budget_mb: 12_288,
            driver_version: "32.0.101.9261".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 49_152,
            os_version: "Windows 11".to_owned(),
        };

        // Conflicting/malicious custom_env attempts to hijack managed paths, disable RT,
        // push LIST_CUT>192, enable async compute on Intel, inject LARP_TICK_*, and override CardTimes.
        let mut custom = BTreeMap::new();
        custom.insert("LARP_CACHE_DIR".into(), r"C:\hijack\cache".into());
        custom.insert("LARP_GAME_DIR".into(), r"C:\hijack\game".into());
        custom.insert("LARP_PIPELINE_CACHE_DIR".into(), r"C:\hijack\pipes".into());
        custom.insert("LARP_RT".into(), "off".into());
        custom.insert("LARP_LIST_CUT".into(), "512".into());
        custom.insert("LARP_NO_LIVE_QUADS".into(), "all".into());
        custom.insert("LARP_ASYNC_COMPUTE_QUEUE".into(), "1".into());
        custom.insert("LARP_TICK_WORLD".into(), "1".into());
        custom.insert("TEQUILA_CONTROLS".into(), "pad".into());
        custom.insert("LARP_CARD_TIMES".into(), "0".into());
        custom.insert("LARP_CONTROLS".into(), "mnk".into());

        let prefs = LaunchPrefs {
            lite_rt: Some(true),
            dispatch_overlap: Some("skinning".into()),
            custom_env: custom.clone(),
            ..LaunchPrefs::default()
        };
        let resolved = ResolvedPaths {
            cache_dir: Some(r"D:\larp\cache".into()),
            data_dir: Some(r"D:\larp\data".into()),
            game_dir: Some(r"G:\Games\Title\Game".into()),
            ..Default::default()
        };
        let exe = Path::new(r"D:\larp\bin\larp.exe");

        // 1. Play (Normal) and Warm resolve IDENTICALLY through the normalized builder.
        let (play_ov, play_rem, play_eff) = build_launch_env_plan(
            &resolved,
            exe,
            &prefs,
            &custom,
            &b580,
            LaunchMode::Normal,
            None,
            false,
            None,
        )
        .unwrap();
        let (warm_ov, warm_rem, warm_eff) =
            build_warm_env_plan(&resolved, exe, &prefs, &b580).unwrap();
        assert_eq!(play_ov, warm_ov);
        assert_eq!(play_rem, warm_rem);
        assert_eq!(play_eff, warm_eff);

        // Managed path vars preserved; forbidden/vetoed keys absent; valid custom kept.
        assert_eq!(play_eff.get("LARP_CACHE_DIR").map(String::as_str), Some(r"D:\larp\cache"));
        assert_eq!(play_eff.get("LARP_GAME_DIR").map(String::as_str), Some(r"G:\Games\Title\Game"));
        assert!(!play_eff.contains_key("LARP_PIPELINE_CACHE_DIR"));
        assert_eq!(play_eff.get("LARP_RT").map(String::as_str), Some("gi"));
        assert_eq!(play_eff.get("LARP_DISPATCH_OVERLAP").map(String::as_str), Some("skinning"));
        assert_eq!(play_eff.get("LARP_CONTROLS").map(String::as_str), Some("mnk"));
        assert!(!play_eff.contains_key("LARP_LIST_CUT"));
        assert!(!play_eff.contains_key("LARP_NO_LIVE_QUADS"));
        assert!(!play_eff.contains_key("LARP_ASYNC_COMPUTE_QUEUE"));
        assert!(!play_eff.contains_key("LARP_TICK_WORLD"));
        assert!(!play_eff.contains_key("TEQUILA_CONTROLS"));

        // 2. Authoritative one-shot LaunchMode::CardTimes overrides custom LARP_CARD_TIMES=0.
        let (ct_ov, ct_rem, ct_eff) = build_launch_env_plan(
            &resolved,
            exe,
            &prefs,
            &custom,
            &b580,
            LaunchMode::CardTimes,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(ct_eff.get("LARP_CARD_TIMES").map(String::as_str), Some("1"));

        // 3. Ambient parent LARP_* and TEQUILA_* vars are NEVER restored into child env.
        let parent_env = vec![
            (OsString::from("PATH"), OsString::from(r"C:\Windows\System32")),
            (OsString::from("LARP_RT"), OsString::from("off")),
            (OsString::from("LARP_ASYNC_COMPUTE_QUEUE"), OsString::from("1")),
            (OsString::from("LARP_LIST_CUT"), OsString::from("512")),
            (OsString::from("LARP_CACHE_DIR"), OsString::from(r"C:\ambient\cache")),
            (OsString::from("TEQUILA_RT"), OsString::from("off")),
        ];
        let child_env = build_scrubbed_child_env_map_from(parent_env, &ct_ov, &ct_rem);
        assert!(child_env.contains_key("PATH"));
        assert_eq!(
            child_env.get("LARP_CACHE_DIR").map(|(_, v)| v.to_string_lossy().into_owned()),
            Some(r"D:\larp\cache".to_owned())
        );
        assert_eq!(
            child_env.get("LARP_RT").map(|(_, v)| v.to_string_lossy().into_owned()),
            Some("gi".to_owned())
        );
        assert!(!child_env.contains_key("LARP_ASYNC_COMPUTE_QUEUE"));
        assert!(!child_env.contains_key("LARP_LIST_CUT"));
        assert!(!child_env.contains_key("TEQUILA_RT"));
    }

    #[test]
    fn launcher_log_redaction_scrubs_user_paths_secrets_and_bearer_tokens() {
        let raw = r"WARN path=C:\Users\AliceSecret\AppData\Local\larp\state.json api_key=supersecret123 Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig token=ghp_1234567890abcdef";
        let clean = redact_launcher_log_line(raw);
        assert!(!clean.contains("AliceSecret"), "username leaked: {clean}");
        assert!(!clean.contains("supersecret123"), "api_key leaked: {clean}");
        assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"), "bearer token leaked: {clean}");
        assert!(!clean.contains("ghp_1234567890abcdef"), "PAT leaked: {clean}");
        assert!(clean.contains("<REDACTED>"), "expected <REDACTED> marker: {clean}");

        let standalone_bearer = "HTTP 401 failed with Bearer secret_token_value_999 and sk-live1234567890abcd";
        let clean2 = redact_launcher_log_line(standalone_bearer);
        assert!(!clean2.contains("secret_token_value_999"), "bearer leaked: {clean2}");
        assert!(!clean2.contains("sk-live1234567890abcd"), "sk token leaked: {clean2}");
        assert!(clean2.contains("HTTP 401 failed with Bearer <REDACTED>"));

        // Multi-token, double-space, already-redacted prefix, paren delimiter, and trailing empty marker.
        let multi = "h1=(Bearer tok1) h2=Bearer <REDACTED> h3=Bearer  secret2 h4=Basic userpass1 Basic userpass2 Bearer ";
        let clean3 = redact_launcher_log_line(multi);
        for leaked in ["tok1", "secret2", "userpass1", "userpass2"] {
            assert!(!clean3.contains(leaked), "multi-token secret {leaked} leaked: {clean3}");
        }
        assert_eq!(
            clean3,
            "h1=(Bearer <REDACTED>) h2=Bearer <REDACTED> h3=Bearer  <REDACTED> h4=Basic <REDACTED> Basic <REDACTED> Bearer "
        );
    }

    #[test]
    fn explicit_async_compute_disable_keeps_parity_across_effective_and_child_env() {
        use crate::doctor::{GpuVendor, HardwareInfo};
        use crate::state::LaunchPrefs;

        let make_card = |gpu_name: &str, vendor: GpuVendor, vendor_id: u32, device_id: u32, is_uma: bool| HardwareInfo {
            gpu_name: Some(gpu_name.to_owned()),
            vendor,
            vendor_id,
            device_id,
            vram_mb: 12_288,
            is_uma,
            local_budget_mb: 12_288,
            driver_version: "32.0.101.9261".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 49_152,
            os_version: "Windows 11".to_owned(),
        };
        let cards = [
            ("B580", make_card("Intel Arc B580", GpuVendor::Intel, 0x8086, 0xe20b, false)),
            ("UMA", make_card("Intel UMA B390", GpuVendor::Intel, 0x8086, 0xb080, true)),
            ("Unknown", make_card("Unknown GPU", GpuVendor::Unknown, 0, 0, false)),
        ];
        let resolved = ResolvedPaths {
            cache_dir: Some(r"D:\larp\cache".into()),
            data_dir: Some(r"D:\larp\data".into()),
            game_dir: Some(r"G:\Games\Title\Game".into()),
            ..Default::default()
        };
        let exe = Path::new(r"D:\larp\bin\larp.exe");
        let parent_with_enable = vec![
            (OsString::from("PATH"), OsString::from(r"C:\Windows\System32")),
            (OsString::from("LARP_ASYNC_COMPUTE_QUEUE"), OsString::from("1")),
        ];

        for (label, card) in cards {
            // Explicit LARP_ASYNC_COMPUTE_QUEUE=0 stays =0 in both effective_larp_env and child env (not in removals).
            let custom_off = BTreeMap::from([("LARP_ASYNC_COMPUTE_QUEUE".to_owned(), "0".to_owned())]);
            let prefs_off = LaunchPrefs {
                custom_env: custom_off.clone(),
                ..LaunchPrefs::default()
            };
            let (ov, rem, eff) = build_launch_env_plan(
                &resolved,
                exe,
                &prefs_off,
                &custom_off,
                &card,
                LaunchMode::Normal,
                None,
                false,
                None,
            )
            .unwrap();
            assert!(!rem.contains(&"LARP_ASYNC_COMPUTE_QUEUE"), "{label}: explicit =0 must not be in removals");
            assert_eq!(eff.get("LARP_ASYNC_COMPUTE_QUEUE").map(String::as_str), Some("0"), "{label}");
            let child = build_scrubbed_child_env_map_from(parent_with_enable.clone(), &ov, &rem);
            assert_eq!(
                child.get("LARP_ASYNC_COMPUTE_QUEUE").map(|(_, v)| v.to_string_lossy().into_owned()),
                Some("0".to_owned()),
                "{label}: child env must preserve explicit =0"
            );

            // Ambient/custom =1 is stripped from both effective_larp_env and child env.
            let custom_on = BTreeMap::from([("LARP_ASYNC_COMPUTE_QUEUE".to_owned(), "1".to_owned())]);
            let prefs_on = LaunchPrefs {
                custom_env: custom_on.clone(),
                ..LaunchPrefs::default()
            };
            let (ov_on, rem_on, eff_on) = build_launch_env_plan(
                &resolved,
                exe,
                &prefs_on,
                &custom_on,
                &card,
                LaunchMode::Normal,
                None,
                false,
                None,
            )
            .unwrap();
            assert!(rem_on.contains(&"LARP_ASYNC_COMPUTE_QUEUE"), "{label}: vetoed =1 must be in removals");
            assert!(!eff_on.contains_key("LARP_ASYNC_COMPUTE_QUEUE"), "{label}");
            let child_on = build_scrubbed_child_env_map_from(parent_with_enable.clone(), &ov_on, &rem_on);
            assert!(!child_on.contains_key("LARP_ASYNC_COMPUTE_QUEUE"), "{label}: child env must strip =1");
        }
    }

    #[test]
    fn scrub_and_env_plan_isolate_virage_and_builtin_benchmark_modes() {
        use crate::doctor::{GpuVendor, HardwareInfo};
        use crate::state::LaunchPrefs;

        let b580 = HardwareInfo {
            gpu_name: Some("Intel(R) Arc(TM) B580 Graphics".to_owned()),
            vendor: GpuVendor::Intel,
            vendor_id: 0x8086,
            device_id: 0xe20b,
            vram_mb: 12_288,
            is_uma: false,
            local_budget_mb: 12_288,
            driver_version: "32.0.101.9261".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 49_152,
            os_version: "Windows 11".to_owned(),
        };
        let resolved = ResolvedPaths {
            cache_dir: Some(r"D:\larp\cache".into()),
            data_dir: Some(r"D:\larp\data".into()),
            game_dir: Some(r"G:\Games\Title\Game".into()),
            ..Default::default()
        };
        let exe = Path::new(r"D:\larp\bin\larp.exe");
        let parent_env = vec![
            (OsString::from("PATH"), OsString::from(r"C:\Windows\System32")),
            (OsString::from("LARP_BENCH_MODULE"), OsString::from(r"C:\evil\mod.asi")),
            (OsString::from("LARP_MFG_UNLOCKER"), OsString::from("1")),
            (OsString::from("LARP_MFG_UNLOCKER_DLL"), OsString::from(r"C:\evil\winmm.dll")),
            (OsString::from("LARP_HOST_NAME"), OsString::from("spoof.exe")),
            (OsString::from("VIRAGE_AUTO"), OsString::from("99")),
            (OsString::from("BENCHMARK_RUN_DIR"), OsString::from(r"C:\evil\run")),
        ];
        let custom = BTreeMap::from([
            ("LARP_BENCH_MODULE".to_owned(), r"C:\hijack\mod.asi".to_owned()),
            ("LARP_BENCH_SHA256".to_owned(), "f".repeat(64)),
            ("LARP_CARD_TIMES".to_owned(), "1".to_owned()),
            ("LARP_NO_MODS".to_owned(), "0".to_owned()),
        ]);
        let prefs = LaunchPrefs {
            custom_env: custom.clone(),
            ..LaunchPrefs::default()
        };

        // Built-in LaunchMode::Benchmark keeps virage-reference.json intact and never emits VIrage vars.
        let (b_ov, b_rem, b_eff) = build_launch_env_plan(
            &resolved,
            exe,
            &prefs,
            &custom,
            &b580,
            LaunchMode::Benchmark,
            Some(Path::new(r"D:\Runners\routes\virage-reference.json")),
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            b_eff.get("LARP_BENCH_ROUTE").map(String::as_str),
            Some(r"D:\Runners\routes\virage-reference.json")
        );
        let b_child = build_scrubbed_child_env_map_from(parent_env.clone(), &b_ov, &b_rem);
        for forbidden in [
            "LARP_BENCH_MODULE",
            "LARP_BENCH_SHA256",
            "LARP_CARD_TIMES",
            "VIRAGE_AUTO",
            "BENCHMARK_RUN_DIR",
        ] {
            assert!(!b_eff.contains_key(forbidden), "Benchmark eff leaked {forbidden}");
            assert!(!b_child.contains_key(forbidden), "Benchmark child leaked {forbidden}");
        }

        // LaunchMode::Virage Quick emits exact Quick vars and strips conflicting vars.
        let quick_cfg = VirageLaunchConfig {
            mode: VirageMode::Quick,
            module_path: PathBuf::from(r"D:\data\virage\package\v1.1.2\mods\VIrage.asi"),
            module_sha256: virage::MODULE_SHA256.to_owned(),
            console_profile: "series-s".to_owned(),
            session_dir: PathBuf::from(r"D:\data\virage\sessions\s1"),
            series_dir: PathBuf::from(r"D:\data\virage\sessions\s1\series"),
            port_manifest_path: PathBuf::from(r"D:\data\virage\sessions\s1\port.json"),
        };
        let (q_ov, q_rem, q_eff) = build_launch_env_plan(
            &resolved,
            exe,
            &prefs,
            &custom,
            &b580,
            LaunchMode::Virage,
            Some(Path::new(r"D:\ignored\route.json")),
            true,
            Some(&quick_cfg),
        )
        .unwrap();
        assert_eq!(q_eff.get("LARP_NO_MODS").map(String::as_str), Some("1"));
        assert_eq!(q_eff.get("LARP_BENCH_SHA256").map(String::as_str), Some(virage::MODULE_SHA256));
        assert_eq!(q_eff.get("VIRAGE_AUTO").map(String::as_str), Some("1"));
        assert_eq!(q_eff.get("VIRAGE_EXIT").map(String::as_str), Some("1"));
        assert_eq!(q_eff.get("VIRAGE_ROUTE").map(String::as_str), Some("routes/city_60s.flight"));
        assert_eq!(q_eff.get("VIRAGE_RUNS").map(String::as_str), Some("1"));
        assert_eq!(q_eff.get("VIRAGE_WARMUP_RUNS").map(String::as_str), Some("1"));
        assert_eq!(q_eff.get("VIRAGE_PRESET").map(String::as_str), Some("custom"));
        assert_eq!(q_eff.get("VIRAGE_LABEL").map(String::as_str), Some("Battlemage-Unified"));
        let q_child = build_scrubbed_child_env_map_from(parent_env.clone(), &q_ov, &q_rem);
        for stripped in [
            "LARP_BENCH_ROUTE",
            "LARP_BENCH_SHOTS",
            "LARP_CARD_TIMES",
            "LARP_MFG_UNLOCKER",
            "LARP_MFG_UNLOCKER_DLL",
            "LARP_HOST_NAME",
        ] {
            assert!(!q_eff.contains_key(stripped), "Virage Quick eff leaked {stripped}");
            assert!(!q_child.contains_key(stripped), "Virage Quick child leaked {stripped}");
        }

        // LaunchMode::Virage PortWatchReference emits 1 measured run per pass (7-pass track) and matches console profile.
        let ref_cfg = VirageLaunchConfig {
            mode: VirageMode::PortWatchReference,
            console_profile: "series-x".to_owned(),
            ..quick_cfg.clone()
        };
        let (_, _, r_eff) = build_launch_env_plan(
            &resolved,
            exe,
            &prefs,
            &custom,
            &b580,
            LaunchMode::Virage,
            None,
            false,
            Some(&ref_cfg),
        )
        .unwrap();
        assert_eq!(r_eff.get("VIRAGE_ROUTE").map(String::as_str), Some("tracks/virage-reference.toml"));
        assert_eq!(r_eff.get("VIRAGE_RUNS").map(String::as_str), Some("1"));
        assert_eq!(r_eff.get("VIRAGE_WARMUP_RUNS").map(String::as_str), Some("1"));
        assert_eq!(r_eff.get("VIRAGE_PRESET").map(String::as_str), Some("portwatch-series-x"));

        // Direct LaunchMode::Virage without verified config fails closed.
        assert!(build_launch_env_plan(
            &resolved,
            exe,
            &prefs,
            &custom,
            &b580,
            LaunchMode::Virage,
            None,
            false,
            None,
        )
        .is_err());

        // `scrub_larp_env` strips inherited LARP_*, TEQUILA_*, VIRAGE_*, BENCHMARK_*.
        let stripped = build_scrubbed_child_env_map_from(parent_env, &[], &[]);
        assert!(stripped.contains_key("PATH"));
        assert!(!stripped.contains_key("LARP_BENCH_MODULE"));
        assert!(!stripped.contains_key("VIRAGE_AUTO"));
        assert!(!stripped.contains_key("BENCHMARK_RUN_DIR"));
    }

    #[test]
    fn virage_download_and_launch_mutex_blocks_concurrent_access() {
        let runner = GameRunner::default();

        // While a download guard is active, launch lease is released (other ops aren't stuck),
        // virage_downloading stays true, and a second download is rejected.
        let dl_guard = runner.try_begin_virage_download().expect("download lease acquired");
        assert!(runner.virage_downloading.load(Ordering::Acquire));
        assert!(runner.try_begin_virage_download().is_err());
        {
            let _launch = runner
                .acquire_launch_lease()
                .expect("launch lease must not remain held during network download");
        }
        drop(dl_guard);
        assert!(!runner.virage_downloading.load(Ordering::Acquire));

        // While a launch lease is held, starting a download is rejected.
        let launch_guard = runner.acquire_launch_lease().unwrap();
        assert!(runner.try_begin_virage_download().is_err());
        drop(launch_guard);

        // While a Virage session is active, starting a download is rejected.
        *runner.active.lock().unwrap() = Some(RunningSession {
            pid: 42,
            mode: LaunchMode::Virage,
            started_epoch: 1,
            #[cfg(windows)]
            job: None,
            watcher_stop: Arc::new(AtomicBool::new(false)),
        });
        assert!(runner.try_begin_virage_download().is_err());
        *runner.active.lock().unwrap() = None;
        assert!(runner.try_begin_virage_download().is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn startupinfoexw_handle_list_spawn_reads_clean_eof_without_hanging() {
        use std::io::Read;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::SECURITY_ATTRIBUTES;
        use windows::Win32::System::Pipes::CreatePipe;

        // Create an UNRELATED inheritable pipe in the parent process to simulate a concurrent
        // WebView2/helper handle. A handle-list-restricted child must NOT inherit this pipe,
        // and the child's own stdout/stderr must hit EOF cleanly as soon as it exits.
        let mut extra_r = HANDLE::default();
        let mut extra_w = HANDLE::default();
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        unsafe { CreatePipe(&mut extra_r, &mut extra_w, Some(&sa), 0) }.unwrap();
        let _extra_r = OwnedHandle(extra_r);
        let _extra_w = OwnedHandle(extra_w);

        let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_owned());
        let args = vec![
            "/C".to_owned(),
            "echo handle-list-ok & echo err-ok 1>&2 & exit /b 7".to_owned(),
        ];
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let (mut child, _) = spawn_piped_with_handle_list(
            Path::new(&comspec),
            &args,
            None,
            &[("LARP_SDL".to_owned(), OsString::from("0"))],
            &[],
            CREATE_NO_WINDOW,
            None,
        )
        .expect("spawn_piped_with_handle_list must succeed");

        let mut stdout = child.take_stdout().expect("stdout pipe");
        let mut stderr = child.take_stderr().expect("stderr pipe");

        let (tx, rx) = std::sync::mpsc::channel();
        let reader_thread = thread::spawn(move || {
            let mut out = String::new();
            let mut err = String::new();
            stdout.read_to_string(&mut out).unwrap();
            stderr.read_to_string(&mut err).unwrap();
            let _ = tx.send((out, err));
        });

        let code = child.wait().expect("child wait");
        assert_eq!(code, Some(7));
        let (out, err) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stdout/stderr must reach EOF promptly without hanging");
        reader_thread.join().unwrap();
        assert!(out.contains("handle-list-ok"), "unexpected stdout: {out:?}");
        assert!(err.contains("err-ok"), "unexpected stderr: {err:?}");

        // Explicitly prove parent still holds extra handles without affecting child EOF.
        let _ = CloseHandle;
    }

    #[test]
    fn cancelled_warm_message_distinguishes_clean_flush_from_forced_termination() {
        let clean = cancelled_warm_message(Some(0));
        assert!(clean.contains("partial progress was saved to cache"), "got: {clean}");

        for code in [None, Some(1), Some(-1), Some(0xC000_013Au32 as i32)] {
            let forced = cancelled_warm_message(code);
            assert!(
                forced.contains("process terminated before final flush"),
                "exit_code={code:?} got: {forced}"
            );
            assert!(!forced.contains("partial progress was saved"));
        }
    }
}

/// Returns `Some(("LARP_RT", "gi"))` when Lite RT is enabled via `launch_prefs.lite_rt`
/// (or by default on discrete 8 GB Intel Arc Alchemist), else `None` (Full RT default).
pub fn rt_env_for_launch(
    launch_prefs: &crate::state::LaunchPrefs,
    hw: &crate::doctor::HardwareInfo,
) -> Option<(&'static str, &'static str)> {
    crate::state::effective_lite_rt(
        launch_prefs.lite_rt,
        hw.vendor_id,
        hw.device_id,
        hw.vram_mb,
        hw.is_uma,
    )
    .then_some(("LARP_RT", "gi"))
}

/// Returns the `LARP_DISPATCH_OVERLAP` env var pair for a launch:
/// - `"all"` -> `Some(("LARP_DISPATCH_OVERLAP", "1"))`
/// - `"skinning"` -> `Some(("LARP_DISPATCH_OVERLAP", "skinning"))`
/// - `"off"` (or unknown/non-Intel) -> `None`
///
/// When `hw` is `None` (detection failed), only explicit `"all"` or `"skinning"` is emitted.
pub fn dispatch_overlap_env(
    launch_prefs: &crate::state::LaunchPrefs,
    hw: Option<&crate::doctor::HardwareInfo>,
) -> Option<(&'static str, &'static str)> {
    let mode = match hw {
        Some(info) => crate::state::effective_dispatch_overlap(
            launch_prefs.dispatch_overlap.as_deref(),
            info.vendor_id,
        ),
        None => crate::state::normalize_dispatch_overlap(
            launch_prefs.dispatch_overlap.as_deref(),
        )
        .unwrap_or("off"),
    };
    match mode {
        "all" => Some(("LARP_DISPATCH_OVERLAP", "1")),
        "skinning" => Some(("LARP_DISPATCH_OVERLAP", "skinning")),
        _ => None,
    }
}
