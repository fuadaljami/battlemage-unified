//! Opt-in `LARP_BENCH_ROUTE` script-context detour for build 1.0.2.1.
//!
//! Strictly inert when `LARP_BENCH_ROUTE` is unset or empty: no detour is
//! installed, no memory is allocated, and no per-frame code runs.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use larp_game::bench::{
    BenchConfig, BenchHost, BenchRunner, BenchShots, ReportMeta, RunnerPhaseKind, ScriptElection,
    Zone, resolve_report_path, resolve_shots_dir, sanitize_filename_segment,
    utc_now_stamp_and_iso, write_report_atomic, zone_shot_filename,
};
use larp_game::bench_natives::{
    self, BUILD_1_0_2_1_PREFIX, Binding, GET_FRAME_COUNT_BINDING, GET_ID_OF_THIS_THREAD_BINDING,
    Native, PLAYER_PED_BINDING, PLAYER_PED_DISPLACED, SCRIPTED_CAMERA,
};
use larp_gpu::overlay::bench::{BenchHudPhase, BenchHudSnapshot};

/// Throttle HUD pill updates to ~5 Hz (plus immediate push on phase changes).
const HUD_REFRESH: Duration = Duration::from_millis(200);

/// Re-assert camera ownership immediately when `IS_CAM_RENDERING` drops; if the
/// title still refuses to show the camera after this window, destroy and remake
/// it on the current script thread (matching `larc-linux` `route.rs`).
const NOT_SHOWN: Duration = Duration::from_millis(500);
const MAX_NOT_SHOWN_REMAKES: u32 = 3;

#[repr(C)]
struct ScriptContext {
    args: *mut u64,
    ret: *mut u64,
    argc: i32,
    retc: i32,
}

type ScriptHandler = unsafe extern "win64" fn(*mut ScriptContext);

#[repr(align(16))]
struct Cells<const N: usize>([u64; N]);

struct ActiveBench {
    base: usize,
    runner: BenchRunner,
    election: ScriptElection,
    last_wall: Instant,
    cam: u64,
    cam_thread: i32,
    unseen_since: Option<Instant>,
    not_shown: u32,
    cam_remakes: u32,
    ped: [u64; 2],
    last_pos: [f32; 3],
    vel_elapsed_s: f64,
    fov: f32,
    clock_paused: bool,
    weather_frozen: bool,
    ped_frozen: bool,
    out_path: Option<PathBuf>,
    run_stamp: String,
    run_timestamp_utc: String,
    last_hud_push: Option<Instant>,
    last_hud_phase: Option<RunnerPhaseKind>,
}

fn default_logs_dir() -> PathBuf {
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("..").join("logs")
}

fn hud_phase(kind: RunnerPhaseKind) -> BenchHudPhase {
    match kind {
        RunnerPhaseKind::WaitFadeIn => BenchHudPhase::WaitFadeIn,
        RunnerPhaseKind::Settle => BenchHudPhase::Settle,
        RunnerPhaseKind::Sampling => BenchHudPhase::Sampling,
        RunnerPhaseKind::Done => BenchHudPhase::Done,
    }
}

fn publish_hud(runner: &BenchRunner) {
    let s = runner.status_snapshot();
    larp_gpu::overlay::bench::update(BenchHudSnapshot {
        route_name: s.route_name,
        zone_index: s.zone_index,
        zone_count: s.zone_count,
        zone_name: s.zone_name,
        phase: hud_phase(s.phase_kind),
        progress_pct: s.progress_pct,
        running_fps: s.running_fps,
    });
}

