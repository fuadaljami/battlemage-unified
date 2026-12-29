//! Single below-normal RGBA HUD painting worker for all four `F9` presets
//! (`Minimal`, `Bar`, `Compact`/`Normal`, `Dev`) and the live `Bench` pill.
//!
//! - Started once off-submit via [`start_worker`] before the first title present.
//! - Polls mode/style/output/Bench changes at 50 ms (or immediately via wait-free
//!   `Thread::unpark`), rasterizing at most once per 250 ms (4 Hz) per surface.
//! - Prepares GPU upload buffers and blend pipelines off the submit path and
//!   publishes immutable [`super::copy::ReadyHud`] pairs through the zero-dep
//!   lock-free `ReadySlot` mailbox.

pub(super) mod canvas;
mod cards;
pub(super) mod paint;
mod small;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::Thread;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

use super::PaintedStrip;
use super::copy::{ReadyHud, ReadyStrip, TARGET_SLOTS};
use super::perf::{PanelOpts, Sampler, Size};

pub(super) use paint::HudFrame;

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_PAINT_PERIOD: Duration = Duration::from_millis(250);

static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static WORKER_THREAD: OnceLock<Thread> = OnceLock::new();

/// Wait-free wakeup hint for the shared HUD worker (zero mutexes).
#[inline]
pub(super) fn wake() {
    if let Some(t) = WORKER_THREAD.get() {
        t.unpark();
    }
}

/// Starts the single below-normal `larp-perf-panel` worker thread once off-submit.
pub(super) fn start_worker() {
    if WORKER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("larp-perf-panel".into())
        .spawn(worker_loop);
}

#[cfg(test)]
pub(self) static PANEL_STYLE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Default)]
struct TargetCache {
    output: Option<(u32, u32, i32, (u32, u32))>,
    f9_toggles: u32,
    f9_style: u64,
    f9_lang: &'static str,
    f9_last_paint: Option<Instant>,
    f9_strip: Option<ReadyStrip>,
    bench_epoch: u64,
    bench_rev: u64,
    bench_style: u64,
    bench_lang: &'static str,
    bench_last_paint: Option<Instant>,
    bench_strip: Option<ReadyStrip>,
    published_non_empty: bool,
}

impl TargetCache {
    fn clear_for_output(&mut self, output: (u32, u32, i32, (u32, u32))) {
        self.output = Some(output);
        self.f9_last_paint = None;
        self.f9_strip = None;
        self.bench_last_paint = None;
        self.bench_strip = None;
    }

    fn f9_key_changed(
        &self,
        output: (u32, u32, i32, (u32, u32)),
        toggles: u32,
        style: u64,
        lang: &'static str,
    ) -> bool {
        self.output != Some(output)
            || self.f9_toggles != toggles
            || self.f9_style != style
            || self.f9_lang != lang
    }

    fn bench_key_changed(
        &self,
        output: (u32, u32, i32, (u32, u32)),
        bench_epoch: u64,
        style: u64,
        lang: &'static str,
    ) -> bool {
        self.output != Some(output)
            || self.bench_epoch != bench_epoch
            || self.bench_style != style
            || self.bench_lang != lang
    }
}

/// Pure cadence helper enforcing at most 4 Hz (`>= 250 ms`) steady-state paints per surface
/// while allowing immediate repaint on mode/style/output/epoch transitions.
pub(super) fn should_paint_surface(
    key_changed: bool,
    content_changed: bool,
    last_paint: Option<Instant>,
    now: Instant,
) -> bool {
    if key_changed {
        return true;
    }
    let Some(prev) = last_paint else {
        return true;
    };
    content_changed && now.saturating_duration_since(prev) >= MAX_PAINT_PERIOD
}

