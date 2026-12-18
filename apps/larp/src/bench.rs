//! Opt-in `LARP_BENCH_ROUTE` script-context detour for build 1.0.2.1.
//!
//! Strictly inert when `LARP_BENCH_ROUTE` is unset or empty: no detour is
//! installed, no memory is allocated, and no per-frame code runs.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use larp_game::bench::{BenchConfig, BenchHost, BenchRunner, ScriptElection, Zone};
use larp_game::bench_natives::{
    self, BUILD_1_0_2_1_PREFIX, Binding, GET_FRAME_COUNT_BINDING, GET_ID_OF_THIS_THREAD_BINDING,
    Native, PLAYER_PED_BINDING, PLAYER_PED_DISPLACED, SCRIPTED_CAMERA,
};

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
    ped: [u64; 2],
    last_pos: [f32; 3],
    fov: f32,
    clock_paused: bool,
    weather_frozen: bool,
    ped_frozen: bool,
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

struct NativeBenchHost<'a> {
    base: usize,
    cam: &'a mut u64,
    ped: &'a mut [u64; 2],
    last_pos: &'a mut [f32; 3],
    fov: f32,
    dt_s: f64,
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

    fn ensure_cam(&mut self, pos: [f32; 3], rot_deg: [f32; 3]) {
        if *self.cam != 0 {
            let exists = self.call(Native::DoesCamExist, &[*self.cam])[0] & 0xff != 0;
            if exists {
                return;
            }
            *self.cam = 0;
        }
        let p = pack_vec3(pos);
        let r = pack_vec3([
            rot_deg[0].to_radians(),
            rot_deg[1].to_radians(),
            rot_deg[2].to_radians(),
        ]);
        let cam = self.call(
            Native::CreateCameraWithParams,
            &[SCRIPTED_CAMERA, p[0], p[1], r[0], r[1], pack_f32(self.fov), 1, 2],
        )[0] & 0xffff_ffff;
        if cam == 0 || cam == 0xffff_ffff {
            tracing::warn!("LARP_BENCH_ROUTE: CREATE_CAMERA_WITH_PARAMS returned no camera");
            return;
        }
        *self.cam = cam;
        self.call(Native::SetCamActive, &[cam, 1]);
        self.call(Native::RenderScriptCams, &[1, 0, 0, 1, 0, 0]);
        if *self.ped != [0, 0] && !*self.ped_frozen {
            self.call(Native::FreezeEntityPosition, &[self.ped[0], self.ped[1], 1]);
            *self.ped_frozen = true;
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
        self.ensure_cam(pos, zone.rot);
        *self.last_pos = pos;
    }

    fn set_camera(&mut self, pos: [f32; 3], rot_deg: [f32; 3]) {
        self.ensure_cam(pos, rot_deg);
        let p = pack_vec3(pos);
        let r = pack_vec3([
            rot_deg[0].to_radians(),
            rot_deg[1].to_radians(),
            rot_deg[2].to_radians(),
        ]);
        if *self.cam != 0 {
            self.call(Native::SetCamCoord, &[*self.cam, p[0], p[1], 0]);
            self.call(Native::SetCamRot, &[*self.cam, r[0], r[1], 2, 0]);
            let _ = self.call(Native::IsCamRendering, &[*self.cam]);
        }
        let dt = self.dt_s as f32;
        let vel = if dt > 0.0 && dt < 1.0 {
            let v = [
                (pos[0] - self.last_pos[0]) / dt,
                (pos[1] - self.last_pos[1]) / dt,
                (pos[2] - self.last_pos[2]) / dt,
            ];
            if v.iter().all(|c| c.is_finite() && c.abs() <= 150.0) {
                v
            } else {
                [0.0; 3]
            }
        } else {
            [0.0; 3]
        };
        let v = pack_vec3(vel);
        self.call(Native::SetFocusPosAndVel, &[p[0], p[1], v[0], v[1]]);
        *self.last_pos = pos;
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
        tracing::info!(zone = zone_name, "LARP_BENCH_SHOTS: capture point reached");
    }

    fn release_camera(&mut self) {
        if *self.cam != 0 {
            self.call(Native::RenderScriptCams, &[0, 0, 0, 1, 0, 0]);
            self.call(Native::SetCamActive, &[*self.cam, 0]);
            self.call(Native::DestroyCam, &[*self.cam, 0]);
            *self.cam = 0;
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
                let mut host = NativeBenchHost {
                    base: state.base,
                    cam: &mut state.cam,
                    ped: &mut state.ped,
                    last_pos: &mut state.last_pos,
                    fov: state.fov,
                    dt_s,
                    clock_paused: &mut state.clock_paused,
                    weather_frozen: &mut state.weather_frozen,
                    ped_frozen: &mut state.ped_frozen,
                };
                state.runner.tick(dt_s, &mut host);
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
            *STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ActiveBench {
                base,
                runner: BenchRunner::new(route, cfg.shots),
                election: ScriptElection::default(),
                last_wall: Instant::now(),
                cam: 0,
                ped: [0, 0],
                last_pos: [0.0; 3],
                fov: 50.0,
                clock_paused: false,
                weather_frozen: false,
                ped_frozen: false,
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
}