fn export_report(
    runner: &BenchRunner,
    out_path: Option<&std::path::Path>,
    run_stamp: &str,
    run_timestamp_utc: &str,
) {
    let commit_sha = crate::header::commit().to_owned();
    let (adapter_name, driver_version) = larp_gpu::adapter_info();
    let console_profile = match larp_gpu::console::current() {
        larp_gpu::console::Console::SeriesS => "series-s",
        larp_gpu::console::Console::SeriesX => "series-x",
    }
    .to_owned();
    let report = runner.build_report(ReportMeta {
        timestamp_utc: run_timestamp_utc.to_owned(),
        commit_sha: commit_sha.clone(),
        adapter_name,
        driver_version,
        console_profile,
    });
    let path = resolve_report_path(
        out_path,
        &default_logs_dir(),
        run_stamp,
        &commit_sha,
        runner.route_name(),
    );
    match write_report_atomic(&path, &report.to_json()) {
        Ok(()) => tracing::info!("bench: report written path={}", path.display()),
        Err(e) => tracing::warn!(path = %path.display(), error = %e, "bench: failed to write JSON report"),
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static STATE: Mutex<Option<ActiveBench>> = Mutex::new(None);

fn holds_in_image(base: usize, image_size: usize, rva: usize, expected: &[u8]) -> bool {
    let Some(end) = rva.checked_add(expected.len()) else {
        return false;
    };
    if end > image_size {
        return false;
    }
    let Some(ptr) = base.checked_add(rva) else {
        return false;
    };
    // SAFETY: caller supplies the mapped title image range `[base, base + image_size)`.
    unsafe { std::slice::from_raw_parts(ptr as *const u8, expected.len()) == expected }
}

fn call_raw(base: usize, b: &Binding, input: &[u64], retc: i32, forward_ped: bool) -> [u64; 4] {
    debug_assert_eq!(input.len(), b.argc);
    let mut args = Cells([0u64; 9]);
    args.0[..input.len()].copy_from_slice(input);
    let mut ret = Cells([0u64; 4]);
    let mut ctx = ScriptContext {
        args: args.0.as_mut_ptr(),
        ret: ret.0.as_mut_ptr(),
        argc: input.len() as i32,
        retc,
    };
    let addr = if forward_ped {
        ORIGINAL.load(Ordering::Acquire)
    } else {
        base + b.entry
    };
    if addr == 0 {
        return [0u64; 4];
    }
    // SAFETY: verified 1.0.2.1 script VM handler ABI (`extern "win64" fn(*mut ScriptContext)`),
    // invoked synchronously from inside the title's own `PLAYER_PED_ID` handler.
    let handler: ScriptHandler = unsafe { std::mem::transmute(addr) };
    unsafe { handler(&mut ctx) };
    ret.0
}

fn pack_f32(v: f32) -> u64 {
    u64::from(v.to_bits())
}

fn pack_vec3(v: [f32; 3]) -> [u64; 2] {
    [
        u64::from(v[0].to_bits()) | (u64::from(v[1].to_bits()) << 32),
        u64::from(v[2].to_bits()),
    ]
}

/// Converts Euler angles in degrees to radians and packs them into 2 script slots,
/// matching `larc-linux` `route.rs` (`rot()`).
fn pack_rot_rad(rot_deg: [f32; 3]) -> [u64; 2] {
    pack_vec3([
        rot_deg[0].to_radians(),
        rot_deg[1].to_radians(),
        rot_deg[2].to_radians(),
    ])
}

/// Maximum accepted per-axis focus velocity (world units/sec); larger deltas
/// are treated as teleports/zone cuts and zeroed.
const MAX_FOCUS_VELOCITY: f32 = 150.0;
/// Maximum step interval (seconds) accepted for focus velocity calculation so a
/// long frame hitch during a stepped flight still produces a valid velocity.
const MAX_FOCUS_ELAPSED_S: f64 = 5.0;

fn compute_focus_velocity(last_pos: [f32; 3], pos: [f32; 3], elapsed_s: f64) -> [f32; 3] {
    if !(elapsed_s.is_finite() && elapsed_s > 0.0 && elapsed_s <= MAX_FOCUS_ELAPSED_S) {
        return [0.0; 3];
    }
    let v = [
        ((pos[0] - last_pos[0]) as f64 / elapsed_s) as f32,
        ((pos[1] - last_pos[1]) as f64 / elapsed_s) as f32,
        ((pos[2] - last_pos[2]) as f64 / elapsed_s) as f32,
    ];
    if v.iter().all(|c| c.is_finite() && c.abs() <= MAX_FOCUS_VELOCITY) {
        v
    } else {
        [0.0; 3]
    }
}

struct NativeBenchHost<'a> {
    base: usize,
    thread_id: i32,
    cam: &'a mut u64,
    cam_thread: &'a mut i32,
    unseen_since: &'a mut Option<Instant>,
    not_shown: &'a mut u32,
    cam_remakes: &'a mut u32,
    ped: &'a mut [u64; 2],
    last_pos: &'a mut [f32; 3],
    vel_elapsed_s: &'a mut f64,
    fov: f32,
    clock_paused: &'a mut bool,
    weather_frozen: &'a mut bool,
    ped_frozen: &'a mut bool,
}

impl NativeBenchHost<'_> {
    fn call(&self, native: Native, input: &[u64]) -> [u64; 4] {
        let Some(b) = bench_natives::binding(native) else {
            return [0u64; 4];
        };
        call_raw(self.base, b, input, 4, native == Native::PlayerPedId)
    }

    fn apply_cam_transform(&self, pos: [f32; 3], rot_deg: [f32; 3]) {
        if *self.cam == 0 {
            return;
        }
        let p = pack_vec3(pos);
        let r = pack_rot_rad(rot_deg);
        self.call(Native::SetCamCoord, &[*self.cam, p[0], p[1], 0]);
        self.call(Native::SetCamRot, &[*self.cam, r[0], r[1], 2, 0]);
    }

    fn create_cam(&mut self, pos: [f32; 3], rot_deg: [f32; 3]) -> bool {
        let p = pack_vec3(pos);
        let r = pack_rot_rad(rot_deg);
        let raw_cam = self.call(
            Native::CreateCameraWithParams,
            &[SCRIPTED_CAMERA, p[0], p[1], r[0], r[1], pack_f32(self.fov), 1, 2],
        )[0];
        let cam = raw_cam & 0xffff_ffff;
        if cam == 0 || cam == 0xffff_ffff {
            tracing::warn!(
                raw_cam = %format_args!("{raw_cam:#x}"),
                thread_id = self.thread_id,
                "LARP_BENCH_ROUTE: CREATE_CAMERA_WITH_PARAMS returned no camera"
            );
            return false;
        }
        *self.cam = cam;
        *self.cam_thread = self.thread_id;
        *self.unseen_since = None;
        self.call(Native::SetCamActive, &[cam, 1]);
        self.call(Native::RenderScriptCams, &[1, 0, 0, 1, 0, 0]);
        if *self.ped != [0, 0] && !*self.ped_frozen {
            self.call(Native::FreezeEntityPosition, &[self.ped[0], self.ped[1], 1]);
            *self.ped_frozen = true;
        }
        let is_cam_rendering = self.call(Native::IsCamRendering, &[cam])[0] & 0xff != 0;
        tracing::info!(
            cam,
            raw_cam = %format_args!("{raw_cam:#x}"),
            thread_id = self.thread_id,
            is_cam_rendering,
            pos = ?pos,
            rot_deg = ?rot_deg,
            "LARP_BENCH_ROUTE: scripted camera created"
        );
        true
    }

    /// Mirrors `larc-linux` `route.rs` `check()`: detects thread switches,
    /// missing cameras, and `IS_CAM_RENDERING == 0`, re-asserting immediately
    /// and recreating on the current script thread after `NOT_SHOWN`.
    fn check_cam(&mut self, pos: [f32; 3], rot_deg: [f32; 3]) {
        if *self.cam == 0 {
            self.create_cam(pos, rot_deg);
            return;
        }
        if *self.cam_thread != 0 && *self.cam_thread != self.thread_id {
            tracing::info!(
                old_cam = *self.cam,
                old_thread = *self.cam_thread,
                new_thread = self.thread_id,
                "LARP_BENCH_ROUTE: script thread changed; recreating camera on active thread"
            );
            *self.cam = 0;
            *self.cam_thread = 0;
            *self.unseen_since = None;
            if self.create_cam(pos, rot_deg) {
                *self.cam_remakes += 1;
            }
            return;
        }
        let exists = self.call(Native::DoesCamExist, &[*self.cam])[0] & 0xff != 0;
        let shown = exists
            && (*self.not_shown >= MAX_NOT_SHOWN_REMAKES
                || self.call(Native::IsCamRendering, &[*self.cam])[0] & 0xff != 0);
        if shown {
            *self.unseen_since = None;
            return;
        }
        let now = Instant::now();
        let since = *self.unseen_since.get_or_insert(now);
        if exists && now.duration_since(since) < NOT_SHOWN {
            if since == now {
                self.call(Native::SetCamActive, &[*self.cam, 1]);
                self.call(Native::RenderScriptCams, &[1, 0, 0, 1, 0, 0]);
                tracing::info!(
                    cam = *self.cam,
                    thread_id = self.thread_id,
                    "LARP_BENCH_ROUTE: camera exists but not rendering; re-asserted SET_CAM_ACTIVE + RENDER_SCRIPT_CAMS"
                );
            }
            return;
        }
        let old = *self.cam;
        let old_thread = *self.cam_thread;
        if exists {
            self.call(Native::SetCamActive, &[old, 0]);
            self.call(Native::DestroyCam, &[old, 0]);
        }
        *self.cam = 0;
        *self.cam_thread = 0;
        *self.unseen_since = None;
        if self.create_cam(pos, rot_deg) {
            *self.cam_remakes += 1;
            if exists {
                *self.not_shown += 1;
                if *self.not_shown == MAX_NOT_SHOWN_REMAKES {
                    tracing::warn!(
                        remakes = *self.cam_remakes,
                        "LARP_BENCH_ROUTE: camera reported not rendering 3 times; keeping camera unless it disappears"
                    );
                }
            }
            tracing::warn!(
                old_cam = old,
                old_thread,
                reason = if exists { "not rendering" } else { "gone" },
                new_cam = *self.cam,
                new_thread = self.thread_id,
                "LARP_BENCH_ROUTE: recreated scripted camera"
            );
        }
    }
}