fn worker_loop() {
    let _ = WORKER_THREAD.set(std::thread::current());
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: lowering our own worker thread priority so HUD rasterization
        // never preempts render/recording threads.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }

    let mut sampler = Sampler::new();
    let mut sys = SysSampler::new();
    let mut caches: [TargetCache; TARGET_SLOTS] = std::array::from_fn(|_| TargetCache::default());

    loop {
        super::copy::reclaim_mailboxes();

        let mode = super::perf::size();
        let toggles = super::perf::toggle_epoch();
        let style = super::panels::revision();
        let lang = larp_core::i18n::language();
        let bench_active = super::bench::is_active();
        let bench_epoch = super::bench::activation_epoch();
        let bench_rev = super::bench::content_revision();

        if mode == Size::Off && !bench_active {
            sampler.reset_off();
            sys.reset();
            for cache in &mut caches {
                cache.f9_strip = None;
                cache.f9_last_paint = None;
                cache.bench_strip = None;
                cache.bench_last_paint = None;
                cache.published_non_empty = false;
            }
            super::copy::clear_inactive_mailboxes(|| {
                super::perf::size() == Size::Off
                    && !super::bench::is_active()
                    && super::perf::toggle_epoch() == toggles
            });
            std::thread::park_timeout(POLL_INTERVAL);
            continue;
        }

        if mode == Size::Off {
            sampler.reset_off();
            sys.reset();
        }

        let now = Instant::now();
        let now_ms = super::perf::mono_ms();
        let targets = super::copy::active_targets(now_ms);
        if targets.is_empty() {
            std::thread::park_timeout(POLL_INTERVAL);
            continue;
        }
        let Some(host) = crate::host::host_if_initialized() else {
            std::thread::park_timeout(POLL_INTERVAL);
            continue;
        };

        let opts = PanelOpts::live();
        // Sample F9 telemetry once per worker tick if any target needs an F9 repaint.
        let any_needs_f9 = mode != Size::Off
            && targets.iter().any(|&(slot_idx, output)| {
                let c = &caches[slot_idx];
                let key_changed = c.f9_key_changed(output, toggles, style, lang);
                should_paint_surface(key_changed, true, c.f9_last_paint, now)
            });
        let f9_input = if any_needs_f9 {
            let mut input = sampler.sample(mode, toggles, opts, now);
            input.sys = sys.sample(mode);
            Some(input)
        } else {
            None
        };

        let any_needs_bench = bench_active
            && targets.iter().any(|&(slot_idx, output)| {
                let c = &caches[slot_idx];
                let key_changed = c.bench_key_changed(output, bench_epoch, style, lang);
                let content_changed = c.bench_rev != bench_rev;
                should_paint_surface(key_changed, content_changed, c.bench_last_paint, now)
            });
        let bench_snap = if any_needs_bench {
            super::bench::current()
        } else {
            None
        };

        for (slot_idx, output) in targets {
            let cache = &mut caches[slot_idx];
            if cache.output != Some(output) {
                cache.clear_for_output(output);
            }
            let format = DXGI_FORMAT(output.2);
            let blend_pso = super::blend::prepare_pipeline(host, format);
            let blend_ok = blend_pso.is_some();

            let mut dirty = false;

            if mode == Size::Off {
                if cache.f9_strip.take().is_some() || cache.f9_toggles != toggles {
                    cache.f9_toggles = toggles;
                    cache.f9_style = style;
                    cache.f9_lang = lang;
                    cache.f9_last_paint = None;
                    dirty = true;
                }
            } else if let Some(ref input) = f9_input {
                let key_changed = cache.f9_key_changed(output, toggles, style, lang);
                if should_paint_surface(key_changed, true, cache.f9_last_paint, now) {
                    let frame = HudFrame {
                        mode,
                        opts,
                        input: input.clone(),
                        output: (output.0, output.1),
                    };
                    let prepared = render_strip(&frame).and_then(|strip| {
                        super::copy::prepare_strip(host, &strip, output, blend_ok, false)
                    });
                    cache.f9_strip = prepared;
                    cache.f9_toggles = toggles;
                    cache.f9_style = style;
                    cache.f9_lang = lang;
                    cache.f9_last_paint = Some(now);
                    dirty = true;
                }
            }

            if !bench_active {
                if cache.bench_strip.take().is_some() || cache.bench_epoch != bench_epoch {
                    cache.bench_epoch = bench_epoch;
                    cache.bench_rev = bench_rev;
                    cache.bench_style = style;
                    cache.bench_lang = lang;
                    cache.bench_last_paint = None;
                    dirty = true;
                }
            } else if let Some(ref snap) = bench_snap {
                let key_changed = cache.bench_key_changed(output, bench_epoch, style, lang);
                let content_changed = cache.bench_rev != bench_rev;
                if should_paint_surface(key_changed, content_changed, cache.bench_last_paint, now) {
                    let prepared = render_bench_strip(snap, (output.0, output.1)).and_then(|strip| {
                        super::copy::prepare_strip(host, &strip, output, blend_ok, true)
                    });
                    cache.bench_strip = prepared;
                    cache.bench_epoch = bench_epoch;
                    cache.bench_rev = bench_rev;
                    cache.bench_style = style;
                    cache.bench_lang = lang;
                    cache.bench_last_paint = Some(now);
                    dirty = true;
                }
            }

            if !dirty {
                continue;
            }

            // Reject stale paints right before publishing if mode/style/lang/bench changed mid-paint.
            if super::perf::toggle_epoch() != toggles
                || super::panels::revision() != style
                || larp_core::i18n::language() != lang
                || super::bench::activation_epoch() != bench_epoch
            {
                continue;
            }

            let hud = ReadyHud {
                output,
                toggles,
                style,
                bench_epoch,
                gap: super::panels::collision_gap(paint::ui_scale(output.1)),
                blend: blend_pso,
                corner: cache.f9_strip.clone(),
                bench: cache.bench_strip.clone(),
            };
            cache.published_non_empty = hud.corner.is_some() || hud.bench.is_some();
            super::copy::publish_hud(slot_idx, hud);
        }

        std::thread::park_timeout(POLL_INTERVAL);
    }
}

/// Pure delta helper for Windows `GetSystemTimes` / per-core counters (`kernel` includes `idle`).
pub(super) fn cpu_pct_from_deltas(idle_delta: u64, kernel_delta: u64, user_delta: u64) -> Option<f32> {
    let total = kernel_delta.saturating_add(user_delta);
    if total == 0 {
        return None;
    }
    let busy = total.saturating_sub(idle_delta.min(total));
    Some((busy as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32)
}

/// Pure delta helper for process CPU share against total system CPU time across all cores.
pub(super) fn proc_cpu_pct_from_deltas(proc_delta: u64, sys_total_delta: u64) -> Option<f32> {
    if sys_total_delta == 0 {
        return None;
    }
    Some((proc_delta as f64 / sys_total_delta as f64 * 100.0).clamp(0.0, 100.0) as f32)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemProcessorPerfInfo {
    idle_time: i64,
    kernel_time: i64,
    user_time: i64,
    dpc_time: i64,
    interrupt_time: i64,
    interrupt_count: u32,
    _pad: u32,
}

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut std::ffi::c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

/// Off-render-thread sampler for host CPU (system, process, per-core) and RAM counters.
/// Runs exclusively on `larp-perf-panel` (`THREAD_PRIORITY_BELOW_NORMAL`) at <= 4 Hz.
/// Admits `Bar`, `Normal` (`Compact`), and `Dev`; keeps `NtQuerySystemInformation` Dev-only;
/// resets stale deltas on mode gaps or failed Windows API reads without carrying stale values.
struct SysSampler {
    prev_sys: Option<(u64, u64, u64)>,
    prev_proc: Option<(u64, u64)>,
    prev_cores: Vec<(u64, u64, u64)>,
    core_buf: Vec<SystemProcessorPerfInfo>,
    core_count: usize,
    cpu_brand: String,
    last_mode: Size,
}

impl SysSampler {
    fn new() -> Self {
        #[cfg(windows)]
        let (core_count, cpu_brand) = {
            use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
            let mut info = SYSTEM_INFO::default();
            // SAFETY: plain query into a local `SYSTEM_INFO`.
            unsafe { GetSystemInfo(&mut info) };
            let cores = (info.dwNumberOfProcessors as usize).clamp(1, 64);
            (cores, read_cpu_brand())
        };
        #[cfg(not(windows))]
        let (core_count, cpu_brand) = (0, String::new());
        Self {
            prev_sys: None,
            prev_proc: None,
            prev_cores: Vec::new(),
            core_buf: vec![SystemProcessorPerfInfo::default(); core_count],
            core_count,
            cpu_brand,
            last_mode: Size::Off,
        }
    }

    fn reset(&mut self) {
        self.prev_sys = None;
        self.prev_proc = None;
        self.prev_cores.clear();
        self.last_mode = Size::Off;
    }

    fn sample(&mut self, mode: Size) -> super::perf::SystemMetrics {
        if !matches!(mode, Size::Bar | Size::Normal | Size::Dev) {
            self.reset();
            return super::perf::SystemMetrics::default();
        }
        if self.last_mode != Size::Dev && mode == Size::Dev {
            // Reset per-core baseline when entering Dev so stale deltas are never used.
            self.prev_cores.clear();
        }
        self.last_mode = mode;

        let mut out = super::perf::SystemMetrics::default();

        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::FILETIME;
            use windows_sys::Win32::System::ProcessStatus::{
                K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
            };
            use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
            use windows_sys::Win32::System::Threading::{
                GetCurrentProcess, GetProcessTimes, GetSystemTimes,
            };

            let ft = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
            let (mut idle, mut kernel, mut user) =
                (FILETIME::default(), FILETIME::default(), FILETIME::default());
            let mut sys_total_delta = 0u64;
            // SAFETY: plain queries into valid stack `FILETIME`s.
            if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0 {
                let cur = (ft(idle), ft(kernel), ft(user));
                if let Some(prev) = self.prev_sys {
                    let di = cur.0.saturating_sub(prev.0);
                    let dk = cur.1.saturating_sub(prev.1);
                    let du = cur.2.saturating_sub(prev.2);
                    sys_total_delta = dk.saturating_add(du);
                    out.sys_cpu_pct = cpu_pct_from_deltas(di, dk, du);
                }
                self.prev_sys = Some(cur);
            } else {
                self.prev_sys = None;
            }

            let (mut c_t, mut e_t, mut pk, mut pu) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            // SAFETY: current process handle, valid stack `FILETIME`s.
            if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c_t, &mut e_t, &mut pk, &mut pu) }
                != 0
            {
                let cur = (ft(pk), ft(pu));
                if let Some(prev) = self.prev_proc {
                    let dp = cur
                        .0
                        .saturating_sub(prev.0)
                        .saturating_add(cur.1.saturating_sub(prev.1));
                    out.proc_cpu_pct = proc_cpu_pct_from_deltas(dp, sys_total_delta);
                }
                self.prev_proc = Some(cur);
            } else {
                self.prev_proc = None;
            }

            // RAM queries run for Bar, Compact (Normal), and Dev; never carry stale values on failure.
            let mut mem = MEMORYSTATUSEX {
                dwLength: size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            // SAFETY: `dwLength` initialized to struct size.
            if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
                out.ram_total_bytes = mem.ullTotalPhys;
                out.ram_sys_used_bytes = mem.ullTotalPhys.saturating_sub(mem.ullAvailPhys);
            }
            let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
                cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
                ..Default::default()
            };
            // SAFETY: `cb` initialized to `PROCESS_MEMORY_COUNTERS_EX` size.
            if unsafe {
                K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut pmc).cast(), pmc.cb)
            } != 0
            {
                out.ram_ws_bytes = pmc.WorkingSetSize as u64;
                out.ram_commit_bytes = pmc.PrivateUsage as u64;
            }

            // Per-core NtQuerySystemInformation stays Dev-only.
            if mode == Size::Dev {
                if self.core_count > 0 && !self.core_buf.is_empty() {
                    const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: u32 = 8;
                    let len = (self.core_buf.len() * size_of::<SystemProcessorPerfInfo>()) as u32;
                    let mut ret_len = 0u32;
                    // SAFETY: `core_buf` holds `core_count` 48-byte structs.
                    let status = unsafe {
                        NtQuerySystemInformation(
                            SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                            self.core_buf.as_mut_ptr().cast(),
                            len,
                            &mut ret_len,
                        )
                    };
                    if status == 0 {
                        let n = ((ret_len as usize) / size_of::<SystemProcessorPerfInfo>())
                            .min(self.core_buf.len());
                        if self.prev_cores.len() == n {
                            out.per_core_pct.reserve(n);
                            for i in 0..n {
                                let c = self.core_buf[i];
                                let (pi, pk, pu) = self.prev_cores[i];
                                let di = (c.idle_time.max(0) as u64).saturating_sub(pi);
                                let dk = (c.kernel_time.max(0) as u64).saturating_sub(pk);
                                let du = (c.user_time.max(0) as u64).saturating_sub(pu);
                                out.per_core_pct
                                    .push(cpu_pct_from_deltas(di, dk, du).unwrap_or(0.0));
                            }
                        }
                        self.prev_cores.clear();
                        for i in 0..n {
                            let c = self.core_buf[i];
                            self.prev_cores.push((
                                c.idle_time.max(0) as u64,
                                c.kernel_time.max(0) as u64,
                                c.user_time.max(0) as u64,
                            ));
                        }
                    } else {
                        self.prev_cores.clear();
                    }
                }
                if !self.cpu_brand.is_empty() {
                    out.cpu_brand.clone_from(&self.cpu_brand);
                }
            } else {
                self.prev_cores.clear();
            }
        }
        out
    }
}