impl BenchHost for NativeBenchHost<'_> {
    fn is_faded_in(&mut self) -> bool {
        let ped = self.call(Native::PlayerPedId, &[]);
        let ped_id = [ped[0], ped[1]];
        let faded = self.call(Native::IsScreenFadedIn, &[])[0] & 0xff != 0;
        if ped_id == [0, 0] || !faded {
            return false;
        }
        *self.ped = ped_id;
        true
    }

    fn setup_zone(&mut self, zone: &Zone, pos: [f32; 3]) {
        self.check_cam(pos, zone.rot);
        self.apply_cam_transform(pos, zone.rot);
        let is_cam_rendering = *self.cam != 0
            && (self.call(Native::IsCamRendering, &[*self.cam])[0] & 0xff != 0);
        tracing::info!(
            zone = %zone.name,
            cam = *self.cam,
            cam_thread = *self.cam_thread,
            thread_id = self.thread_id,
            is_cam_rendering,
            start = ?pos,
            rot_deg = ?zone.rot,
            "LARP_BENCH_ROUTE: zone camera ready"
        );
        *self.last_pos = pos;
        *self.vel_elapsed_s = 0.0;
    }

    fn set_camera(&mut self, pos: [f32; 3], rot_deg: [f32; 3]) {
        if *self.cam == 0 {
            self.create_cam(pos, rot_deg);
        }
        self.apply_cam_transform(pos, rot_deg);
        self.check_cam(pos, rot_deg);
        let p = pack_vec3(pos);
        let elapsed_s = *self.vel_elapsed_s;
        let vel = compute_focus_velocity(*self.last_pos, pos, elapsed_s);
        let clamped = pos != *self.last_pos && vel == [0.0; 3];
        if vel != [0.0; 3] || clamped {
            tracing::debug!(
                elapsed_s,
                pos = ?pos,
                vel = ?vel,
                clamped,
                "LARP_BENCH_ROUTE: focus velocity"
            );
        }
        let v = pack_vec3(vel);
        self.call(Native::SetFocusPosAndVel, &[p[0], p[1], v[0], v[1]]);
        *self.last_pos = pos;
        *self.vel_elapsed_s = 0.0;
    }

    fn maintain_camera(&mut self, pos: [f32; 3], rot_deg: [f32; 3]) {
        self.check_cam(pos, rot_deg);
    }

    fn set_env(&mut self, hour: Option<i32>, weather: Option<u32>) {
        if let Some(h) = hour {
            self.call(Native::SetClockTime, &[u64::from(h.clamp(0, 23) as u32), 0, 0, 0]);
            if !*self.clock_paused {
                self.call(Native::PauseClock, &[1]);
                *self.clock_paused = true;
            }
        }
        if let Some(w) = weather
            && w != 0
        {
            self.call(Native::SetWeatherType, &[u64::from(w), 1, 0, 1, pack_f32(0.0), 0, 0]);
            if !*self.weather_frozen {
                self.call(Native::SetWeatherTypeFrozen, &[1]);
                *self.weather_frozen = true;
            }
        }
    }

    fn capture_shot(&mut self, zone_name: &str) {
        self.capture_shot_at(1, zone_name);
    }

    fn capture_shot_at(&mut self, zone_index_1based: usize, zone_name: &str) {
        let filename = zone_shot_filename(zone_index_1based, zone_name);
        tracing::info!(
            zone = zone_name,
            file = %filename,
            "LARP_BENCH_SHOTS: queueing zone PNG capture"
        );
        larp_gpu::capture::request_bench_shot(filename);
    }

    fn capture_burst_at(&mut self, zone_index_1based: usize, zone_name: &str, count: u8) {
        if count <= 1 {
            self.capture_shot_at(zone_index_1based, zone_name);
        } else {
            let prefix = format!("{zone_index_1based:02}-{}", sanitize_filename_segment(zone_name));
            tracing::info!(
                zone = zone_name,
                prefix = %prefix,
                frames = count,
                "LARP_BENCH_SHOTS: queueing zone PNG burst"
            );
            larp_gpu::capture::request_bench_burst(prefix, count);
        }
    }

    fn is_burst_active(&self) -> bool {
        larp_gpu::capture::bench_burst_pending()
    }

    fn cancel_burst(&mut self) {
        larp_gpu::capture::cancel_bench_burst();
    }

    fn release_camera(&mut self) {
        if *self.cam != 0 {
            self.call(Native::RenderScriptCams, &[0, 0, 0, 1, 0, 0]);
            self.call(Native::SetCamActive, &[*self.cam, 0]);
            self.call(Native::DestroyCam, &[*self.cam, 0]);
            *self.cam = 0;
            *self.cam_thread = 0;
            *self.unseen_since = None;
        }
        self.call(Native::ClearFocus, &[]);
        if *self.weather_frozen {
            self.call(Native::SetWeatherTypeFrozen, &[0]);
            *self.weather_frozen = false;
        }
        if *self.clock_paused {
            self.call(Native::PauseClock, &[0]);
            *self.clock_paused = false;
        }
        if *self.ped_frozen && *self.ped != [0, 0] {
            self.call(Native::FreezeEntityPosition, &[self.ped[0], self.ped[1], 0]);
            *self.ped_frozen = false;
        }
        ENABLED.store(false, Ordering::Release);
    }

    fn log(&mut self, line: &str) {
        tracing::info!("{line}");
    }
}