#[cfg(windows)]
fn read_cpu_brand() -> String {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let subkey: Vec<u16> = "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0\0"
        .encode_utf16()
        .collect();
    let value: Vec<u16> = "ProcessorNameString\0".encode_utf16().collect();
    let mut buf = [0u16; 128];
    let mut size = (buf.len() * size_of::<u16>()) as u32;
    // SAFETY: null-terminated UTF-16 registry strings and writable output buffer.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc != 0 {
        return String::new();
    }
    let len = (size as usize / 2).min(buf.len());
    let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
}

/// Renders one `HudFrame` on the 32-bit premultiplied RGBA canvas and converts it to a
/// straight-alpha [`PaintedStrip`] ready for the overlay blend shader.
/// Only `Size::Bar` sets `centered_x(true)`; cards (`Minimal`, `Compact`, `Dev`) dock to corner.
pub(super) fn render_strip(frame: &HudFrame) -> Option<Arc<PaintedStrip>> {
    let canvas = match frame.mode {
        Size::Off => return None,
        Size::Minimal => small::paint_minimal(frame.opts, &frame.input, frame.output),
        Size::Bar => small::paint_bar(frame.opts, &frame.input, frame.output),
        Size::Normal => cards::paint_compact(frame.opts, &frame.input, frame.output),
        Size::Dev => cards::paint_dev(frame.opts, &frame.input, frame.output),
    };
    if canvas.w == 0 || canvas.h == 0 {
        return None;
    }
    let strip = PaintedStrip::new(canvas.w, canvas.h, straight(&canvas.px))
        .centered_x(frame.mode == Size::Bar);
    Some(Arc::new(strip))
}

/// Renders the live benchmark HUD pill into a straight-alpha [`PaintedStrip`]
/// with independent bottom-center `centered_x(true)`.
pub(crate) fn render_bench_strip(
    snap: &super::bench::BenchHudSnapshot,
    output: (u32, u32),
) -> Option<Arc<PaintedStrip>> {
    let canvas = small::paint_bench_pill(snap, output);
    if canvas.w == 0 || canvas.h == 0 {
        return None;
    }
    Some(Arc::new(
        PaintedStrip::new(canvas.w, canvas.h, straight(&canvas.px)).centered_x(true),
    ))
}

#[cfg(test)]
pub(crate) use small::format_pipeline_progress;

/// Renders the boot pipeline-loading / compiling progress pill into a straight-alpha
/// [`PaintedStrip`] centered at the top edge (`Place::Top`).
pub(crate) fn render_pipeline_progress(
    made: u64,
    of: u64,
    loading_cache: bool,
    output: (u32, u32),
) -> Option<Arc<PaintedStrip>> {
    let canvas = small::paint_pipeline_progress(made, of, loading_cache, output);
    if canvas.w == 0 || canvas.h == 0 {
        return None;
    }
    Some(Arc::new(
        PaintedStrip::new(canvas.w, canvas.h, straight(&canvas.px)).centered_x(true),
    ))
}

/// Premultiplied RGBA bytes as straight-alpha pixels (exact blend-pass upload convention).
pub(super) fn straight(px: &[u8]) -> Vec<[u8; 4]> {
    px.chunks_exact(4)
        .map(|p| {
            let a = p[3];
            if a == 0 {
                [0, 0, 0, 0]
            } else {
                let un =
                    |c: u8| ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8;
                [un(p[0]), un(p[1]), un(p[2]), a]
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostmem::Pool;
    use crate::overlay::panels;
    use crate::overlay::perf::{
        Bound, HudExtra, Meter, PanelInput, PanelOpts, StorageRate, Upscale, VramInfo,
        compute_ring_stats,
    };

    pub(super) fn sample_input(fg_each: u32, over_target: bool) -> PanelInput {
        let mut times = vec![16.5f32; 120];
        times[25] = 42.0; // Hitch spike
        PanelInput {
            title_fps: Some(60.0),
            title_ms: Some(16.7),
            shown_fps: (fg_each > 1).then_some(60.0 * f64::from(fg_each)),
            fg_each,
            fg_backend: if fg_each > 1 { "XeSS" } else { "" },
            fg_proxy: fg_each > 1,
            times,
            stats: compute_ring_stats(vec![16.7; 120]),
            dropped: 2,
            gpu_busy: Some(96.0),
            copied_mb: Some(12.0),
            commit_bytes: 0,
            vram: Some(VramInfo {
                used: if over_target { 9 << 30 } else { 6 << 30 },
                target: 8 << 30,
                target_known: true,
                budget: 11 << 30,
                over_target,
                shared_used: 1 << 30,
                shared_budget: 8 << 30,
                pools: vec![
                    (Pool::Textures, 4 << 30, [255, 146, 72]),
                    (Pool::Streamed, 2 << 30, [86, 156, 255]),
                    (Pool::Geometry, 512 << 20, [184, 124, 255]),
                ],
                heaps_free: 512 << 20,
                named_total: (6 << 30) + (1024 << 20),
            }),
            pipelines: [120, 480, 2, 7],
            sys: crate::overlay::perf::SystemMetrics {
                sys_cpu_pct: Some(51.0),
                proc_cpu_pct: Some(43.0),
                per_core_pct: vec![20.0, 65.0, 88.0, 35.0, 12.0, 96.0, 50.0, 40.0],
                ram_ws_bytes: 12 << 30,
                ram_commit_bytes: 18 << 30,
                ram_total_bytes: 32 << 30,
                ram_sys_used_bytes: 20 << 30,
                cpu_brand: "Test CPU".to_owned(),
            },
            extra: HudExtra {
                meter: Some(Meter {
                    serial: 2,
                    frame_ms: 16.7,
                    prepare_ms: 4.5,
                    gpu_wait_ms: 9.2,
                }),
                bound: Some(Bound::Gpu),
                upscale: Some(Upscale {
                    render: [1280, 720],
                    output: [1920, 1080],
                    backend: "XeSS",
                }),
                latency: Some("XeLL"),
                arena_committed: Some(3 << 30),
                storage: Some(StorageRate {
                    requests_s: 145.0,
                    destination_mb_s: 512.4,
                }),
                commit: Some("44ebcc3"),
                uptime_s: Some(3723),
            },
        }
    }

    use super::PANEL_STYLE_TEST_LOCK;

    #[test]
    fn only_bar_sets_f9_centered_x_while_dev_and_cards_dock_to_corner() {
        let _guard = PANEL_STYLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_scale = panels::scale();
        assert!(panels::set("panel_scale", "100"));
        let all_on = PanelOpts { small_detail: true, graph: true, vram: true, fg: true };
        let all_off = PanelOpts { small_detail: false, graph: false, vram: false, fg: false };

        for output in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160), (3440, 1440), (1080, 1920)] {
            for mode in [Size::Minimal, Size::Bar, Size::Normal, Size::Dev] {
                for (opts, fg, over) in [(all_on, 2, true), (all_off, 0, false)] {
                    let frame = HudFrame {
                        mode,
                        opts,
                        input: sample_input(fg, over),
                        output,
                    };
                    let strip = render_strip(&frame)
                        .unwrap_or_else(|| panic!("render_strip failed for {mode:?} at {output:?}"));
                    assert!(strip.width > 0 && strip.height > 0);
                    assert!(
                        strip.width <= output.0 && strip.height <= output.1,
                        "{mode:?} clipped at {output:?}: got {}x{}",
                        strip.width,
                        strip.height
                    );
                    assert_eq!(strip.pixels.len(), (strip.width * strip.height) as usize);
                    assert_eq!(
                        strip.centered_x,
                        mode == Size::Bar,
                        "only Bar may set centered_x for F9 (mode={mode:?})"
                    );
                    if mode == Size::Dev {
                        let area = u64::from(strip.width) * u64::from(strip.height);
                        let vp = u64::from(output.0) * u64::from(output.1);
                        assert!(
                            area * 100 <= vp * 24 + vp / 100,
                            "Dev area {area} exceeded 24% of {vp} at {output:?}"
                        );
                        assert!(
                            u64::from(strip.width) * 100 <= u64::from(output.0) * 36 + 100,
                            "Dev width {} exceeded 36% of {} at {output:?}",
                            strip.width,
                            output.0
                        );
                    }
                }
            }
        }
        assert!(render_strip(&HudFrame {
            mode: Size::Off,
            opts: all_on,
            input: sample_input(0, false),
            output: (1920, 1080),
        })
        .is_none());
        let _ = panels::set("panel_scale", &format!("{}", (prev_scale * 100.0).round() as u32));
    }

    #[test]
    fn exact_1080p_default_dimensions_and_band_collapse_match_spec_table() {
        let _guard = PANEL_STYLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_scale = panels::scale();
        let prev_opacity = panels::opacity();
        assert!(panels::set("panel_scale", "100"));
        assert!(panels::set("panel_opacity", "50"));

        let all_on = PanelOpts { small_detail: true, graph: true, vram: true, fg: true };
        let out = (1920, 1080);

        // Minimal without FG: 220x28; with FG: 260x28; without SmallDetail: 154x28.
        let min_no_fg = render_strip(&HudFrame {
            mode: Size::Minimal,
            opts: all_on,
            input: sample_input(0, false),
            output: out,
        })
        .unwrap();
        assert_eq!((min_no_fg.width, min_no_fg.height), (220, 28));

        let min_fg = render_strip(&HudFrame {
            mode: Size::Minimal,
            opts: all_on,
            input: sample_input(2, false),
            output: out,
        })
        .unwrap();
        assert_eq!((min_fg.width, min_fg.height), (260, 28));

        let min_short = render_strip(&HudFrame {
            mode: Size::Minimal,
            opts: PanelOpts { small_detail: false, ..all_on },
            input: sample_input(0, false),
            output: out,
        })
        .unwrap();
        assert_eq!((min_short.width, min_short.height), (154, 28));

        // Bar without FG: 694x30; with FG: 738x30 (no static scaler chip in Bar).
        let bar = render_strip(&HudFrame {
            mode: Size::Bar,
            opts: all_on,
            input: sample_input(0, false),
            output: out,
        })
        .unwrap();
        assert_eq!((bar.width, bar.height), (694, 30));
        assert!(bar.centered_x);

        let bar_fg = render_strip(&HudFrame {
            mode: Size::Bar,
            opts: all_on,
            input: sample_input(2, false),
            output: out,
        })
        .unwrap();
        assert_eq!((bar_fg.width, bar_fg.height), (738, 30));

        // Compact: 276x196; Graph off -> 276x138; Vram off -> 276x162.
        let compact = render_strip(&HudFrame {
            mode: Size::Normal,
            opts: all_on,
            input: sample_input(0, false),
            output: out,
        })
        .unwrap();
        assert_eq!((compact.width, compact.height), (276, 196));
        assert!(!compact.centered_x);

        let compact_no_g = render_strip(&HudFrame {
            mode: Size::Normal,
            opts: PanelOpts { graph: false, ..all_on },
            input: sample_input(0, false),
            output: out,
        })
        .unwrap();
        assert_eq!((compact_no_g.width, compact_no_g.height), (276, 138));

        let compact_no_v = render_strip(&HudFrame {
            mode: Size::Normal,
            opts: PanelOpts { vram: false, ..all_on },
            input: sample_input(0, false),
            output: out,
        })
        .unwrap();
        assert_eq!((compact_no_v.width, compact_no_v.height), (276, 162));

        // Dev with DStorage enabled: 432x620 (12.92% of 1080p); without DStorage: 432x600.
        let dev_full = cards::paint_dev_with_dstorage(all_on, &sample_input(2, true), out, true);
        assert_eq!((dev_full.w, dev_full.h), (432, 620));
        let dev_no_ds = cards::paint_dev_with_dstorage(all_on, &sample_input(2, true), out, false);
        assert_eq!((dev_no_ds.w, dev_no_ds.h), (432, 600));
        let dev_no_vram = cards::paint_dev_with_dstorage(
            PanelOpts { vram: false, ..all_on },
            &sample_input(2, true),
            out,
            true,
        );
        assert_eq!((dev_no_vram.w, dev_no_vram.h), (432, 512));

        // Bench pill: 480x30 at 1080p.
        let bench_strip = render_bench_strip(
            &crate::overlay::bench::BenchHudSnapshot {
                route_name: "virage".into(),
                zone_index: 2,
                zone_count: 6,
                zone_name: "downtown".into(),
                phase: crate::overlay::bench::BenchHudPhase::Sampling,
                progress_pct: 50.0,
                running_fps: Some(61.5),
            },
            out,
        )
        .unwrap();
        assert_eq!((bench_strip.width, bench_strip.height), (480, 30));
        assert!(bench_strip.centered_x);

        // Zero and tiny outputs suppress cleanly without panicking.
        assert!(render_strip(&HudFrame {
            mode: Size::Dev,
            opts: all_on,
            input: sample_input(0, false),
            output: (0, 0),
        })
        .is_none());
        assert!(render_strip(&HudFrame {
            mode: Size::Dev,
            opts: all_on,
            input: sample_input(0, false),
            output: (40, 20),
        })
        .is_none());

        let _ = panels::set("panel_scale", &format!("{}", (prev_scale * 100.0).round() as u32));
        let _ = panels::set("panel_opacity", &format!("{}", (prev_opacity * 100.0).round() as u32));
    }

    #[test]
    fn opacity_zero_and_scales_50_to_200_render_cleanly() {
        let _guard = PANEL_STYLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_scale = panels::scale();
        let prev_opacity = panels::opacity();
        let all_on = PanelOpts { small_detail: true, graph: true, vram: true, fg: true };

        // Opacity 0 omits glass backdrop (corner pixel alpha == 0) while preserving text.
        assert!(panels::set("panel_opacity", "0"));
        assert!(panels::set("panel_scale", "100"));
        let strip0 = render_strip(&HudFrame {
            mode: Size::Normal,
            opts: all_on,
            input: sample_input(0, false),
            output: (1920, 1080),
        })
        .unwrap();
        assert_eq!(strip0.pixels[0][3], 0, "opacity=0 must omit glass backdrop");
        assert!(strip0.pixels.iter().any(|p| p[3] > 180), "opacity=0 must keep text visible");

        // Scales 50/100/150/200 honor user scale 50% without triggering Minimal fallback.
        assert!(panels::set("panel_opacity", "50"));
        for sc in ["50", "100", "150", "200"] {
            assert!(panels::set("panel_scale", sc));
            let s = render_strip(&HudFrame {
                mode: Size::Normal,
                opts: all_on,
                input: sample_input(0, false),
                output: (1920, 1080),
            })
            .unwrap();
            assert!(s.width <= 1920 && s.height <= 1080);
            if sc == "50" {
                assert_eq!((s.width, s.height), (138, 98), "deliberate 50% user scale must be honored");
            }
        }

        let _ = panels::set("panel_scale", &format!("{}", (prev_scale * 100.0).round() as u32));
        let _ = panels::set("panel_opacity", &format!("{}", (prev_opacity * 100.0).round() as u32));
    }

    #[test]
    fn premultiplied_to_straight_handles_zero_and_partial_alpha() {
        let px = [0, 0, 0, 0, 128, 64, 32, 128, 255, 255, 255, 255];
        let out = straight(&px);
        assert_eq!(out[0], [0, 0, 0, 0]);
        assert_eq!(out[1], [255, 128, 64, 128]);
        assert_eq!(out[2], [255, 255, 255, 255]);
    }

    #[test]
    fn paint_cadence_caps_steady_rate_at_4hz_while_allowing_key_changes() {
        let t0 = Instant::now();
        assert!(should_paint_surface(false, true, None, t0));
        assert!(!should_paint_surface(false, true, Some(t0), t0 + Duration::from_millis(50)));
        assert!(!should_paint_surface(false, true, Some(t0), t0 + Duration::from_millis(249)));
        assert!(should_paint_surface(false, true, Some(t0), t0 + Duration::from_millis(250)));
        // Key change (mode/style/output/epoch) repaints immediately.
        assert!(should_paint_surface(true, false, Some(t0), t0 + Duration::from_millis(10)));
    }

    #[test]
    fn xefg_honest_displayed_fps_tracks_actual_frames_presented() {
        assert_eq!(
            super::super::perf::generation_from(true, 1, false, 1, None),
            (0, "", false, true)
        );
        assert_eq!(
            super::super::perf::generation_from(true, 2, false, 1, None),
            (2, "XeSS", false, true)
        );
        assert_eq!(
            super::super::perf::generation_from(true, 3, false, 1, None),
            (3, "XeSS", false, true)
        );
    }

    #[test]
    fn bar_simplification_bench_compact_and_zero_budget_vram_edge_cases() {
        let _guard = PANEL_STYLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_scale = panels::scale();
        assert!(panels::set("panel_scale", "100"));
        let all_on = PanelOpts { small_detail: true, graph: true, vram: true, fg: true };

        // Bar simplifies RAM -> graph -> VRAM in order before falling back to Minimal.
        let (p_full, _) = small::BarPlan::build(all_on, false, (1920, 1080)).unwrap();
        assert_eq!(p_full.nom_w, 694.0);
        assert!(p_full.show_ram && p_full.show_graph && p_full.show_vram);

        // At width 400 (0.60 * 694 = 416.4 > 400): drops RAM (598 -> 358.8 <= 400)!
        let (p_narrow, _) = small::BarPlan::build(all_on, false, (400, 720)).unwrap();
        assert!(!p_narrow.show_ram, "RAM must drop first on narrow Bar");
        assert!(p_narrow.show_graph && p_narrow.show_vram);

        // At width 340 (0.60 * 598 = 358.8 > 340): drops RAM and graph -> keeps VRAM (490 * 0.6 = 294 <= 340).
        let (p_tight, _) = small::BarPlan::build(all_on, false, (340, 720)).unwrap();
        assert!(!p_tight.show_ram && !p_tight.show_graph);
        assert!(p_tight.show_vram);

        // At width 280 (0.60 * 490 = 294 > 280): drops RAM, graph, and VRAM (280 * 0.6 = 168 <= 280).
        let (p_min, _) = small::BarPlan::build(all_on, false, (280, 720)).unwrap();
        assert!(!p_min.show_ram && !p_min.show_graph && !p_min.show_vram);

        // Bench pill compacts to <= 256px wide on narrow 300px screen and hides on tiny 60px screen.
        let snap = crate::overlay::bench::BenchHudSnapshot {
            route_name: "virage-reference-very-long-name".into(),
            zone_index: 3,
            zone_count: 6,
            zone_name: "繁體中文測試區域超長名稱 downtown-south-bay".into(),
            phase: crate::overlay::bench::BenchHudPhase::Sampling,
            progress_pct: f32::NAN,
            running_fps: None,
        };
        let b_compact = render_bench_strip(&snap, (300, 720)).expect("compact bench fits 300px");
        assert!(b_compact.width <= 300 && b_compact.width <= 256);
        assert!(render_bench_strip(&snap, (60, 40)).is_none(), "tiny screen hides Bench");

        // Zero budget & target unavailable & huge counters / CJK render cleanly without panic/overflow.
        let mut edge_in = sample_input(3, false);
        edge_in.title_fps = Some(1234.0);
        edge_in.title_ms = Some(999.9);
        edge_in.dropped = 9_999_999;
        edge_in.pipelines = [99_999, 88_888, 123, 456];
        edge_in.vram = Some(VramInfo {
            used: 12 << 30,
            target: 0,
            target_known: false,
            budget: 0,
            over_target: false,
            shared_used: 0,
            shared_budget: 0,
            pools: Vec::new(),
            heaps_free: 0,
            named_total: 0,
        });
        edge_in.extra.commit = Some("unknown");
        edge_in.extra.upscale = None;
        edge_in.extra.latency = None;
        edge_in.extra.bound = None;
        for mode in [Size::Minimal, Size::Bar, Size::Normal, Size::Dev] {
            let s = render_strip(&HudFrame {
                mode,
                opts: all_on,
                input: edge_in.clone(),
                output: (1920, 1080),
            })
            .unwrap();
            assert!(s.width <= 1920 && s.height <= 1080);
        }

        let _ = panels::set("panel_scale", &format!("{}", (prev_scale * 100.0).round() as u32));
    }

    #[test]
    fn cpu_and_proc_delta_math_clamps_and_handles_zero_total() {
        assert_eq!(cpu_pct_from_deltas(0, 0, 0), None);
        assert_eq!(proc_cpu_pct_from_deltas(100, 0), None);
        assert!((cpu_pct_from_deltas(75, 100, 0).unwrap() - 25.0).abs() < 1e-4);
        assert!((cpu_pct_from_deltas(50, 100, 100).unwrap() - 75.0).abs() < 1e-4);
        assert!((cpu_pct_from_deltas(300, 100, 0).unwrap() - 0.0).abs() < 1e-4);
        assert!((proc_cpu_pct_from_deltas(50, 200).unwrap() - 25.0).abs() < 1e-4);
        assert!((proc_cpu_pct_from_deltas(500, 200).unwrap() - 100.0).abs() < 1e-4);
    }

    #[test]
    fn all_hud_modes_surface_generated_fps_and_degrade_cleanly_when_none() {
        let _guard = PANEL_STYLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_scale = panels::scale();
        let prev_opacity = panels::opacity();
        assert!(panels::set("panel_scale", "100"));
        assert!(panels::set("panel_opacity", "50"));
        let all_on = PanelOpts { small_detail: true, graph: true, vram: true, fg: true };
        let fg_off = PanelOpts { fg: false, ..all_on };

        let strip_has_fg_green = |s: &PaintedStrip, x0: u32, y0: u32, x1: u32, y1: u32| -> bool {
            let x1 = x1.min(s.width);
            let y1 = y1.min(s.height);
            for y in y0.min(y1)..y1 {
                for x in x0.min(x1)..x1 {
                    let [r, g, b, a] = s.pixels[(y * s.width + x) as usize];
                    if a >= 120
                        && g >= 100
                        && i16::from(g) >= i16::from(r) + 55
                        && i16::from(g) >= i16::from(b) + 15
                    {
                        return true;
                    }
                }
            }
            false
        };

        let mut with_fps = sample_input(2, false);
        with_fps.title_fps = Some(30.0);
        with_fps.title_ms = Some(33.3);
        with_fps.shown_fps = Some(60.0);
        with_fps.fg_proxy = false;

        let mut without_fps = with_fps.clone();
        without_fps.shown_fps = None;

        for (mode, hero_box) in [
            (Size::Minimal, (15, 0, 123, 28)),
            (Size::Bar, (18, 0, 122, 30)),
            (Size::Normal, (21, 8, 132, 46)),
            (Size::Dev, (14, 30, 148, 70)),
        ] {
            let s_fps = render_strip(&HudFrame {
                mode,
                opts: all_on,
                input: with_fps.clone(),
                output: (1920, 1080),
            })
            .unwrap();
            let s_none = render_strip(&HudFrame {
                mode,
                opts: all_on,
                input: without_fps.clone(),
                output: (1920, 1080),
            })
            .unwrap();
            let s_off = render_strip(&HudFrame {
                mode,
                opts: fg_off,
                input: with_fps.clone(),
                output: (1920, 1080),
            })
            .unwrap();
            assert_eq!((s_fps.width, s_fps.height), (s_none.width, s_none.height));
            assert_ne!(
                s_fps.pixels, s_none.pixels,
                "{mode:?} must render shown_fps differently from warm-up fallback"
            );
            assert!(
                strip_has_fg_green(&s_fps, hero_box.0, hero_box.1, hero_box.2, hero_box.3),
                "{mode:?} must render O_FG pixels inside hero FPS box {hero_box:?}"
            );
            assert!(
                !strip_has_fg_green(&s_none, hero_box.0, hero_box.1, hero_box.2, hero_box.3),
                "{mode:?} must not render O_FG pixels inside hero FPS box during warm-up"
            );
            assert!(
                !strip_has_fg_green(&s_off, hero_box.0, hero_box.1, hero_box.2, hero_box.3),
                "{mode:?} must not render O_FG pixels inside hero FPS box when FG is off"
            );
        }

        let _ = panels::set("panel_scale", &format!("{}", (prev_scale * 100.0).round() as u32));
        let _ = panels::set("panel_opacity", &format!("{}", (prev_opacity * 100.0).round() as u32));
    }

    #[test]
    fn matrix_720p_1080p_1440p_scales_and_3digit_fg_pairs_respect_bounds_and_proxy_honesty() {
        let _guard = PANEL_STYLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_scale = panels::scale();
        let prev_opacity = panels::opacity();
        assert!(panels::set("panel_opacity", "50"));
        let all_on = PanelOpts { small_detail: true, graph: true, vram: true, fg: true };

        for output in [(1280, 720), (1920, 1080), (2560, 1440)] {
            for scale_str in ["75", "125", "150"] {
                assert!(panels::set("panel_scale", scale_str));
                for mode in [Size::Minimal, Size::Bar, Size::Normal, Size::Dev] {
                    for (real_fps, shown_fps, fg_each) in [(30.0, 120.0, 4u32), (100.0, 400.0, 4u32)] {
                        let mut measured = sample_input(fg_each, false);
                        measured.title_fps = Some(real_fps);
                        measured.title_ms = Some(1000.0 / real_fps);
                        measured.shown_fps = Some(shown_fps);
                        measured.fg_proxy = false;

                        let mut proxy = measured.clone();
                        proxy.fg_proxy = true;

                        let s_measured = render_strip(&HudFrame {
                            mode,
                            opts: all_on,
                            input: measured,
                            output,
                        })
                        .unwrap_or_else(|| {
                            panic!("render_strip failed for {mode:?} {output:?} scale={scale_str}")
                        });
                        let s_proxy = render_strip(&HudFrame {
                            mode,
                            opts: all_on,
                            input: proxy,
                            output,
                        })
                        .unwrap_or_else(|| {
                            panic!("render_strip failed (proxy) for {mode:?} {output:?} scale={scale_str}")
                        });

                        assert!(s_measured.width > 0 && s_measured.height > 0);
                        assert!(
                            s_measured.width <= output.0 && s_measured.height <= output.1,
                            "{mode:?} clipped at {output:?} scale={scale_str}: {}x{}",
                            s_measured.width,
                            s_measured.height
                        );
                        assert_eq!(
                            (s_measured.width, s_measured.height),
                            (s_proxy.width, s_proxy.height),
                            "{mode:?} {output:?} scale={scale_str} proxy must not change card rect"
                        );
                        assert_ne!(
                            s_measured.pixels, s_proxy.pixels,
                            "{mode:?} {output:?} scale={scale_str} ({real_fps}->{shown_fps}) fg_proxy=true must render `~` while fg_proxy=false stays clean"
                        );
                    }
                }
            }
        }

        let _ = panels::set("panel_scale", &format!("{}", (prev_scale * 100.0).round() as u32));
        let _ = panels::set("panel_opacity", &format!("{}", (prev_opacity * 100.0).round() as u32));
    }

    #[test]
    fn language_switch_marks_paint_key_changed_for_immediate_repaint() {
        let out = (1920, 1080, 28, (0, 0));
        let t0 = Instant::now();
        let cache = TargetCache {
            output: Some(out),
            f9_toggles: 3,
            f9_style: 7,
            f9_lang: "en",
            f9_last_paint: Some(t0),
            bench_epoch: 2,
            bench_style: 7,
            bench_lang: "en",
            bench_last_paint: Some(t0),
            ..Default::default()
        };

        // Steady state within 250ms cap: no repaint when language is unchanged.
        let f9_same = cache.f9_key_changed(out, 3, 7, "en");
        assert!(!f9_same);
        assert!(!should_paint_surface(f9_same, true, cache.f9_last_paint, t0 + Duration::from_millis(10)));

        // Switching F10 language immediately marks key_changed and bypasses 4 Hz cap.
        let f9_lang_changed = cache.f9_key_changed(out, 3, 7, "de");
        assert!(f9_lang_changed);
        assert!(should_paint_surface(f9_lang_changed, false, cache.f9_last_paint, t0 + Duration::from_millis(10)));

        let bench_same = cache.bench_key_changed(out, 2, 7, "en");
        assert!(!bench_same);
        let bench_lang_changed = cache.bench_key_changed(out, 2, 7, "zh-CN");
        assert!(bench_lang_changed);
        assert!(should_paint_surface(bench_lang_changed, false, cache.bench_last_paint, t0 + Duration::from_millis(10)));
    }
}