unsafe extern "win64" fn player_ped_hook(ctx: *mut ScriptContext) {
    let forward = || {
        let orig = ORIGINAL.load(Ordering::Acquire);
        if orig != 0 {
            // SAFETY: saved trampoline matching `ScriptHandler` ABI.
            let handler: ScriptHandler = unsafe { std::mem::transmute(orig) };
            unsafe { handler(ctx) };
        }
    };
    if !ENABLED.load(Ordering::Relaxed) || ctx.is_null() {
        forward();
        return;
    }
    // SAFETY: title passed a valid `ScriptContext` pointer.
    let argc = unsafe { (*ctx).argc };
    if argc < 0 {
        forward();
        return;
    }
    if let Ok(mut guard) = STATE.try_lock() {
        if let Some(state) = guard.as_mut()
            && !state.runner.is_done()
        {
            let frame = call_raw(state.base, &GET_FRAME_COUNT_BINDING, &[], 1, false)[0] as u32;
            let thread_id =
                call_raw(state.base, &GET_ID_OF_THIS_THREAD_BINDING, &[], 1, false)[0] as i32;
            if state.election.admits(frame, thread_id) {
                let now = Instant::now();
                let wall_dt = now.duration_since(state.last_wall).as_secs_f64();
                state.last_wall = now;
                let frame_time_bits = call_raw(
                    state.base,
                    &bench_natives::GET_FRAME_TIME_BINDING,
                    &[],
                    4,
                    false,
                )[0] as u32;
                let game_dt = f64::from(f32::from_bits(frame_time_bits));
                let _timer_ms = call_raw(
                    state.base,
                    &bench_natives::GET_GAME_TIMER_BINDING,
                    &[],
                    4,
                    false,
                )[0] as u32;
                let dt_s = if game_dt.is_finite() && game_dt > 0.0 && game_dt < 1.0 {
                    game_dt
                } else {
                    wall_dt
                };
                if state.runner.status_snapshot().phase_kind == RunnerPhaseKind::Sampling {
                    if dt_s.is_finite() && dt_s > 0.0 {
                        state.vel_elapsed_s += dt_s;
                    }
                } else {
                    state.vel_elapsed_s = 0.0;
                }
                let mut host = NativeBenchHost {
                    base: state.base,
                    thread_id,
                    cam: &mut state.cam,
                    cam_thread: &mut state.cam_thread,
                    unseen_since: &mut state.unseen_since,
                    not_shown: &mut state.not_shown,
                    cam_remakes: &mut state.cam_remakes,
                    ped: &mut state.ped,
                    last_pos: &mut state.last_pos,
                    vel_elapsed_s: &mut state.vel_elapsed_s,
                    fov: state.fov,
                    clock_paused: &mut state.clock_paused,
                    weather_frozen: &mut state.weather_frozen,
                    ped_frozen: &mut state.ped_frozen,
                };
                state.runner.tick(dt_s, &mut host);
                let finished = state.runner.is_done();
                let phase_kind = state.runner.status_snapshot().phase_kind;
                let hud_due = finished
                    || state.last_hud_phase != Some(phase_kind)
                    || state
                        .last_hud_push
                        .is_none_or(|t| now.duration_since(t) >= HUD_REFRESH);
                if hud_due {
                    publish_hud(&state.runner);
                    state.last_hud_push = Some(now);
                    state.last_hud_phase = Some(phase_kind);
                }
                if finished {
                    if state.runner.shots_enabled()
                        && !larp_gpu::capture::wait_bench_shots_flushed(Duration::from_secs(8))
                    {
                        tracing::warn!(
                            "LARP_BENCH_SHOTS: timed out waiting for burst PNG flush before report export"
                        );
                    }
                    export_report(
                        &state.runner,
                        state.out_path.as_deref(),
                        &state.run_stamp,
                        &state.run_timestamp_utc,
                    );
                }
            }
        }
        // Keep the reentrancy lock held through the forwarded call.
        forward();
    } else {
        forward();
    }
}

/// Returns whether a detour is currently installed.
#[cfg(test)]
pub fn is_active() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Installs the `PLAYER_PED_ID` benchmark tick hook strictly when `cfg` is `Some`.
///
/// # Safety
/// `base` is the mapped title image of size `image_size` and no title thread runs yet.
pub unsafe fn install(
    cfg: Option<BenchConfig>,
    blake3_hex: &str,
    base: usize,
    image_size: usize,
) {
    let Some(cfg) = cfg else {
        return;
    };
    let route = match larp_game::bench::load_route_file(&cfg.route_path) {
        Ok(route) => route,
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %cfg.route_path.display(),
                "LARP_BENCH_ROUTE: failed to load route"
            );
            return;
        }
    };
    tracing::info!(
        route = %route.name,
        zones = route.zones.len(),
        shots = cfg.shots,
        shot_mode = ?cfg.shot_mode,
        path = %cfg.route_path.display(),
        "LARP_BENCH_ROUTE: route loaded"
    );
    larp_game::bench::report_native_readiness();
    if !blake3_hex.to_ascii_lowercase().starts_with(BUILD_1_0_2_1_PREFIX) {
        tracing::warn!("LARP_BENCH_ROUTE: not build 1.0.2.1; runner stays inert");
        return;
    }
    let report = bench_natives::verify_all(|rva, bytes| holds_in_image(base, image_size, rva, bytes));
    let helpers_ok = GET_FRAME_COUNT_BINDING
        .matches(|rva, bytes| holds_in_image(base, image_size, rva, bytes))
        && GET_ID_OF_THIS_THREAD_BINDING
            .matches(|rva, bytes| holds_in_image(base, image_size, rva, bytes));
    if !report.is_complete() || !helpers_ok {
        tracing::warn!(
            verified = report.verified.len(),
            total = bench_natives::ALL.len(),
            mismatched = ?report.mismatched,
            helpers_ok,
            "LARP_BENCH_ROUTE: native signature check failed; hook not placed"
        );
        return;
    }
    let target = base + PLAYER_PED_BINDING.entry;
    // SAFETY: all 19 + 2 signatures matched in the mapped 1.0.2.1 image, and no title thread runs yet.
    match unsafe {
        larp_loader::detour(
            target,
            PLAYER_PED_DISPLACED,
            &[],
            player_ped_hook as *const () as usize,
            &ORIGINAL,
        )
    } {
        Ok(()) => {
            let (run_stamp, run_timestamp_utc) = utc_now_stamp_and_iso();
            let mut shot_mode = cfg.shot_mode;
            if cfg.shots {
                let shots_dir = resolve_shots_dir(
                    cfg.shots_dir.as_deref(),
                    &default_logs_dir(),
                    &run_stamp,
                    &route.name,
                );
                match larp_core::ensure_outside_repo(&shots_dir) {
                    Ok(()) if larp_gpu::capture::set_bench_shots_dir(shots_dir.clone()) => {
                        tracing::info!(
                            path = %shots_dir.display(),
                            mode = ?shot_mode,
                            "LARP_BENCH_SHOTS: enabled"
                        );
                    }
                    Ok(()) => {
                        tracing::error!(
                            path = %shots_dir.display(),
                            "LARP_BENCH_SHOTS: failed to register shots directory; disabling shots"
                        );
                        shot_mode = BenchShots::Off;
                    }
                    Err(e) => {
                        tracing::error!(
                            path = %shots_dir.display(),
                            error = %e,
                            "LARP_BENCH_SHOTS: refusing shots directory inside repo; disabling shots"
                        );
                        shot_mode = BenchShots::Off;
                    }
                }
            }
            let runner = BenchRunner::new_with_mode(route, shot_mode);
            publish_hud(&runner);
            *STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ActiveBench {
                base,
                runner,
                election: ScriptElection::default(),
                last_wall: Instant::now(),
                cam: 0,
                cam_thread: 0,
                unseen_since: None,
                not_shown: 0,
                cam_remakes: 0,
                ped: [0, 0],
                last_pos: [0.0; 3],
                vel_elapsed_s: 0.0,
                fov: 50.0,
                clock_paused: false,
                weather_frozen: false,
                ped_frozen: false,
                out_path: cfg.out_path,
                run_stamp,
                run_timestamp_utc,
                last_hud_push: Some(Instant::now()),
                last_hud_phase: Some(RunnerPhaseKind::WaitFadeIn),
            });
            ENABLED.store(true, Ordering::Release);
            tracing::info!("LARP_BENCH_ROUTE: installed 1.0.2.1 script-tick hook");
        }
        Err(e) => tracing::warn!(error = %e, "LARP_BENCH_ROUTE: could not install hook"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_inert_when_config_is_none() {
        // SAFETY: `cfg` is `None`, so `base`/`image_size` are never dereferenced.
        unsafe { install(None, BUILD_1_0_2_1_PREFIX, 0, 0) };
        assert!(!is_active());
        assert_eq!(ORIGINAL.load(Ordering::Acquire), 0);
        assert!(STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none());
    }

    #[test]
    fn packs_vec3_and_radians_matching_larc_linux_slots() {
        let p = pack_vec3([1.5, -2.25, 17.0]);
        assert_eq!(f32::from_bits(p[0] as u32), 1.5);
        assert_eq!(f32::from_bits((p[0] >> 32) as u32), -2.25);
        assert_eq!(f32::from_bits(p[1] as u32), 17.0);
        assert_eq!(p[1] >> 32, 0);

        let r = pack_rot_rad([-6.0, 0.0, 90.0]);
        assert!((f32::from_bits(r[0] as u32) - (-6.0f32).to_radians()).abs() < 1e-6);
        assert_eq!(f32::from_bits((r[0] >> 32) as u32), 0.0);
        assert!((f32::from_bits(r[1] as u32) - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        assert_eq!(r[1] >> 32, 0);
    }

    #[test]
    fn report_stem_and_shots_dir_share_run_start_stamp_prefix() {
        let logs_dir = PathBuf::from("logs");
        let run_stamp = "20261220-001530";
        let report_path = resolve_report_path(
            None,
            &logs_dir,
            run_stamp,
            "6de0aefaf2d283e1a18bfb218aa86b11ff7d613e",
            "B580 Core Route",
        );
        let shots_dir = resolve_shots_dir(None, &logs_dir, run_stamp, "B580 Core Route");
        let report_stem = report_path.file_stem().and_then(|s| s.to_str()).unwrap();
        let shots_name = shots_dir.file_name().and_then(|s| s.to_str()).unwrap();
        let stamp_prefix = |s: &str| {
            let mut parts = s.splitn(3, '-');
            format!("{}-{}", parts.next().unwrap(), parts.next().unwrap())
        };
        assert_eq!(stamp_prefix(report_stem), run_stamp);
        assert_eq!(stamp_prefix(shots_name), run_stamp);
        assert_eq!(stamp_prefix(report_stem), stamp_prefix(shots_name));
    }

    #[test]
    fn focus_velocity_uses_accumulated_step_interval_across_ten_50ms_ticks() {
        let mut elapsed_s = 0.0;
        for _ in 0..10 {
            elapsed_s += 0.05;
        }
        let vel = compute_focus_velocity([0.0, 0.0, 0.0], [0.0, 22.65, 0.0], elapsed_s);
        assert_eq!(vel[0], 0.0);
        assert!((vel[1] - 45.3).abs() < 1e-4, "expected ~45.3, got {}", vel[1]);
        assert_eq!(vel[2], 0.0);
    }

    #[test]
    fn focus_velocity_handles_per_frame_continuous_step() {
        let vel = compute_focus_velocity([0.0, 0.0, 0.0], [0.0, 2.265, 0.0], 0.05);
        assert_eq!(vel[0], 0.0);
        assert!((vel[1] - 45.3).abs() < 1e-4, "expected ~45.3, got {}", vel[1]);
        assert_eq!(vel[2], 0.0);
    }

    #[test]
    fn focus_velocity_handles_long_hitch_over_1s() {
        let vel = compute_focus_velocity([0.0, 0.0, 0.0], [0.0, 22.65, 0.0], 1.5);
        assert_eq!(vel[0], 0.0);
        assert!((vel[1] - 15.1).abs() < 1e-4, "expected ~15.1, got {}", vel[1]);
        assert_eq!(vel[2], 0.0);
    }

    #[test]
    fn focus_velocity_zeros_zone_cut_and_invalid_intervals() {
        let moved = ([0.0, 0.0, 0.0], [0.0, 22.65, 0.0]);
        assert_eq!(compute_focus_velocity(moved.0, moved.1, 0.0), [0.0; 3]);
        assert_eq!(compute_focus_velocity(moved.0, moved.1, f64::NAN), [0.0; 3]);
        assert_eq!(compute_focus_velocity(moved.0, moved.1, -0.1), [0.0; 3]);
        assert_eq!(compute_focus_velocity(moved.0, moved.1, 6.0), [0.0; 3]);
        // Teleport exceeding 150 units/s on any axis returns zero velocity.
        assert_eq!(compute_focus_velocity([0.0, 0.0, 0.0], [0.0, 500.0, 0.0], 0.5), [0.0; 3]);
    }
}
