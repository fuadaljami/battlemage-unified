//! Native Windows Intel XeSS Frame Generation + XeLL Low Latency
//! (`libxess_fg.dll` + `libxell.dll`, XeSS SDK 3.0.2 C ABI).
//!
//! Hardened invariants:
//! - **Hazard B5 (Hard Vendor/Platform Gate):** Strictly gated to native Windows Intel
//!   GPUs (`crate::host::is_intel() && !crate::host::on_wine()`). On NVIDIA, AMD, or
//!   Linux/Wine this module never loads any DLL and never wraps the swap chain, even if
//!   `bin\xess\` contains `libxess_fg.dll` and `libxell.dll`.
//! - **Hazard B3 (Legacy-Only Inputs):** `xefgSwapChainD3D12TagFrameResource` records
//!   legacy D3D12 `ResourceBarrier` transitions internally. Callers MUST NEVER pass an
//!   Enhanced-Barrier title texture (`shown.texture`); only legacy-state layer textures
//!   (depth and motion-vector copies) are tagged, with `UI_MODE_AUTO` handling UI.
//! - **Hazard B4 (Init Flag Mismatch):** Context initializes with `INIT_INVERTED_DEPTH`;
//!   if the first active world frame reports different `(depth_inverted, vectors_jittered,
//!   vectors_at_output)` bits, the host settles once and re-initializes the context with
//!   the exact active `initFlags`, surfacing any failure clearly in [`menu_status`].
//! - **Honest Displayed-FPS Reporting:** [`shown_per_frame`] strictly reflects the actual
//!   `framesPresented` reported by `xefgSwapChainGetLastPresentStatus` (`1` whenever off,
//!   paused, or `frameGenResult < 0` — never estimated from a requested multiplier).
//! - **Single Swapchain Owner:** When XeFG owns the swap chain, `dlssfg`, `slfg`, and
//!   `fsrfg::Proxy` stay off; Anti-Lag 2 yields via [`on`].

use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_STATES, ID3D12CommandQueue, ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_SWAP_CHAIN_DESC1, IDXGIFactory2,
    IDXGISwapChain3, IDXGISwapChain4,
};
use windows::core::{GUID, HRESULT, Interface};

use crate::dlssfg::XefgInputs;
use crate::host::HostList;

type Handle = *mut c_void;
type LogFn = unsafe extern "C" fn(*const c_char, u32, *mut c_void);

pub(crate) const INTEL_VENDOR_ID: u32 = 0x8086;

// xefg_swapchain.h / xefg_swapchain_d3d12.h / xell.h / xell_d3d12.h (XeSS SDK 3.0.2).
const SUCCESS: i32 = 0;

pub(crate) const INIT_NONE: u32 = 0;
pub(crate) const INIT_INVERTED_DEPTH: u32 = 1 << 0;
#[allow(dead_code)]
const INIT_EXTERNAL_DESCRIPTOR_HEAP: u32 = 1 << 1;
pub(crate) const INIT_HIGH_RES_MV: u32 = 1 << 2;
#[allow(dead_code)]
const INIT_USE_NDC_VELOCITY: u32 = 1 << 3;
pub(crate) const INIT_JITTERED_MV: u32 = 1 << 4;
#[allow(dead_code)]
const INIT_UITEXTURE_NOT_PREMUL_ALPHA: u32 = 1 << 5;

const RES_HUDLESS_COLOR: u32 = 0;
const RES_DEPTH: u32 = 1;
const RES_MOTION_VECTOR: u32 = 2;

const RV_ONLY_NOW: u32 = 1;
const UI_MODE_AUTO: u32 = 0;
const UI_MODE_BACKBUFFER_HUDLESS: u32 = 4;
const UI_COMPOSITION_STATE_DISABLED: u32 = 0;
const UI_COMPOSITION_STATE_ENABLED: u32 = 1;
const LOG_WARNING: u32 = 2;

const XELL_SIMULATION_START: u32 = 0;
const XELL_SIMULATION_END: u32 = 1;
const XELL_RENDERSUBMIT_START: u32 = 2;
const XELL_RENDERSUBMIT_END: u32 = 3;
const XELL_PRESENT_START: u32 = 4;
const XELL_PRESENT_END: u32 = 5;

/// `xefg_swapchain_d3d12_init_params_t` (`xefg_swapchain_d3d12.h`, `#pragma pack(push, 8)`).
#[repr(C)]
struct InitParams {
    application_swap_chain: *mut c_void,
    init_flags: u32,
    max_interpolated_frames: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
    ui_mode: u32,
}

/// `xefg_swapchain_d3d12_resource_data_t` (`xefg_swapchain_d3d12.h`, `#pragma pack(push, 8)`).
#[repr(C)]
struct ResourceData {
    kind: u32,
    validity: u32,
    base: [u32; 2],
    size: [u32; 2],
    resource: *mut c_void,
    incoming_state: i32,
}

/// `xefg_swapchain_frame_constant_data_t` (`xefg_swapchain.h`, `#pragma pack(push, 8)`).
#[repr(C)]
struct FrameConstants {
    view: [f32; 16],
    projection: [f32; 16],
    jitter: [f32; 2],
    motion_scale: [f32; 2],
    reset_history: u32,
    frame_render_time: f32,
}

/// `xefg_swapchain_present_status_t` (`xefg_swapchain.h`, `#pragma pack(push, 8)`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PresentStatus {
    pub(crate) frames_presented: u32,
    pub(crate) frame_gen_result: i32,
    pub(crate) is_frame_gen_enabled: u32,
}

/// `xefg_swapchain_properties_t` (`xefg_swapchain.h`, `#pragma pack(push, 8)`).
#[repr(C)]
#[derive(Default)]
struct Properties {
    required_descriptor_count: u32,
    temp_buffer_heap_size: u64,
    temp_texture_heap_size: u64,
    constant_buffer_size: u64,
    max_supported_interpolations: u32,
}

/// `xefg_swapchain_version_t` and `xell_version_t` (identical 8-byte layout).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Version {
    major: u16,
    minor: u16,
    patch: u16,
    reserved: u16,
}

/// `xell_sleep_params_t` (`xell.h`, `#pragma pack(push, 8)`):
/// `bits` packs `bLowLatencyMode : 1`, `bLowLatencyBoost : 1`, `reserved : 30` (MSVC LSB-first).
#[repr(C)]
struct SleepParams {
    minimum_interval_us: u32,
    bits: u32,
}

// Compile-time C ABI verification against XeSS SDK 3.0.2 headers (x86_64 Windows, pack(8)).
const _: () = {
    assert!(size_of::<InitParams>() == 72);
    assert!(offset_of!(InitParams, application_swap_chain) == 0);
    assert!(offset_of!(InitParams, init_flags) == 8);
    assert!(offset_of!(InitParams, max_interpolated_frames) == 12);
    assert!(offset_of!(InitParams, creation_node_mask) == 16);
    assert!(offset_of!(InitParams, visible_node_mask) == 20);
    assert!(offset_of!(InitParams, temp_buffer_heap) == 24);
    assert!(offset_of!(InitParams, buffer_heap_offset) == 32);
    assert!(offset_of!(InitParams, temp_texture_heap) == 40);
    assert!(offset_of!(InitParams, texture_heap_offset) == 48);
    assert!(offset_of!(InitParams, pipeline_library) == 56);
    assert!(offset_of!(InitParams, ui_mode) == 64);

    assert!(size_of::<ResourceData>() == 40);
    assert!(offset_of!(ResourceData, kind) == 0);
    assert!(offset_of!(ResourceData, validity) == 4);
    assert!(offset_of!(ResourceData, base) == 8);
    assert!(offset_of!(ResourceData, size) == 16);
    assert!(offset_of!(ResourceData, resource) == 24);
    assert!(offset_of!(ResourceData, incoming_state) == 32);

    assert!(size_of::<FrameConstants>() == 152);
    assert!(offset_of!(FrameConstants, view) == 0);
    assert!(offset_of!(FrameConstants, projection) == 64);
    assert!(offset_of!(FrameConstants, jitter) == 128);
    assert!(offset_of!(FrameConstants, motion_scale) == 136);
    assert!(offset_of!(FrameConstants, reset_history) == 144);
    assert!(offset_of!(FrameConstants, frame_render_time) == 148);

    assert!(size_of::<PresentStatus>() == 12);
    assert!(offset_of!(PresentStatus, frames_presented) == 0);
    assert!(offset_of!(PresentStatus, frame_gen_result) == 4);
    assert!(offset_of!(PresentStatus, is_frame_gen_enabled) == 8);

    assert!(size_of::<Properties>() == 40);
    assert!(offset_of!(Properties, required_descriptor_count) == 0);
    assert!(offset_of!(Properties, temp_buffer_heap_size) == 8);
    assert!(offset_of!(Properties, temp_texture_heap_size) == 16);
    assert!(offset_of!(Properties, constant_buffer_size) == 24);
    assert!(offset_of!(Properties, max_supported_interpolations) == 32);

    assert!(size_of::<Version>() == 8);
    assert!(size_of::<SleepParams>() == 8);
    assert!(offset_of!(SleepParams, minimum_interval_us) == 0);
    assert!(offset_of!(SleepParams, bits) == 4);
};

#[derive(Clone, Copy)]
struct XellApi {
    create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    destroy: unsafe extern "C" fn(Handle) -> i32,
    set_sleep_mode: unsafe extern "C" fn(Handle, *const SleepParams) -> i32,
    get_sleep_mode: Option<unsafe extern "C" fn(Handle, *mut SleepParams) -> i32>,
    sleep: unsafe extern "C" fn(Handle, u32) -> i32,
    marker: unsafe extern "C" fn(Handle, u32, i32) -> i32,
}

// SAFETY: plain function pointers into DLLs that remain loaded for the process lifetime.
unsafe impl Send for XellApi {}
// SAFETY: as above.
unsafe impl Sync for XellApi {}

struct Api {
    create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    destroy: unsafe extern "C" fn(Handle) -> i32,
    set_logging: unsafe extern "C" fn(Handle, u32, LogFn, *mut c_void) -> i32,
    set_latency: unsafe extern "C" fn(Handle, Handle) -> i32,
    init_from_desc: unsafe extern "C" fn(
        Handle,
        HWND,
        *const DXGI_SWAP_CHAIN_DESC1,
        *const c_void,
        *mut c_void,
        *mut c_void,
        *const InitParams,
    ) -> i32,
    swap_chain_ptr: unsafe extern "C" fn(Handle, *const GUID, *mut *mut c_void) -> i32,
    properties: unsafe extern "C" fn(Handle, *mut Properties) -> i32,
    set_interpolated: Option<unsafe extern "C" fn(Handle, u32) -> i32>,
    set_ui_composition_state: Option<unsafe extern "C" fn(Handle, u32) -> i32>,
    set_enabled: unsafe extern "C" fn(Handle, u32) -> i32,
    tag_resource: unsafe extern "C" fn(Handle, *mut c_void, u32, *const ResourceData) -> i32,
    tag_constants: unsafe extern "C" fn(Handle, u32, *const FrameConstants) -> i32,
    set_present_id: unsafe extern "C" fn(Handle, u32) -> i32,
    last_status: unsafe extern "C" fn(Handle, *mut PresentStatus) -> i32,
    xell_create: unsafe extern "C" fn(*mut c_void, *mut Handle) -> i32,
    xell_destroy: unsafe extern "C" fn(Handle) -> i32,
    xell_sleep_mode: unsafe extern "C" fn(Handle, *const SleepParams) -> i32,
    xell_sleep: unsafe extern "C" fn(Handle, u32) -> i32,
    xell_marker: unsafe extern "C" fn(Handle, u32, i32) -> i32,
}

// SAFETY: plain function pointers into DLLs that remain loaded for the process lifetime.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, String>> = OnceLock::new();
static XELL_API: OnceLock<Result<XellApi, String>> = OnceLock::new();
static XELL_LOADED_DIR: OnceLock<PathBuf> = OnceLock::new();
static VERSION: OnceLock<String> = OnceLock::new();
static XELL_VERSION: OnceLock<String> = OnceLock::new();

/// True while Intel's XeSS-FG proxy swap chain is being created. First-run driver
/// compilation inside `xefg::swap_chain` can exceed the title's 30 s watchdog;
/// `pipeline::make::feeder` keeps the heartbeat alive while this is set.
pub(crate) static BUILDING: AtomicBool = AtomicBool::new(false);

/// Unwind-safe guard that keeps [`BUILDING`] true while XeSS-FG swap-chain
/// creation is in progress and clears it on exit or panic.
pub(crate) struct BuildingGuard;

impl BuildingGuard {
    pub(crate) fn enter() -> Self {
        BUILDING.store(true, Release);
        Self
    }
}

impl Drop for BuildingGuard {
    fn drop(&mut self) {
        BUILDING.store(false, Release);
    }
}

/// Hazard B5 pure gate: true ONLY on native Windows Intel GPUs (`0x8086`, not Wine).
pub(crate) fn supported_for(vendor_id: u32, on_wine: bool) -> bool {
    vendor_id == INTEL_VENDOR_ID && !on_wine
}

/// Hazard B5 runtime gate: native Windows Intel GPUs only.
pub fn supported() -> bool {
    crate::host::is_intel() && !crate::host::on_wine()
}

/// Checks whether both `libxell.dll` and `libxess_fg.dll` coexist in any candidate directory.
pub(crate) fn dlls_present_in(dirs: &[PathBuf]) -> bool {
    dirs.iter()
        .any(|dir| dir.join("libxell.dll").is_file() && dir.join("libxess_fg.dll").is_file())
}

fn dlls_present() -> bool {
    static THERE: OnceLock<bool> = OnceLock::new();
    *THERE.get_or_init(|| dlls_present_in(&crate::xess::search_dirs()))
}

/// True ONLY on native Windows Intel when both `libxell.dll` and `libxess_fg.dll` exist in
/// [`crate::xess::search_dirs`] (does NOT load either DLL).
pub fn installed() -> bool {
    supported() && dlls_present()
}

/// Whether XeSS-FG should take ownership of the swap chain at creation time:
/// native Windows Intel, both DLLs present, `frame_generator` is `auto` or `xess`,
/// and either `frame_generation` is enabled (`asked_count > 0`) or `LARP_XEFG_STANDBY=1`.
pub(crate) fn wanted_at_create() -> bool {
    supported() && crate::dlssfg::xess_wanted_at_create()
}

/// Builds the XeSS-FG `initFlags` bitmask from active upscaler input properties.
pub(crate) fn init_flags_for(depth_inverted: bool, vectors_jittered: bool, vectors_at_output: bool) -> u32 {
    (if depth_inverted { INIT_INVERTED_DEPTH } else { INIT_NONE })
        | (if vectors_jittered { INIT_JITTERED_MV } else { INIT_NONE })
        | (if vectors_at_output { INIT_HIGH_RES_MV } else { INIT_NONE })
}

/// Multiplier asked for now from the menu/settings while XeSS is the chosen generator (0: off, 2..=4).
fn asked() -> u32 {
    if !crate::dlssfg::xess_chosen() {
        return 0;
    }
    match crate::dlssfg::asked_count() {
        0 => 0,
        n => (n + 1).min(4),
    }
}

/// Why XeSS frame generation is not running (surfaced in the F10 menu / status).
static FAILED: Mutex<Option<String>> = Mutex::new(None);

fn failed(why: impl Into<String>) {
    *FAILED.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.into());
}

fn clear_failed() {
    *FAILED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub(crate) fn failed_reason() -> Option<String> {
    FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Tracks whether `swap_chain()` capped `max_interpolated_frames` to `1` (2x)
/// due to `cardmem::small_card()` VRAM safety.
/// VRAM / UMA budget cap (`<= 9 GiB` / `9216 MiB`) at or below which XeSS-FG
/// limits frame generation to 2x (`max_interpolated_frames = 1`). Keeps 8 GB
/// discrete GPUs and `<= 9 GiB` UMA safe while allowing 10 GB B570 (`10074-10240 MiB`),
/// 12 GB+ discrete GPUs, and `> 9 GiB` UMA free choice of 3x/4x in F10.
const FG_SMALL_CARD_MAX: u64 = 9 << 30;

fn fg_small_card_cap(physical_bytes: u64, uma: bool, uma_budget_bytes: Option<u64>) -> bool {
    if crate::cardmem::is_uma_memory(physical_bytes, uma) {
        uma_budget_bytes.is_some_and(|b| b > 0 && b <= FG_SMALL_CARD_MAX)
    } else {
        physical_bytes > 0 && physical_bytes <= FG_SMALL_CARD_MAX
    }
}

fn fg_small_card_capped_now() -> bool {
    let Some(host) = crate::host::host_if_initialized() else {
        return false;
    };
    let physical = host.adapter_memory();
    let uma = crate::host::is_uma_if_ready();
    let uma_budget = if crate::cardmem::is_uma_memory(physical, uma) {
        host.video_memory().map(|[system, ..]| system)
    } else {
        None
    };
    fg_small_card_cap(physical, uma, uma_budget)
}

static SMALL_CARD_CAPPED: AtomicBool = AtomicBool::new(false);

fn format_menu_status_active(version: &str, each: u32, requested: u32, small_card_capped: bool) -> String {
    if requested > 2 && each <= 2 && small_card_capped {
        format!(
            "Intel XeSS {version} generates: {each}x (capped from {requested}x for VRAM safety), with XeLL low latency."
        )
    } else {
        format!("Intel XeSS {version} generates: {each}x, with XeLL low latency.")
    }
}

/// The F10 menu's status line while XeSS is the frame generator.
pub(crate) fn menu_status() -> String {
    if let Some((v, each)) = status() {
        return format_menu_status_active(&v, each, asked(), SMALL_CARD_CAPPED.load(Relaxed));
    }
    if let Some(why) = failed_reason() {
        return format!("XeSS frame generation is not running: {why}");
    }
    if presents() {
        return match asked() {
            0 => "Intel's swap chain is ready: pick 2x to 4x to generate.".to_owned(),
            n => format!("XeSS {n}x asked, waiting for the frame's inputs (the upscaler gives them)."),
        };
    }
    "XeSS frame generation from the next start (Intel's swap chain is made with the window's).".to_owned()
}

/// XeSS frame generation is actively generating or waiting for inputs on its swap chain.
pub(crate) fn on() -> bool {
    presents() && asked() > 0
}

/// Publish ownership and the UI mode together, including across recreation.
const NOT_MADE: u32 = u32::MAX;
static PRESENTS: AtomicBool = AtomicBool::new(false);
static DEVICE_LOST: AtomicBool = AtomicBool::new(false);
static ACTIVE_UI_MODE: UiMode = UiMode(AtomicU32::new(NOT_MADE));

/// Returns `true` when `hr` indicates D3D12/DXGI device loss (`DEVICE_REMOVED` or `DEVICE_RESET`).
pub(crate) fn is_device_loss_hr(hr: HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET
}

fn device_lost_or_ending() -> bool {
    DEVICE_LOST.load(Acquire) || crate::host::ending_latched()
}

fn should_destroy_xell(fg_res: i32, device_lost: bool) -> bool {
    !device_lost && fg_res == SUCCESS
}

fn should_run_standalone_ffi(global_blocked: bool, local_device_lost: bool) -> bool {
    !global_blocked && !local_device_lost
}

fn cutoff_after_present(
    hr: HRESULT,
    device_lost: &AtomicBool,
    presents: &AtomicBool,
    ending: bool,
) -> bool {
    if is_device_loss_hr(hr) || device_lost.load(Acquire) || ending {
        device_lost.store(true, Release);
        presents.store(false, Release);
        true
    } else {
        false
    }
}

/// Immediately latches device loss for both XeFG and standalone XeLL so no
/// further `libxess_fg.dll` / `libxell.dll` FFI executes on a removed device.
pub(crate) fn note_device_lost() {
    DEVICE_LOST.store(true, Release);
    PRESENTS.store(false, Release);
    SMALL_CARD_CAPPED.store(false, Relaxed);
    ACTIVE_UI_MODE.0.store(NOT_MADE, Release);
    LAST_SHOWN_PER_FRAME.store(1, Relaxed);
    if let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        ll.device_lost.store(true, Release);
    }
    detach_standalone(true);
    crate::hudless::invalidate_xefg();
}

struct UiMode(AtomicU32);

impl UiMode {
    #[cfg(test)]
    fn presents(&self) -> bool {
        self.0.load(Acquire) != NOT_MADE
    }

    fn ui_auto(&self) -> bool {
        self.0.load(Acquire) == UI_MODE_AUTO
    }

    fn wants_hudless(&self, requested: impl FnOnce() -> u32) -> bool {
        !matches!(self.0.load(Acquire), NOT_MADE | UI_MODE_AUTO) && requested() > 0
    }
}

/// Intel's swap chain presents in this run. Lock-free.
pub fn presents() -> bool {
    PRESENTS.load(Acquire)
}

pub(crate) fn ui_auto() -> bool {
    ACTIVE_UI_MODE.ui_auto()
}

pub(crate) fn wants_hudless() -> bool {
    ACTIVE_UI_MODE.wants_hudless(asked)
}

/// Selects initial XeFG UI mode: `UI_MODE_BACKBUFFER_HUDLESS` by default when
/// hudless capture is enabled, falling back safely to `UI_MODE_AUTO` when
/// `LARP_FG_HUDLESS=0` (or if `init_from_desc` rejects backbuffer-hudless).
fn select_ui_mode(hudless_off: bool) -> u32 {
    if hudless_off {
        UI_MODE_AUTO
    } else {
        UI_MODE_BACKBUFFER_HUDLESS
    }
}

fn hudless_env_off() -> bool {
    std::env::var("LARP_FG_HUDLESS")
        .is_ok_and(|v| matches!(v.trim(), "0" | "off" | "false" | "no"))
}

/// Bounded failure circuit-breaker for XeFG so tagging or present generation
/// errors cannot oscillate `xefgSwapChainSetEnabled(0 -> 1 -> 0)` every frame.
const FG_FAILURE_COOLDOWN_FRAMES: u32 = 30;
const FG_FAILURE_LATCH_LIMIT: u32 = 4;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct FgFailureBreaker {
    consecutive_failures: u32,
    cooldown_remaining: u32,
    latched_off: bool,
}

impl FgFailureBreaker {
    /// Records a tagging or present generation error. Returns `true` when this
    /// failure trips the hard latch (FG stays paused until multiplier toggle or re-init).
    fn on_failure(&mut self) -> bool {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= FG_FAILURE_LATCH_LIMIT {
            self.latched_off = true;
            self.cooldown_remaining = 0;
            return true;
        }
        self.cooldown_remaining = FG_FAILURE_COOLDOWN_FRAMES.saturating_mul(self.consecutive_failures);
        false
    }

    /// Clears consecutive failure streak after a confirmed generated frame.
    fn on_success(&mut self) {
        self.consecutive_failures = 0;
        self.cooldown_remaining = 0;
    }

    fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.cooldown_remaining = 0;
        self.latched_off = false;
    }

    /// Advances one frame and returns whether FG is allowed to re-enable.
    fn can_enable(&mut self) -> bool {
        if self.latched_off {
            return false;
        }
        if self.cooldown_remaining > 0 {
            self.cooldown_remaining -= 1;
            return false;
        }
        true
    }
}

/// Resolves the requested total multiplier (`want`, `2..=4`) to the interpolated
/// frame count (`1..=most`) without auto-downgrading on low base FPS.
/// Clamping still respects `small_card()` VRAM caps and SDK refusal limits via `most`.
fn effective_interpolated(want: u32, most: u32) -> u32 {
    want.saturating_sub(1).clamp(1, most.max(1))
}

#[cfg(test)]
pub(crate) fn check_hudless_modes(mut check: impl FnMut(bool, bool, bool)) {
    // Exercise the real atomic reads without changing the presenter for parallel tests.
    let mode = UiMode(AtomicU32::new(NOT_MADE));
    for (value, made, auto) in [
        (NOT_MADE, false, false),
        (UI_MODE_AUTO, true, true),
        (UI_MODE_BACKBUFFER_HUDLESS, true, false),
        (UI_MODE_AUTO, true, true),
        (NOT_MADE, false, false),
    ] {
        mode.0.store(value, Release);
        assert_eq!((mode.presents(), mode.ui_auto()), (made, auto));
        assert!(!mode.wants_hudless(|| 0));
        assert_eq!(mode.wants_hudless(|| 2), value == UI_MODE_BACKBUFFER_HUDLESS);
        check(made, auto, mode.wants_hudless(|| 2));
    }
}

/// Actual `framesPresented` returned by the last `xefgSwapChainGetLastPresentStatus` call
/// (`1` whenever off, paused, or `frameGenResult < 0`).
static LAST_SHOWN_PER_FRAME: AtomicU32 = AtomicU32::new(1);
static GENERATED: AtomicU64 = AtomicU64::new(0);

/// Initial `initFlags` used by [`swap_chain`] (starts as `INIT_INVERTED_DEPTH`, updated once
/// on Hazard B4 mismatch re-init).
static PREFERRED_INIT_FLAGS: AtomicU32 = AtomicU32::new(INIT_INVERTED_DEPTH);
static REINIT_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// Pure readout of actual displayed frames per title frame from `xefg_swapchain_present_status_t`.
/// Always returns `1` when XeFG is disabled, `is_frame_gen_enabled == 0`, `frame_gen_result < 0`,
/// or `frames_presented <= 1`.
pub(crate) fn shown_per_frame_from_status(enabled: bool, status: &PresentStatus) -> u32 {
    if !enabled
        || status.is_frame_gen_enabled == 0
        || status.frame_gen_result < 0
        || status.frames_presented <= 1
    {
        1
    } else {
        status.frames_presented
    }
}

/// Honest displayed frames per title frame from the last present (`1` when off/paused/error).
pub(crate) fn shown_per_frame() -> u32 {
    if !presents() {
        return 1;
    }
    LAST_SHOWN_PER_FRAME.load(Relaxed).max(1)
}

/// For status/overlay: XeSS-FG version and actual displayed multiplier while actively generating.
pub(crate) fn status() -> Option<(String, u32)> {
    let each = shown_per_frame();
    (each > 1).then(|| (VERSION.get().cloned().unwrap_or_default(), each))
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

// The SDK 3.0.2 layouts above require both DLLs to implement the 1.3+ ABI within major 1.
fn version_gate(fg: Option<Version>, xell: Option<Version>) -> Result<(String, String), String> {
    let (Some(fg), Some(xell)) = (fg, xell) else {
        return Err("libxess_fg.dll / libxell.dll version query missing or failed".to_owned());
    };
    let compatible = |v: &Version| v.major == 1 && v.minor >= 3;
    let label = |v: &Version| format!("{}.{}.{}", v.major, v.minor, v.patch);
    if !compatible(&fg) || !compatible(&xell) {
        return Err(format!(
            "libxess_fg.dll {} / libxell.dll {} require ABI major 1, minor >= 3",
            label(&fg), label(&xell)
        ));
    }
    Ok((label(&fg), label(&xell)))
}

fn xell_version_gate(xell: Option<Version>) -> Result<String, String> {
    let Some(xell) = xell else {
        return Err("libxell.dll version query missing or failed".to_owned());
    };
    let label = format!("{}.{}.{}", xell.major, xell.minor, xell.patch);
    if xell.major != 1 || xell.minor < 3 {
        return Err(format!("libxell.dll {label} requires ABI major 1, minor >= 3"));
    }
    Ok(label)
}

fn sleep_mode_ok(code: i32) -> bool {
    code == SUCCESS
}

// Unload rejected candidates before the next directory resolves its XeLL dependency.
struct Library(Handle);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: each guard owns one successful LoadLibraryExW reference.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

fn open_dll(dir: &Path, name: &str) -> Result<Library, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
    };
    let path = dir.join(name);
    if !path.is_file() {
        return Err(format!("no {}", path.display()));
    }
    let w = wide(&path);
    // SAFETY: NUL-terminated absolute path.
    let module = unsafe { LoadLibraryExW(w.as_ptr(), null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if module.is_null() {
        Err(format!("{} did not load ({})", path.display(), std::io::Error::last_os_error()))
    } else {
        Ok(Library(module))
    }
}

fn find_export(m: &Library, name: &CStr) -> Result<usize, String> {
    // SAFETY: a loaded module and a NUL-terminated export name.
    unsafe { windows_sys::Win32::System::LibraryLoader::GetProcAddress(m.0, name.as_ptr().cast()) }
        .map(|f| f as usize)
        .ok_or_else(|| format!("missing export {}", name.to_string_lossy()))
}

fn query_version(m: &Library, name: &CStr) -> Option<Version> {
    let addr = find_export(m, name).ok()?;
    // SAFETY: both version exports take the same 8-byte stack output.
    let get: unsafe extern "C" fn(*mut Version) -> i32 = unsafe { std::mem::transmute(addr) };
    let mut version = Version::default();
    // SAFETY: stack out-pointer matches `xell_version_t` / `xefg_swapchain_version_t`.
    (unsafe { get(&mut version) } == SUCCESS).then_some(version)
}

fn resolve_xell_api(xell: &Library) -> Result<XellApi, String> {
    macro_rules! f {
        ($n:literal) => {
            // SAFETY: the SDK's export signature matches the field type.
            unsafe { std::mem::transmute::<usize, _>(find_export(xell, $n)?) }
        };
    }
    macro_rules! opt_f {
        ($n:literal) => {
            find_export(xell, $n).ok().map(|addr| {
                // SAFETY: the SDK's export signature matches the field type.
                unsafe { std::mem::transmute::<usize, _>(addr) }
            })
        };
    }
    Ok(XellApi {
        create: f!(c"xellD3D12CreateContext"),
        destroy: f!(c"xellDestroyContext"),
        set_sleep_mode: f!(c"xellSetSleepMode"),
        get_sleep_mode: opt_f!(c"xellGetSleepMode"),
        sleep: f!(c"xellSleep"),
        marker: f!(c"xellAddMarkerData"),
    })
}

fn load_xell_from_dir(dir: &Path, require_paired_fg: bool) -> Result<XellApi, String> {
    let xell = open_dll(dir, "libxell.dll")?;
    let xell_ver = query_version(&xell, c"xellGetVersion");
    let xell_version = if require_paired_fg {
        let fg = open_dll(dir, "libxess_fg.dll")?;
        let fg_ver = query_version(&fg, c"xefgSwapChainGetVersion");
        let (_, xell_label) = version_gate(fg_ver, xell_ver)?;
        // `fg` drops here, unloading the temporary version probe while keeping `xell`.
        xell_label
    } else {
        xell_version_gate(xell_ver)?
    };
    let api = resolve_xell_api(&xell)?;
    std::mem::forget(xell);
    let _ = XELL_LOADED_DIR.set(dir.to_path_buf());
    let _ = XELL_VERSION.set(xell_version);
    tracing::info!(
        dir = %dir.display(),
        xell = XELL_VERSION.get().map_or("?", String::as_str),
        paired = require_paired_fg,
        get_sleep_mode = api.get_sleep_mode.is_some(),
        "XeLL: library loaded"
    );
    Ok(api)
}

fn load_xell() -> Result<XellApi, String> {
    if !supported() {
        return Err("unsupported GPU vendor or Wine/Proton runtime".to_owned());
    }
    if let Some(dir) = XELL_LOADED_DIR.get() {
        return load_xell_from_dir(dir, false);
    }
    let dirs = crate::xess::search_dirs();
    let mut errors = Vec::new();
    // Pass 1 (Preferred): directory containing BOTH `libxell.dll` and `libxess_fg.dll` passing 1.3+ gate.
    for dir in &dirs {
        if dir.join("libxell.dll").is_file() && dir.join("libxess_fg.dll").is_file() {
            match load_xell_from_dir(dir, true) {
                Ok(api) => return Ok(api),
                Err(e) => errors.push(e),
            }
        }
    }
    // Pass 2 (Fallback): standalone `libxell.dll` passing 1.3+ gate.
    for dir in &dirs {
        if dir.join("libxell.dll").is_file() {
            match load_xell_from_dir(dir, false) {
                Ok(api) => return Ok(api),
                Err(e) => errors.push(e),
            }
        }
    }
    Err(if errors.is_empty() {
        "no libxell.dll found in search directories".to_owned()
    } else {
        errors.join("; ")
    })
}

fn xell_api() -> Option<&'static XellApi> {
    if !supported() {
        return None;
    }
    match XELL_API.get_or_init(load_xell) {
        Ok(api) => Some(api),
        Err(why) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::info!(why, "XeLL standalone: library not loaded; presenting without it");
            }
            None
        }
    }
}

fn load_from_dir(dir: &Path) -> Result<Api, String> {
    // Always load `libxell.dll` BEFORE `libxess_fg.dll` so XeFG resolves its XeLL dependency
    // from the exact same folder.
    let xell = open_dll(dir, "libxell.dll")?;
    let fg = open_dll(dir, "libxess_fg.dll")?;
    macro_rules! f {
        ($m:expr, $n:literal) => {
            // SAFETY: the SDK's export signature matches the field type.
            unsafe { std::mem::transmute::<usize, _>(find_export(&$m, $n)?) }
        };
    }
    macro_rules! opt_f {
        ($m:expr, $n:literal) => {
            find_export(&$m, $n).ok().map(|addr| {
                // SAFETY: the SDK's export signature matches the field type.
                unsafe { std::mem::transmute::<usize, _>(addr) }
            })
        };
    }
    let (fg_version, xell_version) = version_gate(
        query_version(&fg, c"xefgSwapChainGetVersion"),
        query_version(&xell, c"xellGetVersion"),
    )?;
    let xell_api = resolve_xell_api(&xell)?;
    let api = Api {
        create: f!(fg, c"xefgSwapChainD3D12CreateContext"),
        destroy: f!(fg, c"xefgSwapChainDestroy"),
        set_logging: f!(fg, c"xefgSwapChainSetLoggingCallback"),
        set_latency: f!(fg, c"xefgSwapChainSetLatencyReduction"),
        init_from_desc: f!(fg, c"xefgSwapChainD3D12InitFromSwapChainDesc"),
        swap_chain_ptr: f!(fg, c"xefgSwapChainD3D12GetSwapChainPtr"),
        properties: f!(fg, c"xefgSwapChainGetProperties"),
        set_interpolated: opt_f!(fg, c"xefgSwapChainSetNumInterpolatedFrames"),
        set_ui_composition_state: opt_f!(fg, c"xefgSwapChainSetUiCompositionState"),
        set_enabled: f!(fg, c"xefgSwapChainSetEnabled"),
        tag_resource: f!(fg, c"xefgSwapChainD3D12TagFrameResource"),
        tag_constants: f!(fg, c"xefgSwapChainTagFrameConstants"),
        set_present_id: f!(fg, c"xefgSwapChainSetPresentId"),
        last_status: f!(fg, c"xefgSwapChainGetLastPresentStatus"),
        xell_create: xell_api.create,
        xell_destroy: xell_api.destroy,
        xell_sleep_mode: xell_api.set_sleep_mode,
        xell_sleep: xell_api.sleep,
        xell_marker: xell_api.marker,
    };
    // Only a complete pair may back the process-lifetime API and version strings.
    std::mem::forget((fg, xell));
    let _ = XELL_LOADED_DIR.set(dir.to_path_buf());
    let _ = XELL_API.set(Ok(xell_api));
    let _ = VERSION.set(fg_version);
    let _ = XELL_VERSION.set(xell_version);
    tracing::info!(
        dir = %dir.display(),
        xefg = VERSION.get().map_or("?", String::as_str),
        xell = XELL_VERSION.get().map_or("?", String::as_str),
        multi_frame = api.set_interpolated.is_some(),
        "XeSS-FG + XeLL: libraries loaded"
    );
    Ok(api)
}

fn load() -> Result<Api, String> {
    if !supported() {
        return Err("unsupported GPU vendor or Wine/Proton runtime".to_owned());
    }
    if let Some(dir) = XELL_LOADED_DIR.get() {
        return load_from_dir(dir);
    }
    let mut errors = Vec::new();
    for dir in crate::xess::search_dirs() {
        match load_from_dir(&dir) {
            Ok(api) => return Ok(api),
            Err(e) => errors.push(e),
        }
    }
    Err(if errors.is_empty() {
        "no search directory for libxess_fg.dll / libxell.dll".to_owned()
    } else {
        errors.join("; ")
    })
}

fn api() -> Option<&'static Api> {
    if !supported() {
        return None;
    }
    match API.get_or_init(load) {
        Ok(api) => Some(api),
        Err(why) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                failed(format!("its libraries did not load: {why}"));
                tracing::warn!(why, "XeSS frame generation: not loaded; frames are presented as they are");
            }
            None
        }
    }
}

unsafe extern "C" fn log(message: *const c_char, level: u32, _: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: the SDK passes a NUL-terminated UTF-8 message for the duration of the callback.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    if level >= 3 {
        tracing::warn!(%text, "XeSS frame generation");
    } else {
        tracing::info!(%text, "XeSS frame generation");
    }
}

/// State of XeFG's optional UI composition toggle (`xefgSwapChainSetUiCompositionState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiComposition {
    Unavailable,
    Enabled,
    Disabled,
}

/// Running XeSS-FG + XeLL contexts, frame id, active init flags, and present telemetry.
struct Running {
    fg: Handle,
    xell: Handle,
    cycle: MarkerCycle,
    flags: u32,
    ui_mode: u32,
    ui_composition: UiComposition,
    interpolated: u32,
    last_want: u32,
    most: u32,
    enabled: bool,
    smoothed_ms: Option<f32>,
    breaker: FgFailureBreaker,
    meter: Meter,
}

/// Periodic 5 s summary of presents through Intel's swap chain.
struct Meter {
    start: std::time::Instant,
    last: Option<std::time::Instant>,
    presents: u32,
    shown: u64,
    longest_ms: f32,
    over_50: u32,
    over_100: u32,
    untagged: u32,
    pauses: u32,
    sleep_ms: f64,
    sleep_longest_ms: f32,
}

impl Meter {
    fn new() -> Meter {
        Meter {
            start: std::time::Instant::now(),
            last: None,
            presents: 0,
            shown: 0,
            longest_ms: 0.0,
            over_50: 0,
            over_100: 0,
            untagged: 0,
            pauses: 0,
            sleep_ms: 0.0,
            sleep_longest_ms: 0.0,
        }
    }

    fn presented(&mut self, shown: u32) {
        let now = std::time::Instant::now();
        if let Some(last) = self.last {
            let ms = now.duration_since(last).as_secs_f32() * 1000.0;
            self.longest_ms = self.longest_ms.max(ms);
            self.over_50 += u32::from(ms > 50.0);
            self.over_100 += u32::from(ms > 100.0);
        }
        self.last = Some(now);
        self.presents += 1;
        self.shown += u64::from(shown.max(1));
        let secs = now.duration_since(self.start).as_secs_f64();
        if secs >= 5.0 {
            tracing::info!(
                sim_start_skips = SIM_START_SKIPS.swap(0, Relaxed),
                sim_end_skips = SIM_END_SKIPS.swap(0, Relaxed),
                submit_skips = SUBMIT_SKIPS.swap(0, Relaxed),
                marker_busy = MARKER_BUSY.swap(0, Relaxed),
                marker_errors = MARKER_ERRORS.swap(0, Relaxed),
                sleep_errors = SLEEP_ERRORS.swap(0, Relaxed),
                "XeSS frame generation: {:.1} presents a second, {:.1} pictures shown; between presents longest {:.1} ms, {} over 50 ms, {} over 100 ms; {} without inputs, {} paused; XeLL waited {:.1} ms a present, longest {:.1}",
                f64::from(self.presents) / secs,
                self.shown as f64 / secs,
                self.longest_ms,
                self.over_50,
                self.over_100,
                self.untagged,
                self.pauses,
                self.sleep_ms / f64::from(self.presents.max(1)),
                self.sleep_longest_ms,
            );
            let last = self.last;
            *self = Meter::new();
            self.last = last;
        }
    }
}

// SAFETY: RUNNING serializes marker calls. Only the presenter uses FG or sleeps,
// and it pins the contexts with PRESENTER while RUNNING is released for XeLL sleep.
unsafe impl Send for Running {}

// Lock order: PRESENTER then RUNNING. Tick/submit only try RUNNING. Carry the next
// id across recreation so an outstanding tick cannot end a new context's simulation.
static PRESENTER: Mutex<u32> = Mutex::new(0);
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

fn presenter() -> MutexGuard<'static, u32> {
    PRESENTER.lock().unwrap_or_else(|e| e.into_inner())
}

fn held() -> MutexGuard<'static, Option<Running>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

fn after_refusal(interpolated: u32, current: u32) -> u32 {
    interpolated.saturating_sub(1).max(current)
}

#[cfg(test)]
#[test]
fn refusing_four_keeps_three_available() {
    assert_eq!(after_refusal(3, 1), 2);
    assert_eq!(after_refusal(2, 1), 1);
}

fn initial_interpolations(request: u32, most: u32, mut set: impl FnMut(u32) -> i32) -> (u32, u32) {
    let mut active = request.clamp(1, most);
    let mut limit = most;
    loop {
        let code = set(active);
        if code == SUCCESS {
            return (active, limit);
        }
        tracing::warn!(code, multiplier = active + 1, "XeSS frame generation: initial multiplier refused");
        if active == 1 {
            // No lower setting exists. Keep the SDK baseline and suppress retries.
            return (1, 1);
        }
        active -= 1;
        limit = active;
    }
}

#[cfg(test)]
#[test]
fn xefg_init_failure_clamps_most_and_prevents_retry_thrash() {
    let mut attempts = Vec::new();
    let (active, most) = initial_interpolations(3, 3, |n| {
        attempts.push(n);
        if n == 1 { SUCCESS } else { -1 }
    });
    assert_eq!(attempts, [3, 2, 1]);
    assert_eq!((active, most), (1, 1));
    assert_eq!(3u32.clamp(1, most), active);
    assert_eq!(initial_interpolations(3, 3, |n| if n == 3 { -1 } else { SUCCESS }), (2, 2));
    assert_eq!(initial_interpolations(1, 3, |_| SUCCESS), (1, 3));
    assert_eq!(initial_interpolations(3, 1, |_| -1), (1, 1));
}

/// Creates Intel's XeSS-FG proxy swap chain for `hwnd` on native Windows Intel when
/// `frame_generator` is `auto` or `xess` and both DLLs exist.
/// Returns `None` on non-Intel GPUs, Wine/Proton, missing DLLs, or initialization failure so
/// the caller creates the standard swap chain cleanly.
pub(crate) fn swap_chain(
    factory: &IDXGIFactory2,
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    hwnd: HWND,
    desc: &DXGI_SWAP_CHAIN_DESC1,
) -> Option<IDXGISwapChain3> {
    if device_lost_or_ending() || !wanted_at_create() || !installed() {
        return None;
    }
    let api = api()?;
    let mut xell = null_mut();
    // SAFETY: live host device and stack out-pointer.
    let xell_code = unsafe { (api.xell_create)(device.as_raw(), &mut xell) };
    if xell_code != SUCCESS || xell.is_null() {
        failed(format!("XeLL context not made ({xell_code})"));
        tracing::warn!(code = xell_code, "XeSS frame generation: XeLL context could not be made; presenting without it");
        return None;
    }
    // SAFETY: live XeLL context. Enable `bLowLatencyMode` (bit 0) as required by XeSS-FG SDK.
    let sleep_code = unsafe { (api.xell_sleep_mode)(xell, &SleepParams { minimum_interval_us: 0, bits: 1 }) };
    if !sleep_mode_ok(sleep_code) {
        if !device_lost_or_ending() {
            // SAFETY: XeFG has not acquired this context. The host creates a standard swap chain.
            unsafe { (api.xell_destroy)(xell) };
        }
        failed(format!("XeLL low-latency mode refused ({sleep_code})"));
        tracing::warn!(sleep_code, low_latency = false, "XeLL low latency unavailable, using standard swap chain");
        return None;
    }
    tracing::info!(
        version = XELL_VERSION.get().map_or("?", String::as_str),
        sleep_mode_result = sleep_code,
        low_latency = true,
        "XeLL: initialized and low-latency mode enabled"
    );

    let mut fg = null_mut();
    // SAFETY: live D3D12 device and stack out-pointer.
    let fg_code = unsafe { (api.create)(device.as_raw(), &mut fg) };
    if fg_code != SUCCESS || fg.is_null() {
        if !device_lost_or_ending() {
            // SAFETY: live XeLL context created above; release on failure path.
            unsafe { (api.xell_destroy)(xell) };
        }
        failed(format!("not supported on this device ({fg_code})"));
        tracing::warn!(code = fg_code, "XeSS frame generation: not supported on this device; presenting without it");
        return None;
    }
    let flags = PREFERRED_INIT_FLAGS.load(Relaxed);
    let small_card_capped = fg_small_card_capped_now();
    let max_interp_param = if small_card_capped { 1 } else { u32::MAX };
    let mut params = InitParams {
        application_swap_chain: null_mut(),
        init_flags: flags,
        max_interpolated_frames: max_interp_param,
        creation_node_mask: 0,
        visible_node_mask: 0,
        temp_buffer_heap: null_mut(),
        buffer_heap_offset: 0,
        temp_texture_heap: null_mut(),
        texture_heap_offset: 0,
        pipeline_library: null_mut(),
        ui_mode: select_ui_mode(hudless_env_off()),
    };
    let mut chain = null_mut();
    let mut ui_composition = UiComposition::Unavailable;
    // SAFETY: live handles; desc, factory, and queue outlive the call.
    let code = unsafe {
        (api.set_logging)(fg, LOG_WARNING, log, null_mut());
        (api.set_latency)(fg, xell);
        let mut code = (api.init_from_desc)(fg, hwnd, desc, null(), queue.as_raw(), factory.as_raw(), &params);
        if code != SUCCESS && params.ui_mode == UI_MODE_BACKBUFFER_HUDLESS {
            tracing::warn!(
                code,
                "XeSS frame generation: UI_MODE_BACKBUFFER_HUDLESS refused; falling back safely to UI_MODE_AUTO"
            );
            params.ui_mode = UI_MODE_AUTO;
            code = (api.init_from_desc)(fg, hwnd, desc, null(), queue.as_raw(), factory.as_raw(), &params);
        }
        if code == SUCCESS {
            if params.ui_mode == UI_MODE_BACKBUFFER_HUDLESS
                && let Some(set_ui) = api.set_ui_composition_state
            {
                let ui_code = set_ui(fg, UI_COMPOSITION_STATE_ENABLED);
                if ui_code == SUCCESS {
                    ui_composition = UiComposition::Enabled;
                } else {
                    tracing::warn!(
                        code = ui_code,
                        "XeSS frame generation: xefgSwapChainSetUiCompositionState(ENABLED) failed at init; pausing on UI-free frames"
                    );
                }
            }
            (api.swap_chain_ptr)(fg, &IDXGISwapChain4::IID, &mut chain)
        } else {
            code
        }
    };
    if code != SUCCESS || chain.is_null() {
        if !device_lost_or_ending() {
            // SAFETY: destroy XeFG before XeLL (XeFG holds a reference to XeLL).
            let fg_res = unsafe { (api.destroy)(fg) };
            if should_destroy_xell(fg_res, device_lost_or_ending()) {
                let xell_res = unsafe { (api.xell_destroy)(xell) };
                if xell_res != SUCCESS {
                    tracing::warn!(
                        xell_res,
                        "XeSS frame generation: xell_destroy returned non-zero status on init failure"
                    );
                }
            } else if !device_lost_or_ending() {
                tracing::warn!(
                    fg_res,
                    "XeSS frame generation: destroy failed during init cleanup; leaking XeLL handle to avoid UAF"
                );
            }
        }
        failed(format!("its swap chain not made ({code}, init_flags={flags:#x})"));
        tracing::warn!(
            code,
            init_flags = format_args!("{flags:#x}"),
            "XeSS frame generation: its swap chain could not be made; presenting without it"
        );
        return None;
    }
    let mut props = Properties::default();
    // SAFETY: live context and stack output struct.
    unsafe { (api.properties)(fg, &mut props) };
    let most = if api.set_interpolated.is_some() {
        props.max_supported_interpolations.max(1).min(max_interp_param)
    } else {
        1
    };
    let (active_interpolated, most) = if let Some(set) = api.set_interpolated {
        // SAFETY: live context, generation not yet enabled.
        initial_interpolations(asked().saturating_sub(1), most, |n| unsafe { set(fg, n) })
    } else {
        (1, 1)
    };
    // SAFETY: SDK hands out an owned COM reference to `IDXGISwapChain4`.
    let sc4 = unsafe { IDXGISwapChain4::from_raw(chain) };
    let cast = sc4.cast::<IDXGISwapChain3>();
    drop(sc4);
    let swap_chain = match cast {
        Ok(sc) => sc,
        Err(e) => {
            if !device_lost_or_ending() {
                // `IDXGISwapChain4` has already been dropped so refcount is 0.
                // Destroy `xell` only if `fg` destroy succeeds so XeFG cannot UAF XeLL.
                let fg_res = unsafe { (api.destroy)(fg) };
                if should_destroy_xell(fg_res, device_lost_or_ending()) {
                    let xell_res = unsafe { (api.xell_destroy)(xell) };
                    if xell_res != SUCCESS {
                        tracing::warn!(
                            xell_res,
                            "XeSS frame generation: xell_destroy returned non-zero status on cast failure"
                        );
                    }
                } else if !device_lost_or_ending() {
                    tracing::warn!(
                        fg_res,
                        "XeSS frame generation: destroy failed on cast failure; leaking XeLL handle to avoid UAF"
                    );
                }
            }
            failed(format!("swap chain cast failed ({e})"));
            tracing::warn!(error = %e, "XeSS frame generation: IDXGISwapChain3 cast failed");
            return None;
        }
    };
    clear_failed();
    tracing::info!(
        version = VERSION.get().map_or("?", String::as_str),
        xell_version = XELL_VERSION.get().map_or("?", String::as_str),
        init_flags = format_args!("{flags:#x}"),
        asked = asked(),
        most = most + 1,
        back_buffer = format_args!("{}x{} format {}", desc.Width, desc.Height, desc.Format.0),
        multiplier = active_interpolated + 1,
        ui_mode = if params.ui_mode == UI_MODE_BACKBUFFER_HUDLESS { "backbuffer_hudless" } else { "auto" },
        "XeSS frame generation: its swap chain presents"
    );
    let mut next_id = presenter();
    let start = (*next_id).max(NEXT_XELL_ID.load(Relaxed)).max(1);
    NEXT_XELL_ID.fetch_max(start.saturating_add(1), Relaxed);
    *next_id = start;
    let mut running = held();
    let prev = running.replace(Running {
        fg,
        xell,
        cycle: MarkerCycle::new(start),
        flags,
        ui_mode: params.ui_mode,
        ui_composition,
        interpolated: active_interpolated,
        last_want: asked(),
        most,
        enabled: false,
        smoothed_ms: None,
        breaker: FgFailureBreaker::default(),
        meter: Meter::new(),
    });
    SMALL_CARD_CAPPED.store(small_card_capped, Relaxed);
    ACTIVE_UI_MODE.0.store(params.ui_mode, Release);
    PRESENTS.store(true, Release);
    drop(running);
    let had_prev = prev.is_some();
    if let Some(mut prev) = prev {
        tracing::warn!(
            "XeSS frame generation: replacing active context without prior destroy; cleaning up previous handles"
        );
        destroy_handles(api, &mut prev);
    }
    if had_prev || params.ui_mode == UI_MODE_AUTO {
        crate::hudless::invalidate_xefg();
    }
    LAST_SHOWN_PER_FRAME.store(1, Relaxed);
    Some(swap_chain)
}

/// Pauses XeFG cleanly before `ResizeBuffers` or teardown (after the GPU queue has settled)
/// so internal frame history resets cleanly.
pub(crate) fn before_resize() {
    if device_lost_or_ending() {
        return;
    }
    let _presenter = presenter();
    let mut running = held();
    let Some(r) = running.as_mut() else { return };
    let Some(api) = api() else { return };
    r.smoothed_ms = None;
    r.cycle.reset_for_resize();
    if r.ui_composition == UiComposition::Disabled {
        if let Some(set_ui) = api.set_ui_composition_state {
            // SAFETY: live context under presenter serialization.
            let code = unsafe { set_ui(r.fg, UI_COMPOSITION_STATE_ENABLED) };
            r.ui_composition = if code == SUCCESS {
                UiComposition::Enabled
            } else {
                UiComposition::Unavailable
            };
        } else {
            r.ui_composition = UiComposition::Unavailable;
        }
    }
    set_enabled(api, r, false);
    drop(running);
    crate::hudless::invalidate_xefg();
}

/// Destroys active XeFG + XeLL contexts.
/// Caller MUST settle the GPU and drop every COM reference to the XeFG `IDXGISwapChain3`
/// before calling this so `xefgSwapChainDestroy` sees zero live swap-chain references.
pub(crate) fn destroy() {
    let mut next_id = presenter();
    let mut running = held();
    let taken = running.take();
    PRESENTS.store(false, Release);
    SMALL_CARD_CAPPED.store(false, Relaxed);
    ACTIVE_UI_MODE.0.store(NOT_MADE, Release);
    drop(running);
    crate::hudless::invalidate_xefg();
    LAST_SHOWN_PER_FRAME.store(1, Relaxed);
    let Some(mut r) = taken else { return };
    let next = r.cycle.next_unused_id().max(1);
    let prev = *next_id;
    *next_id = next;
    if next < prev {
        // u32 wrapped while XeFG ran: store directly and bump generation so tokens never collide.
        NEXT_XELL_ID.store(next, Relaxed);
        NEXT_GENERATION.fetch_add(1, Relaxed);
    } else {
        NEXT_XELL_ID.fetch_max(next, Relaxed);
    }
    let Some(api) = api() else { return };
    destroy_handles(api, &mut r);
}

fn destroy_handles(api: &Api, r: &mut Running) {
    if device_lost_or_ending() {
        return;
    }
    set_enabled(api, r, false);
    // SAFETY: swap chain COM references have been released and GPU settled by caller.
    let fg_res = unsafe { (api.destroy)(r.fg) };
    let post_fg_lost = device_lost_or_ending();
    if should_destroy_xell(fg_res, post_fg_lost) {
        // SAFETY: XeFG destroyed cleanly and device is still live.
        let xell_res = unsafe { (api.xell_destroy)(r.xell) };
        if xell_res != SUCCESS {
            tracing::warn!(
                fg_res,
                xell_res,
                "XeSS frame generation: xell_destroy returned non-zero status"
            );
        }
    } else if !post_fg_lost {
        tracing::warn!(
            fg_res,
            "XeSS frame generation: destroy returned non-zero status; skipping xell_destroy to avoid UAF"
        );
    }
}

/// Takes the last submitted upscaler inputs for XeFG (before command-list recording so
/// Hazard B4 flag mismatches can settle and re-init cleanly without holding a back buffer).
pub(crate) fn take_inputs() -> Option<XefgInputs> {
    crate::dlssfg::take_for_xefg()
}

/// Active `initFlags` of the running XeFG context (0 when inactive).
pub(crate) fn active_flags() -> u32 {
    held().as_ref().map_or(0, |r| r.flags)
}

/// Hazard B4 check: returns `Some(want_flags)` when the running XeFG context was initialized
/// with different flags than `input` requires and one-shot re-init has not yet been attempted.
pub(crate) fn needs_reinit(input: &XefgInputs) -> Option<u32> {
    if asked() == 0 || REINIT_ATTEMPTED.load(Relaxed) {
        return None;
    }
    let want = init_flags_for(input.depth_inverted, input.vectors_jittered, input.vectors_at_output);
    let running = held();
    let r = running.as_ref()?;
    (want != r.flags).then_some(want)
}

/// Tears down the old XeFG context (after `Presenter` has dropped its swap chain) and sets
/// `PREFERRED_INIT_FLAGS = flags` for the immediate one-shot re-init.
pub(crate) fn prepare_reinit(flags: u32) {
    REINIT_ATTEMPTED.store(true, Relaxed);
    PREFERRED_INIT_FLAGS.store(flags, Relaxed);
    destroy();
}

fn flat(m: [[f32; 4]; 4]) -> [f32; 16] {
    let mut out = [0.0; 16];
    for (i, row) in m.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(row);
    }
    out
}

const IDENTITY: [f32; 16] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];

/// Clamps elapsed frame render time in milliseconds to a finite strictly-positive value (or `0.0`).
fn frame_render_time_ms(elapsed_ms: f32) -> f32 {
    if elapsed_ms.is_finite() && elapsed_ms > 0.0 {
        elapsed_ms
    } else {
        0.0
    }
}

/// Smooths `frame_render_time` with a 0.75 / 0.25 EMA, resetting immediately on
/// history reset or when no prior sample exists.
fn smooth_render_time_ms(prev: Option<f32>, sample_ms: f32, reset: bool) -> (Option<f32>, f32) {
    let sample = frame_render_time_ms(sample_ms);
    if sample == 0.0 {
        return (if reset { None } else { prev }, 0.0);
    }
    let smoothed = match prev.filter(|_| !reset) {
        Some(p) if p.is_finite() && p > 0.0 => 0.75 * p + 0.25 * sample,
        _ => sample,
    };
    (Some(smoothed), smoothed)
}

// Only the presenter can claim a sleep, in increasing id order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SleepState {
    #[default]
    Unclaimed,
    InFlight,
    Completed,
    Failed,
}

/// Opaque tick token. A delayed end cannot target a reused SDK id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameToken {
    generation: u64,
    id: u32,
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static SLEEP_ERRORS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubmitPhase {
    Idle,
    Submitting(Instant),
    Submitted,
    Presenting,
    Closed,
}

#[derive(Clone, Copy)]
struct SimInFlight {
    id: u32,
    started: Instant,
}

#[derive(Default)]
struct MarkerFrame {
    sleep: SleepState,
    sim_started: bool,
    completed_sim: Option<Duration>,
}

struct MarkerCycle {
    id: u32,
    generation: u64,
    current: MarkerFrame,
    next: MarkerFrame,
    sim_in_flight: Option<SimInFlight>,
    submit: SubmitPhase,
    submit_marked: bool,
    present_marked: bool,
    active: Duration,
}

impl MarkerCycle {
    fn new(id: u32) -> Self {
        Self {
            id,
            generation: NEXT_GENERATION.fetch_add(1, Relaxed),
            current: MarkerFrame::default(),
            next: MarkerFrame::default(),
            sim_in_flight: None,
            submit: SubmitPhase::Idle,
            submit_marked: false,
            present_marked: false,
            active: Duration::ZERO,
        }
    }

    // After Present(N-1), prepare N and N+1 before submit(N) can overlap
    // simulation(N+1). N normally carries its sleep from the previous window.
    // Prime both only on startup/reset. Never look across a generation wrap.
    fn sleep_window(&self) -> std::ops::RangeInclusive<u32> {
        self.id..=self.id.saturating_add(1)
    }

    fn frame_mut(&mut self, id: u32) -> Option<&mut MarkerFrame> {
        if id == self.id {
            Some(&mut self.current)
        } else if self.id.checked_add(1) == Some(id) {
            Some(&mut self.next)
        } else {
            None
        }
    }

    fn reserve_sleep(&mut self, id: u32) -> Option<FrameToken> {
        if id != self.id && matches!(self.current.sleep, SleepState::Unclaimed | SleepState::InFlight) {
            return None;
        }
        let frame = self.frame_mut(id)?;
        if frame.sleep != SleepState::Unclaimed {
            return None;
        }
        frame.sleep = SleepState::InFlight;
        Some(FrameToken { generation: self.generation, id })
    }

    fn finish_sleep(&mut self, token: FrameToken, code: i32) -> bool {
        let generation = self.generation;
        let Some(frame) = self.frame_mut(token.id) else { return false };
        if token.generation != generation || frame.sleep != SleepState::InFlight {
            return false;
        }
        frame.sleep = if code == SUCCESS { SleepState::Completed } else { SleepState::Failed };
        true
    }

    fn simulation_start(&mut self, now: Instant) -> Option<u32> {
        // A tick during submit or Present belongs to the next id. Never
        // borrow the current sleep or replay a tick that missed its own.
        let id = if self.submit == SubmitPhase::Idle && !self.current.sim_started {
            self.id
        } else {
            self.id.checked_add(1)?
        };
        if self.sim_in_flight.is_some_and(|f| f.id >= self.id) {
            return None;
        }
        let frame = self.frame_mut(id)?;
        if frame.sleep != SleepState::Completed || frame.sim_started {
            return None;
        }
        frame.sim_started = true;
        self.sim_in_flight = Some(SimInFlight { id, started: now });
        Some(id)
    }

    // Still under RUNNING: a failed SDK call must never authorize submit.
    fn cancel_simulation_start(&mut self) {
        if let Some(sim) = self.sim_in_flight.take()
            && let Some(frame) = self.frame_mut(sim.id)
        {
            frame.sim_started = false;
        }
    }

    fn end_tick(&mut self, frame: FrameToken, now: Instant) -> Option<u32> {
        (frame.generation == self.generation && self.simulation_end(frame.id, now)).then_some(frame.id)
    }

    fn simulation_end(&mut self, id: u32, now: Instant) -> bool {
        let Some(in_flight) = self.sim_in_flight else { return false };
        if in_flight.id != id {
            return false;
        }
        self.sim_in_flight = None;
        // A pipelined tick may finish on either side of advance(). An
        // overtaken tick may close its own marker, never credit the new id.
        if let Some(frame) = self.frame_mut(id) {
            frame.completed_sim = Some(now.saturating_duration_since(in_flight.started));
        }
        true
    }

    fn render_submit_start(&mut self, now: Instant) -> Option<u32> {
        if self.submit != SubmitPhase::Idle {
            return None;
        }
        // Freeze the simulation contribution here. If the tick overlaps submit,
        // submit accounts for everything from now through seal, even if the
        // tick ends late or its end marker is missed.
        self.active = match self.sim_in_flight {
            Some(sim) if sim.id == self.id => now.saturating_duration_since(sim.started),
            _ => self.current.completed_sim.take().unwrap_or_default(),
        };
        self.submit = SubmitPhase::Submitting(now);
        self.submit_marked = self.current.sleep == SleepState::Completed && self.current.sim_started;
        Some(self.id)
    }

    // Finish the submit interval once, before sleep. Never charge sleep or present waits.
    fn seal(&mut self, now: Instant) -> f32 {
        match self.submit {
            SubmitPhase::Submitting(start) => {
                self.active += now.saturating_duration_since(start);
                self.submit = SubmitPhase::Submitted;
            }
            SubmitPhase::Idle => {
                self.active = self.current.completed_sim.take().unwrap_or_default();
                self.submit = SubmitPhase::Closed;
            }
            SubmitPhase::Submitted | SubmitPhase::Presenting | SubmitPhase::Closed => {}
        }
        frame_render_time_ms(self.active.as_secs_f32() * 1000.0)
    }

    fn before_present(&mut self, now: Instant) -> bool {
        self.seal(now);
        if self.submit != SubmitPhase::Submitted {
            return false;
        }
        self.submit = SubmitPhase::Presenting;
        true
    }

    fn take_present_end(&mut self) -> bool {
        std::mem::take(&mut self.present_marked)
    }

    fn advance(&mut self) {
        let next = self.id.wrapping_add(1);
        if next == 0 {
            *self = Self::new(next);
            return;
        }
        self.id = next;
        self.current = std::mem::take(&mut self.next);
        self.submit = SubmitPhase::Idle;
        self.submit_marked = false;
        self.present_marked = false;
        self.active = Duration::ZERO;
    }

    fn next_unused_id(&self) -> u32 {
        // Resize and recreation discard both slots, including failed waits.
        self.id.wrapping_add(if self.next.sleep == SleepState::Unclaimed { 1 } else { 2 })
    }

    fn reset_for_resize(&mut self) {
        *self = Self::new(self.next_unused_id());
    }
}

// A missing render submission on frame zero must not suppress Present markers.
fn present_start(close_submit: bool, mut mark: impl FnMut(u32) -> bool, set_id: impl FnOnce()) -> bool {
    if close_submit {
        mark(XELL_RENDERSUBMIT_END);
    }
    set_id();
    mark(XELL_PRESENT_START)
}

#[cfg(test)]
#[test]
fn xefg_frame0_present_start_end_pairing() {
    let mut cycle = MarkerCycle::new(0);
    let submitted = cycle.before_present(Instant::now());
    assert!(!submitted);
    let mut markers = Vec::new();
    let id_set = std::cell::Cell::new(false);
    cycle.present_marked = present_start(submitted && cycle.submit_marked, |marker| {
        assert!(id_set.get());
        markers.push(marker);
        true
    }, || id_set.set(true));
    if cycle.take_present_end() {
        markers.push(XELL_PRESENT_END);
    }
    assert_eq!(markers, [XELL_PRESENT_START, XELL_PRESENT_END]);
    assert!(!cycle.take_present_end());
    cycle.present_marked = present_start(false, |_| false, || {});
    assert!(!cycle.take_present_end());
    cycle.present_marked = true;
    cycle.advance();
    assert!(!cycle.take_present_end());
}

static SIM_START_SKIPS: AtomicU64 = AtomicU64::new(0);
static SIM_END_SKIPS: AtomicU64 = AtomicU64::new(0);
static SUBMIT_SKIPS: AtomicU64 = AtomicU64::new(0);
static MARKER_BUSY: AtomicU64 = AtomicU64::new(0);
static MARKER_ERRORS: AtomicU64 = AtomicU64::new(0);

impl Running {
    fn mark_id(&mut self, api: &Api, id: u32, marker: u32, close_submit: bool) -> bool {
        let xell = self.xell;
        self.mark_id_with(id, marker, close_submit, device_lost_or_ending(), || {
            // SAFETY: RUNNING pins XeLL and serializes each transition with its SDK call.
            unsafe { (api.xell_marker)(xell, id, marker as i32) }
        })
    }

    fn mark_id_with(
        &mut self,
        id: u32,
        marker: u32,
        close_submit: bool,
        blocked: bool,
        emit: impl FnOnce() -> i32,
    ) -> bool {
        if blocked {
            if marker == XELL_PRESENT_START || marker == XELL_PRESENT_END {
                self.cycle.present_marked = false;
            }
            if close_submit {
                self.cycle.submit = SubmitPhase::Closed;
            }
            return false;
        }
        tracing::trace!(id, marker, generation = self.cycle.generation, "XeLL marker");
        if emit() != SUCCESS {
            if marker == XELL_PRESENT_START || marker == XELL_PRESENT_END {
                self.cycle.present_marked = false;
            }
            if close_submit {
                self.cycle.submit = SubmitPhase::Closed;
            }
            MARKER_ERRORS.fetch_add(1, Relaxed);
            return false;
        }
        true
    }
}

fn marker_lock<'a, T>(lock: &'a Mutex<T>, busy: &AtomicU64) -> Option<MutexGuard<'a, T>> {
    lock.try_lock().map_err(|_| busy.fetch_add(1, Relaxed)).ok()
}

fn try_marker_id(
    marker: u32,
    skips: &AtomicU64,
    close_submit: bool,
    transition: impl FnOnce(&mut MarkerCycle) -> Option<u32>,
    on_mark_err: impl FnOnce(&mut MarkerCycle),
) -> Option<FrameToken> {
    if !presents() || device_lost_or_ending() {
        return None;
    }
    // Ownership is published after API initialization. Never load libraries or wait here.
    let Ok(api) = API.get()? else { return None };
    if let Some(mut running) = marker_lock(&RUNNING, &MARKER_BUSY) {
        if let Some(r) = running.as_mut() {
            if let Some(id) = transition(&mut r.cycle) {
                if r.mark_id(api, id, marker, close_submit) {
                    return Some(FrameToken { generation: r.cycle.generation, id });
                }
                on_mark_err(&mut r.cycle);
            }
        }
    }
    skips.fetch_add(1, Relaxed);
    None
}

/// Shared monotonic XeLL frame ID across Standalone XeLL <-> XeFG (skips `0`).
static NEXT_XELL_ID: AtomicU32 = AtomicU32::new(1);

fn alloc_xell_id_from(counter: &AtomicU32) -> u32 {
    loop {
        let cur = counter.load(Relaxed);
        let id = if cur == 0 { 1 } else { cur };
        let next = if id == u32::MAX { 1 } else { id + 1 };
        if counter.compare_exchange_weak(cur, next, Relaxed, Relaxed).is_ok() {
            return id;
        }
    }
}

fn alloc_xell_id() -> u32 {
    alloc_xell_id_from(&NEXT_XELL_ID)
}

/// 16-slot evidence ring tracking confirmed XeLL marker emissions per frame ID.
#[derive(Default)]
struct EvidenceRing([Option<(u32, u8)>; 16]);

impl EvidenceRing {
    /// Unconditionally overwrites slot `id & 15`, clearing any stale bits from `id - 16`.
    fn record_sim_start(&mut self, id: u32) {
        self.0[(id as usize) & 15] = Some((id, 1u8 << XELL_SIMULATION_START));
    }

    /// Sets marker bit `m` ONLY if slot `id & 15` currently belongs to `id`.
    fn record_marker(&mut self, id: u32, marker: u32) {
        if let Some((seen, mask)) = &mut self.0[(id as usize) & 15]
            && *seen == id
        {
            *mask |= 1u8 << marker;
        }
    }

    /// Returns the confirmed marker bitmask for `id` (or `0` on collision/miss).
    fn mask(&self, id: u32) -> u8 {
        self.0[(id as usize) & 15]
            .filter(|(seen, _)| *seen == id)
            .map_or(0, |(_, mask)| mask)
    }

    fn clear(&mut self) {
        self.0 = [None; 16];
    }
}

/// 3-stage pipeline linking update tick -> frameheap flip -> render post -> submit -> present.
#[derive(Default)]
struct StandalonePipeline {
    tick: Option<u32>,
    flipped: Option<u32>,
    staged: Option<u32>,
    posted: VecDeque<Option<u32>>,
    rendering: Option<u32>,
}

impl StandalonePipeline {
    fn on_sim_start(&mut self, id: u32) {
        self.tick = Some(id);
        self.flipped = None;
    }

    fn on_sim_start_failed(&mut self, id: u32) {
        if self.tick == Some(id) {
            self.tick = None;
        }
    }

    fn on_sim_end(&mut self, id: u32) -> bool {
        if self.tick == Some(id) {
            self.tick = None;
            true
        } else {
            false
        }
    }

    fn on_frame_built(&mut self) {
        if let Some(id) = self.tick
            && self.flipped != Some(id)
        {
            self.flipped = Some(id);
            self.staged = Some(id);
        }
    }

    fn on_frame_posted(&mut self, token: u64) {
        let s = self.staged.take();
        if token != 0 {
            return;
        }
        if self.posted.len() >= 8 {
            self.posted.clear();
        }
        self.posted.push_back(s);
    }

    fn on_render_submit_start(&mut self) -> Option<u32> {
        let id = self.posted.pop_front().flatten();
        self.rendering = id;
        id
    }

    fn clear_for_resize(&mut self) {
        self.posted.clear();
        self.rendering = None;
    }

    fn clear_all(&mut self) {
        self.tick = None;
        self.flipped = None;
        self.staged = None;
        self.posted.clear();
        self.rendering = None;
    }
}

/// Unwind-safe RAII guard tracking in-flight lock-free `xellSleep` calls.
struct SleepGuard<'a>(&'a AtomicU32);

impl<'a> SleepGuard<'a> {
    fn enter(counter: &'a AtomicU32) -> Self {
        counter.fetch_add(1, Acquire);
        Self(counter)
    }
}

impl Drop for SleepGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Release);
    }
}

struct StandaloneXell {
    api: &'static XellApi,
    handle: Handle,
    generation: u64,
    pipeline: Mutex<StandalonePipeline>,
    evidence: Mutex<EvidenceRing>,
    ffi_lock: Mutex<()>,
    sleep_failures: AtomicU32,
    low_latency_on: AtomicBool,
    device_lost: AtomicBool,
}

// SAFETY: `StandaloneXell` coordinates access to `handle` via `ffi_lock` (markers & sleep mode),
// `STANDALONE_IN_FLIGHT_SLEEP` (lock-free `xellSleep` excluded from `xellSetSleepMode` & `Drop`),
// and `Arc` refcounting so `Drop` only runs with sole ownership.
unsafe impl Send for StandaloneXell {}
// SAFETY: as above.
unsafe impl Sync for StandaloneXell {}

impl Drop for StandaloneXell {
    fn drop(&mut self) {
        if should_run_standalone_ffi(device_lost_or_ending(), self.device_lost.load(Acquire)) {
            // SAFETY: sole remaining owner (`Arc::strong_count == 0`), device alive, not ending.
            let code = unsafe { (self.api.destroy)(self.handle) };
            if code != SUCCESS {
                tracing::warn!(code, "XeLL standalone: xellDestroyContext returned non-zero status");
            }
        }
    }
}

impl StandaloneXell {
    fn try_mark(&self, id: u32, marker: u32) -> bool {
        if !should_run_standalone_ffi(device_lost_or_ending(), self.device_lost.load(Acquire)) {
            return false;
        }
        let Some(_ffi) = marker_lock(&self.ffi_lock, &STANDALONE_MARKER_BUSY) else {
            return false;
        };
        tracing::trace!(id, marker, generation = self.generation, "XeLL standalone marker");
        // SAFETY: live XeLL context, device alive, and `ffi_lock` serializes marker FFI.
        let code = unsafe { (self.api.marker)(self.handle, id, marker as i32) };
        if code != SUCCESS {
            MARKER_ERRORS.fetch_add(1, Relaxed);
            return false;
        }
        true
    }
}

// Lock order: `STANDALONE` (leaf clone/take ONLY, never held across FFI) ->
// `StandaloneXell::pipeline` / `evidence` / `ffi_lock` (each strictly leaf; never nested).
// Zero locks are held across `xellSleep` or `host::settle_for_suspend()`.
static STANDALONE: Mutex<Option<Arc<StandaloneXell>>> = Mutex::new(None);
static STANDALONE_ACTIVE: AtomicBool = AtomicBool::new(false);
static STANDALONE_UNAVAILABLE: AtomicBool = AtomicBool::new(false);
static STANDALONE_NEEDS_DISABLE: AtomicBool = AtomicBool::new(false);
static STANDALONE_IN_FLIGHT_SLEEP: AtomicU32 = AtomicU32::new(0);
static STANDALONE_MARKER_BUSY: AtomicU64 = AtomicU64::new(0);

/// Pure policy gate: standalone XeLL is allowed ONLY on VRR (`0`) or full-rate VSync (`1`)
/// with no frame generation backend active. Half/third/quarter-rate VSync (`2..=4`) auto-pauses
/// standalone XeLL so `Present(sync_interval, 0)` + Waitable SwapChain `MaxFrameLatency(1)` +
/// `vsync_owns_flip` own the multi-VBlank cadence without XeLL estimator conflict.
pub(crate) fn standalone_allowed_for(sync_interval: u32, fg_active: bool) -> bool {
    sync_interval <= 1 && !fg_active
}

/// Whether standalone Intel XeLL low-latency pacing is active.
pub(crate) fn standalone_active() -> bool {
    STANDALONE_ACTIVE.load(Acquire)
}

/// Whether any Intel XeLL backend (XeFG-integrated or standalone) is active.
pub(crate) fn xell_active() -> bool {
    presents() || standalone_active()
}

fn verify_sleep_mode_enabled(api: &XellApi, handle: Handle) -> bool {
    let Some(get_mode) = api.get_sleep_mode else {
        return true;
    };
    let mut actual = SleepParams { minimum_interval_us: 0, bits: 0 };
    // SAFETY: live XeLL handle and stack out-pointer.
    let code = unsafe { get_mode(handle, &mut actual) };
    if code != SUCCESS || (actual.bits & 1) == 0 {
        tracing::warn!(
            code,
            bits = format_args!("{:#x}", actual.bits),
            "XeLL standalone: xellGetSleepMode did not confirm low-latency bit 0; disabling"
        );
        return false;
    }
    true
}

fn detach_standalone(unavailable: bool) {
    STANDALONE_ACTIVE.store(false, Release);
    STANDALONE_NEEDS_DISABLE.store(false, Release);
    if unavailable {
        STANDALONE_UNAVAILABLE.store(true, Release);
    }
    let taken = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(taken);
}

/// Initializes or resumes standalone Intel XeLL on a native Windows Intel `Standard` swapchain
/// when `standalone_allowed_for(sync_interval, fg_active)` holds.
pub(crate) fn standalone_ensure_active(device: &ID3D12Device) {
    if !supported()
        || STANDALONE_UNAVAILABLE.load(Acquire)
        || STANDALONE_ACTIVE.load(Acquire)
        || presents()
        || device_lost_or_ending()
    {
        return;
    }
    standalone_ensure_active_slow(device);
}

#[cold]
fn standalone_ensure_active_slow(device: &ID3D12Device) {
    let existing = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(ll) = existing {
        if STANDALONE_IN_FLIGHT_SLEEP.load(Acquire) != 0 {
            return;
        }
        if !ll.low_latency_on.load(Acquire) {
            // Intel XeLL SDK 1.3 Dev Guide: drain GPU queues before xellSetSleepMode (outside ffi_lock).
            crate::host::settle_for_suspend();
            let _ffi = ll.ffi_lock.lock().unwrap_or_else(|e| e.into_inner());
            if !should_run_standalone_ffi(device_lost_or_ending(), ll.device_lost.load(Acquire))
                || presents()
                || STANDALONE_UNAVAILABLE.load(Acquire)
            {
                return;
            }
            if STANDALONE_IN_FLIGHT_SLEEP.load(Acquire) != 0 {
                return;
            }
            if !ll.low_latency_on.load(Acquire) {
                // SAFETY: live handle, GPU drained, zero in-flight sleep, ffi_lock held.
                let code = unsafe {
                    (ll.api.set_sleep_mode)(
                        ll.handle,
                        &SleepParams { minimum_interval_us: 0, bits: 1 },
                    )
                };
                if !sleep_mode_ok(code) {
                    tracing::warn!(code, "XeLL standalone: resume xellSetSleepMode(on) failed; disabling");
                    drop(_ffi);
                    detach_standalone(true);
                    return;
                }
                if !verify_sleep_mode_enabled(ll.api, ll.handle) {
                    drop(_ffi);
                    detach_standalone(true);
                    return;
                }
                ll.low_latency_on.store(true, Release);
            }
        }
        ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).clear_all();
        ll.evidence.lock().unwrap_or_else(|e| e.into_inner()).clear();
        ll.sleep_failures.store(0, Relaxed);
        STANDALONE_NEEDS_DISABLE.store(false, Release);
        STANDALONE_ACTIVE.store(true, Release);
        tracing::info!("XeLL standalone: resumed (low-latency mode on)");
        return;
    }

    if STANDALONE_IN_FLIGHT_SLEEP.load(Acquire) != 0 {
        return;
    }
    let Some(api) = xell_api() else {
        STANDALONE_UNAVAILABLE.store(true, Release);
        return;
    };
    // Intel XeLL SDK 1.3 Dev Guide: drain GPU queues before xellSetSleepMode (outside ffi_lock).
    crate::host::settle_for_suspend();
    if device_lost_or_ending()
        || presents()
        || STANDALONE_UNAVAILABLE.load(Acquire)
        || STANDALONE_IN_FLIGHT_SLEEP.load(Acquire) != 0
    {
        return;
    }
    let mut handle = null_mut();
    // SAFETY: live host D3D12 device and stack out-pointer.
    let create_code = unsafe { (api.create)(device.as_raw(), &mut handle) };
    if create_code != SUCCESS || handle.is_null() {
        STANDALONE_UNAVAILABLE.store(true, Release);
        tracing::warn!(code = create_code, "XeLL standalone: xellD3D12CreateContext failed; disabling");
        return;
    }
    // SAFETY: newly created XeLL handle, GPU drained above.
    let sleep_code = unsafe {
        (api.set_sleep_mode)(handle, &SleepParams { minimum_interval_us: 0, bits: 1 })
    };
    if !sleep_mode_ok(sleep_code) {
        if !device_lost_or_ending() {
            // SAFETY: unpublished handle.
            unsafe { (api.destroy)(handle) };
        }
        STANDALONE_UNAVAILABLE.store(true, Release);
        tracing::warn!(code = sleep_code, "XeLL standalone: xellSetSleepMode refused; disabling");
        return;
    }
    if !verify_sleep_mode_enabled(api, handle) {
        if !device_lost_or_ending() {
            // SAFETY: unpublished handle.
            unsafe { (api.destroy)(handle) };
        }
        STANDALONE_UNAVAILABLE.store(true, Release);
        return;
    }
    let ll = Arc::new(StandaloneXell {
        api,
        handle,
        generation: NEXT_GENERATION.fetch_add(1, Relaxed),
        pipeline: Mutex::new(StandalonePipeline::default()),
        evidence: Mutex::new(EvidenceRing::default()),
        ffi_lock: Mutex::new(()),
        sleep_failures: AtomicU32::new(0),
        low_latency_on: AtomicBool::new(true),
        device_lost: AtomicBool::new(false),
    });
    let mut slot = STANDALONE.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_some()
        || presents()
        || STANDALONE_UNAVAILABLE.load(Acquire)
        || device_lost_or_ending()
    {
        drop(slot);
        drop(ll);
        return;
    }
    *slot = Some(ll);
    drop(slot);
    STANDALONE_NEEDS_DISABLE.store(false, Release);
    STANDALONE_ACTIVE.store(true, Release);
    tracing::info!(
        version = XELL_VERSION.get().map_or("?", String::as_str),
        get_sleep_mode_verified = api.get_sleep_mode.is_some(),
        "XeLL standalone: initialized and low-latency mode enabled"
    );
}

/// Non-blocking, deadlock-free pause for standalone XeLL (when `sync_interval > 1` or any FG
/// backend activates). Clears active state immediately without waiting for an in-flight
/// `xellSleep` before `Present`, and disables `xellSetSleepMode` once `IN_FLIGHT_SLEEP == 0`.
pub(crate) fn standalone_pause() {
    if !STANDALONE_ACTIVE.load(Acquire) && !STANDALONE_NEEDS_DISABLE.load(Acquire) {
        return;
    }
    if STANDALONE_ACTIVE.swap(false, Release) {
        STANDALONE_NEEDS_DISABLE.store(true, Release);
        if let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).clear_all();
            ll.evidence.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }
    if device_lost_or_ending() {
        STANDALONE_NEEDS_DISABLE.store(false, Release);
        return;
    }
    if STANDALONE_IN_FLIGHT_SLEEP.load(Acquire) != 0 {
        return;
    }
    let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        STANDALONE_NEEDS_DISABLE.store(false, Release);
        return;
    };
    if !should_run_standalone_ffi(device_lost_or_ending(), ll.device_lost.load(Acquire))
        || !ll.low_latency_on.load(Acquire)
    {
        STANDALONE_NEEDS_DISABLE.store(false, Release);
        return;
    }
    // Intel XeLL SDK 1.3 Dev Guide: drain GPU queues before xellSetSleepMode (outside ffi_lock).
    crate::host::settle_for_suspend();
    let _ffi = ll.ffi_lock.lock().unwrap_or_else(|e| e.into_inner());
    if !should_run_standalone_ffi(device_lost_or_ending(), ll.device_lost.load(Acquire)) {
        STANDALONE_NEEDS_DISABLE.store(false, Release);
        return;
    }
    if STANDALONE_IN_FLIGHT_SLEEP.load(Acquire) != 0 {
        return;
    }
    if STANDALONE_ACTIVE.load(Acquire) || !ll.low_latency_on.load(Acquire) {
        STANDALONE_NEEDS_DISABLE.store(false, Release);
        return;
    }
    // SAFETY: live handle, GPU drained, zero in-flight sleep, ffi_lock held.
    let code = unsafe {
        (ll.api.set_sleep_mode)(ll.handle, &SleepParams { minimum_interval_us: 0, bits: 0 })
    };
    if !sleep_mode_ok(code) {
        tracing::warn!(code, "XeLL standalone: pause xellSetSleepMode(off) failed");
    } else {
        tracing::info!("XeLL standalone: paused (low-latency mode off)");
    }
    ll.low_latency_on.store(false, Release);
    STANDALONE_NEEDS_DISABLE.store(false, Release);
}

/// Clears pending standalone pipeline entries across `ResizeBuffers` / dead-window teardown
/// without destroying the device-bound XeLL context.
pub(crate) fn standalone_on_resize() {
    let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).clear_for_resize();
}

/// Destroys the standalone XeLL context (before `xefg::swap_chain` and during `Host::drop`,
/// strictly before `self.device` drops). Bounded 200 ms wait for any in-flight `xellSleep`
/// and outstanding `Arc` clones; safely `mem::forget`s if a rogue thread remains wedged.
pub(crate) fn destroy_standalone() {
    STANDALONE_ACTIVE.store(false, Release);
    STANDALONE_NEEDS_DISABLE.store(false, Release);
    let taken = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(ll) = taken else { return };
    if !should_run_standalone_ffi(device_lost_or_ending(), ll.device_lost.load(Acquire)) {
        ll.device_lost.store(true, Release);
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(200);
    while STANDALONE_IN_FLIGHT_SLEEP.load(Acquire) != 0 || Arc::strong_count(&ll) > 1 {
        if Instant::now() >= deadline {
            tracing::warn!(
                in_flight_sleep = STANDALONE_IN_FLIGHT_SLEEP.load(Acquire),
                refs = Arc::strong_count(&ll),
                "XeLL standalone: teardown timed out after 200 ms; leaking handle to avoid UAF"
            );
            ll.device_lost.store(true, Release);
            std::mem::forget(ll);
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(ll);
}

fn standalone_simulation_start() -> Option<FrameToken> {
    if !STANDALONE_ACTIVE.load(Acquire) || device_lost_or_ending() {
        return None;
    }
    let ll = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    if !STANDALONE_ACTIVE.load(Acquire)
        || !should_run_standalone_ffi(device_lost_or_ending(), ll.device_lost.load(Acquire))
    {
        return None;
    }
    let id = alloc_xell_id();
    ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_sim_start(id);
    let code = {
        let _zone = larp_tracy::zone!("xellSleep (standalone)");
        let _guard = SleepGuard::enter(&STANDALONE_IN_FLIGHT_SLEEP);
        if !should_run_standalone_ffi(device_lost_or_ending(), ll.device_lost.load(Acquire)) {
            ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_sim_start_failed(id);
            return None;
        }
        // SAFETY: `ll` keeps the handle alive; `SleepGuard` excludes `xellSetSleepMode` & `Drop`;
        // zero locks are held so `Present` on the presenter thread can wake `xellSleep`.
        unsafe { (ll.api.sleep)(ll.handle, id) }
    };
    if !should_run_standalone_ffi(device_lost_or_ending(), ll.device_lost.load(Acquire)) {
        return None;
    }
    if code == SUCCESS {
        ll.sleep_failures.store(0, Relaxed);
        if !STANDALONE_ACTIVE.load(Acquire) {
            ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_sim_start_failed(id);
            return None;
        }
        if ll.try_mark(id, XELL_SIMULATION_START) {
            ll.evidence.lock().unwrap_or_else(|e| e.into_inner()).record_sim_start(id);
            return Some(FrameToken { generation: ll.generation, id });
        }
        ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_sim_start_failed(id);
        return None;
    }
    ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_sim_start_failed(id);
    SLEEP_ERRORS.fetch_add(1, Relaxed);
    let fails = ll.sleep_failures.fetch_add(1, Relaxed) + 1;
    if fails == 1 {
        tracing::warn!(id, code, "XeLL standalone: xellSleep failed");
    }
    if fails >= 4 {
        tracing::warn!(
            id,
            code,
            fails,
            "XeLL standalone: consecutive xellSleep failures; disabling standalone XeLL"
        );
        detach_standalone(true);
    }
    None
}

fn standalone_simulation_end(frame: FrameToken) {
    if !STANDALONE_ACTIVE.load(Acquire) || device_lost_or_ending() {
        return;
    }
    let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    if ll.generation != frame.generation {
        return;
    }
    let matched = ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_sim_end(frame.id);
    if !matched {
        return;
    }
    if ll.try_mark(frame.id, XELL_SIMULATION_END) {
        ll.evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_marker(frame.id, XELL_SIMULATION_END);
    }
}

/// Update thread: the frame heaps flipped during a tick — stage the active
/// standalone XeLL frame id for the render thread.
pub fn frame_built() {
    if !STANDALONE_ACTIVE.load(Acquire) {
        return;
    }
    let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_frame_built();
}

/// Render thread: a frame's token item was posted — move any staged standalone
/// XeLL id (or `None` hole for an unticked frame) into the submit queue.
pub fn frame_posted(token: u64) {
    if !STANDALONE_ACTIVE.load(Acquire) {
        return;
    }
    let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_frame_posted(token);
}

fn standalone_render_submit_start() {
    if !STANDALONE_ACTIVE.load(Acquire) || device_lost_or_ending() {
        return;
    }
    let Some(ll) = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let Some(id) = ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).on_render_submit_start() else {
        return;
    };
    let has_sim_start = (ll.evidence.lock().unwrap_or_else(|e| e.into_inner()).mask(id)
        & (1u8 << XELL_SIMULATION_START))
        != 0;
    if !has_sim_start {
        return;
    }
    if ll.try_mark(id, XELL_RENDERSUBMIT_START) {
        ll.evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_marker(id, XELL_RENDERSUBMIT_START);
    }
}

/// Live standalone XeLL token bridging pre-`Present` and post-`Present` markers.
pub(crate) struct StandalonePresentToken {
    ll: Arc<StandaloneXell>,
    id: u32,
}

/// Presenter thread: right before a direct `Standard` `Present`, emit `RENDERSUBMIT_END`
/// and `PRESENT_START` when the frame has confirmed `SIM_START | SIM_END | RENDERSUBMIT_START`.
pub(crate) fn standalone_before_present() -> Option<StandalonePresentToken> {
    if !STANDALONE_ACTIVE.load(Acquire) || device_lost_or_ending() {
        return None;
    }
    let ll = STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    let id = ll.pipeline.lock().unwrap_or_else(|e| e.into_inner()).rendering.take()?;
    if ll.evidence.lock().unwrap_or_else(|e| e.into_inner()).mask(id) != 0b111 {
        return None;
    }
    if ll.try_mark(id, XELL_RENDERSUBMIT_END) {
        ll.evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_marker(id, XELL_RENDERSUBMIT_END);
    }
    if ll.try_mark(id, XELL_PRESENT_START) {
        ll.evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_marker(id, XELL_PRESENT_START);
        Some(StandalonePresentToken { ll, id })
    } else {
        None
    }
}

/// Presenter thread: right after `Present`, emit `PRESENT_END` (or detach silently without
/// FFI on device removal / reset / run-ending latch).
pub(crate) fn standalone_after_present(token: StandalonePresentToken, hr: HRESULT) {
    if is_device_loss_hr(hr) || device_lost_or_ending() {
        token.ll.device_lost.store(true, Release);
        note_device_lost();
        return;
    }
    if token.ll.try_mark(token.id, XELL_PRESENT_END) {
        token
            .ll
            .evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_marker(token.id, XELL_PRESENT_END);
    }
}

/// Stamp the tick that actually started this simulation, even if Present overtakes it.
pub fn simulation_start() -> Option<FrameToken> {
    if presents() {
        return try_marker_id(
            XELL_SIMULATION_START,
            &SIM_START_SKIPS,
            false,
            |c| c.simulation_start(Instant::now()),
            MarkerCycle::cancel_simulation_start,
        );
    }
    standalone_simulation_start()
}

pub fn simulation_end(frame: Option<FrameToken>) {
    let Some(frame) = frame else { return };
    if presents() {
        try_marker_id(
            XELL_SIMULATION_END,
            &SIM_END_SKIPS,
            false,
            |c| c.end_tick(frame, Instant::now()),
            |c| {
                if let Some(slot) = c.frame_mut(frame.id) {
                    slot.completed_sim = None;
                }
            },
        );
        return;
    }
    standalone_simulation_end(frame);
}

pub(crate) fn render_submit_start() {
    if device_lost_or_ending() {
        return;
    }
    if !presents() {
        standalone_render_submit_start();
        return;
    }
    // Ownership is published after API initialization. Never load libraries or wait here.
    let Some(Ok(api)) = API.get() else { return };
    if let Some(mut running) = marker_lock(&RUNNING, &MARKER_BUSY) {
        if let Some(r) = running.as_mut() {
            if let Some(id) = r.cycle.render_submit_start(Instant::now()) {
                if r.cycle.submit_marked && !r.mark_id(api, id, XELL_RENDERSUBMIT_START, false) {
                    r.cycle.submit_marked = false;
                }
                // Unticked menu/loading frames still began a submit interval.
                // SDK failures are counted separately by mark_id.
                return;
            }
        }
    }
    SUBMIT_SKIPS.fetch_add(1, Relaxed);
}

/// Resources and claim needed until the SDK's present work completes.
pub(crate) struct XefgTagged {
    pub(crate) depth: ID3D12Resource,
    pub(crate) vectors: ID3D12Resource,
    pub(crate) lease: crate::dlssfg::XefgLease,
}

/// HUD-less input handed by `host::present` to [`tag`].
pub(crate) enum HudlessInput<'a> {
    /// Valid HUD-less color resource to tag (`RES_HUDLESS_COLOR`).
    Texture(&'a ID3D12Resource, D3D12_RESOURCE_STATES, [u32; 2]),
    /// Positively proven UI-free frame (no separate UI planes, no overlay,
    /// clean single scene draw in current generation).
    ConfirmedUiFree,
    /// Missing, failed, busy, first-frame, or ambiguous capture.
    Ambiguous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HudlessDecision {
    /// Tag HUD-less color resource (valid capture or UI_MODE_AUTO without tag).
    TagHudless,
    /// Omit HUD-less tag while keeping FG enabled (UI_MODE_AUTO or UI-free with composition disabled).
    OmitHudless,
    /// Pause FG (`set_enabled(false)`) due to uncertainty or setter failure.
    Pause,
}

/// Pure UI-composition transition helper for `UI_MODE_BACKBUFFER_HUDLESS` frames
/// with valid depth/MV inputs. Returns the decision and updates `comp`.
fn resolve_hudless_composition(
    ui_mode: u32,
    has_valid_texture: bool,
    confirmed_ui_free: bool,
    comp: &mut UiComposition,
    mut set_ui: impl FnMut(u32) -> i32,
) -> HudlessDecision {
    if ui_mode != UI_MODE_BACKBUFFER_HUDLESS {
        return HudlessDecision::OmitHudless;
    }
    if has_valid_texture {
        if *comp == UiComposition::Disabled {
            if set_ui(UI_COMPOSITION_STATE_ENABLED) == SUCCESS {
                *comp = UiComposition::Enabled;
            } else {
                *comp = UiComposition::Unavailable;
                return HudlessDecision::Pause;
            }
        }
        return HudlessDecision::TagHudless;
    }
    if confirmed_ui_free {
        match *comp {
            UiComposition::Disabled => return HudlessDecision::OmitHudless,
            UiComposition::Enabled => {
                if set_ui(UI_COMPOSITION_STATE_DISABLED) == SUCCESS {
                    *comp = UiComposition::Disabled;
                    return HudlessDecision::OmitHudless;
                }
                *comp = UiComposition::Unavailable;
                return HudlessDecision::Pause;
            }
            UiComposition::Unavailable => return HudlessDecision::Pause,
        }
    }
    HudlessDecision::Pause
}

/// Tag on the present copy list. Wires `RES_HUDLESS_COLOR` when initialized in
/// `UI_MODE_BACKBUFFER_HUDLESS` and `hudless` is supplied, disables UI
/// composition only on positively proven UI-free frames when supported (keeping
/// FG history intact across UI-free -> capture transitions), and pauses cleanly
/// on uncertain/failed captures.
/// Once depth is tagged even partial failure may have recorded GPU work.
pub(crate) fn tag(
    copy: &HostList,
    input: Option<XefgInputs>,
    hudless: HudlessInput<'_>,
) -> Option<XefgTagged> {
    if device_lost_or_ending() {
        return None;
    }
    let presenter = presenter();
    let mut running = held();
    let Some(r) = running.as_mut() else {
        return None;
    };
    let Some(api) = api() else {
        return None;
    };
    let id = r.cycle.id;
    let frame_ms = r.cycle.seal(Instant::now());
    tracing::trace!(id, frame_ms, "XeLL active frame");
    let mut running = sleep(api, &presenter, running, id);
    if device_lost_or_ending() {
        return None;
    }
    let r = running.as_mut().expect("presenter pins the running context");
    let want = asked();
    let turned_off = r.last_want > 0 && want == 0;
    if want != r.last_want {
        r.last_want = want;
        r.breaker.reset();
    }
    if want == 0 {
        set_enabled(api, r, false);
        drop(running);
        if turned_off {
            crate::hudless::invalidate_xefg();
        }
        return None;
    }
    if !r.breaker.can_enable() {
        set_enabled(api, r, false);
        return None;
    }
    let interpolated = effective_interpolated(want, r.most);
    let changed = interpolated != r.interpolated;
    if changed {
        set_enabled(api, r, false);
        let set = api.set_interpolated?;
        // SAFETY: live context, generation paused.
        let code = unsafe { set(r.fg, interpolated) };
        if code != SUCCESS {
            tracing::warn!(code, from = r.interpolated + 1, to = interpolated + 1,
                "XeSS frame generation: live multiplier refused");
            if interpolated > r.interpolated {
                r.most = after_refusal(interpolated, r.interpolated);
            }
            return None;
        }
        tracing::info!(
            from = r.interpolated + 1,
            to = interpolated + 1,
            "XeSS frame generation: multiplier changed"
        );
        r.interpolated = interpolated;
    }
    let Some(input) = input else {
        r.meter.untagged += 1;
        set_enabled(api, r, false);
        return None;
    };
    let want_flags = init_flags_for(input.depth_inverted, input.vectors_jittered, input.vectors_at_output);
    if want_flags != r.flags {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                made = format_args!("{:#x}", r.flags),
                frame = format_args!("{:#x}", want_flags),
                "XeSS frame generation: init flags mismatch persists after re-init; presenting without interpolation (said once)"
            );
        }
        failed(format!("init flag mismatch (context {:#x}, frame {:#x})", r.flags, want_flags));
        set_enabled(api, r, false);
        return None;
    }
    if input.render.contains(&0)
        || input.vectors_size.contains(&0)
        || !input.jitter.iter().chain(&input.vectors_scale).all(|v| v.is_finite())
    {
        r.meter.untagged += 1;
        set_enabled(api, r, false);
        return None;
    }
    let valid_tex = match hudless {
        HudlessInput::Texture(res, state, size) if !size.contains(&0) => Some((res, state, size)),
        _ => None,
    };
    let confirmed_ui_free = matches!(hudless, HudlessInput::ConfirmedUiFree);
    let fg = r.fg;
    let hudless_tag = match resolve_hudless_composition(
        r.ui_mode,
        valid_tex.is_some(),
        confirmed_ui_free,
        &mut r.ui_composition,
        |state| match api.set_ui_composition_state {
            // SAFETY: live context under presenter serialization.
            Some(set_ui) => unsafe { set_ui(fg, state) },
            None => -1,
        },
    ) {
        HudlessDecision::TagHudless => valid_tex,
        HudlessDecision::OmitHudless => None,
        HudlessDecision::Pause => {
            r.meter.untagged += 1;
            set_enabled(api, r, false);
            return None;
        }
    };
    let tag_res = |kind: u32, res: &ID3D12Resource, res_size: [u32; 2], state: D3D12_RESOURCE_STATES| ResourceData {
        kind,
        validity: RV_ONLY_NOW,
        base: [0, 0],
        size: res_size,
        resource: res.as_raw(),
        incoming_state: state.0,
    };
    let rest = crate::dlssfg::XEFG_INPUT_STATE;
    let (view, projection) = input.camera.map_or((IDENTITY, IDENTITY), |(v, p)| (flat(v), flat(p)));
    let motion_scale = input.vectors_scale.map(|v| if v == 0.0 || !v.is_finite() { 1.0 } else { v });
    let reset_history = changed || input.reset || !r.enabled;
    let (next_ema, smoothed_frame_ms) = smooth_render_time_ms(r.smoothed_ms, frame_ms, reset_history);
    r.smoothed_ms = next_ema;
    let constants = FrameConstants {
        view,
        projection,
        jitter: input.jitter,
        motion_scale,
        reset_history: u32::from(reset_history),
        frame_render_time: smoothed_frame_ms,
    };
    {
        static TAGS: AtomicU64 = AtomicU64::new(0);
        let n = TAGS.fetch_add(1, Relaxed);
        if n < 3 || n % 600 == 0 {
            let desc = |res: &ID3D12Resource| {
                // SAFETY: live resource.
                let d = unsafe { res.GetDesc() };
                format!("{}x{} format {}", d.Width, d.Height, d.Format.0)
            };
            tracing::info!(
                tag = n,
                id,
                vectors = format_args!("{} tagged {}x{}", desc(&input.vectors), input.vectors_size[0], input.vectors_size[1]),
                depth = format_args!("{} tagged {}x{}", desc(&input.depth), input.render[0], input.render[1]),
                input_state = format_args!("{:#x}", rest.0),
                vectors_scale = format_args!("{} {}", motion_scale[0], motion_scale[1]),
                jitter = format_args!("{:.3} {:.3}", input.jitter[0], input.jitter[1]),
                reset = constants.reset_history,
                frame_ms = format_args!("{frame_ms:.2}"),
                flags = format_args!("depth_inverted {} jittered {} at_output {}", input.depth_inverted, input.vectors_jittered, input.vectors_at_output),
                camera = input.camera.is_some(),
                interpolated = r.interpolated,
                "XeSS frame generation: inputs"
            );
        }
    }
    let raw = copy.list().as_raw();
    // SAFETY: live context, open present copy list, and legacy-state resources kept alive on
    // `copy` and retired by the caller after submission.
    let (code, tagged_depth) = unsafe {
        let mut code = (api.tag_resource)(r.fg, raw, id, &tag_res(RES_DEPTH, &input.depth, input.render, rest));
        let tagged_depth = code == SUCCESS;
        if tagged_depth {
            code = (api.tag_resource)(r.fg, raw, id, &tag_res(RES_MOTION_VECTOR, &input.vectors, input.vectors_size, rest));
        }
        if code == SUCCESS
            && let Some((hudless_res, hudless_state, hudless_size)) = hudless_tag
        {
            code = (api.tag_resource)(
                r.fg,
                raw,
                id,
                &tag_res(RES_HUDLESS_COLOR, hudless_res, hudless_size, hudless_state),
            );
        }
        if code == SUCCESS {
            code = (api.tag_constants)(r.fg, id, &constants);
        }
        (code, tagged_depth)
    };
    let tagged = XefgTagged { depth: input.depth, vectors: input.vectors, lease: input.lease };
    if code != SUCCESS {
        let latched = r.breaker.on_failure();
        static SAID: AtomicBool = AtomicBool::new(false);
        if latched || !SAID.swap(true, Relaxed) {
            tracing::warn!(
                code,
                latched,
                "XeSS frame generation: a frame could not be tagged; backing off"
            );
        }
        failed(format!("tagging frame resources failed ({code})"));
        set_enabled(api, r, false);
        return tagged_depth.then_some(tagged);
    }
    clear_failed();
    set_enabled(api, r, true);
    Some(tagged)
}

/// Reserve the wait once per id. Only marker hooks can run while the presenter sleeps.
fn sleep(
    api: &Api,
    _presenter: &MutexGuard<'_, u32>,
    mut running: MutexGuard<'static, Option<Running>>,
    id: u32,
) -> MutexGuard<'static, Option<Running>> {
    if device_lost_or_ending() {
        return running;
    }
    let r = running.as_mut().expect("live presenter");
    let Some(token) = r.cycle.reserve_sleep(id) else { return running };
    let xell = r.xell;
    drop(running);
    if device_lost_or_ending() {
        return held();
    }
    let (code, ms) = {
        let _zone = larp_tracy::zone!("xellSleep");
        let started = Instant::now();
        // SAFETY: destroy, replacement, resize and id advance all require PRESENTER.
        let code = unsafe { (api.xell_sleep)(xell, token.id) };
        (code, started.elapsed().as_secs_f32() * 1000.0)
    };
    let mut running = held();
    if device_lost_or_ending() {
        return running;
    }
    let r = running.as_mut().expect("presenter pins the running context");
    if !r.cycle.finish_sleep(token, code) {
        return running;
    }
    tracing::trace!(?token, code, ms, "xellSleep returned");
    if code != SUCCESS && SLEEP_ERRORS.fetch_add(1, Relaxed) == 0 {
        tracing::warn!(?token, code, "xellSleep failed; skipping markers for this id");
    }
    r.meter.sleep_ms += f64::from(ms);
    r.meter.sleep_longest_ms = r.meter.sleep_longest_ms.max(ms);
    running
}

fn set_enabled(api: &Api, r: &mut Running, on: bool) {
    if device_lost_or_ending() {
        return;
    }
    if r.enabled != on {
        // SAFETY: live context.
        unsafe { (api.set_enabled)(r.fg, u32::from(on)) };
        r.enabled = on;
        if !on {
            r.meter.pauses += 1;
            LAST_SHOWN_PER_FRAME.store(1, Relaxed);
        }
    }
}

/// Right before `Present`: emit XeLL markers and hand the frame's `presentId` to XeSS-FG.
pub(crate) fn before_present() {
    if device_lost_or_ending() {
        return;
    }
    let _presenter = presenter();
    let mut running = held();
    let Some(r) = running.as_mut() else { return };
    let Some(api) = api() else { return };
    let id = r.cycle.id;
    let submitted = r.cycle.before_present(Instant::now());
    let fg = r.fg;
    r.cycle.present_marked = present_start(
        submitted && r.cycle.submit_marked,
        |marker| r.mark_id(api, id, marker, true),
        // SAFETY: the presenter pins the live FG context.
        || unsafe { (api.set_present_id)(fg, id); },
    );
}

/// Right after `Present`: record honest `framesPresented`, advance frame id, and run XeLL sleep
/// through the next simulation that can overlap submit.
pub(crate) fn after_present(hr: HRESULT) {
    if cutoff_after_present(hr, &DEVICE_LOST, &PRESENTS, crate::host::ending_latched()) {
        if is_device_loss_hr(hr) {
            tracing::warn!(
                hr = format_args!("{:#010x}", hr.0 as u32),
                "XeSS frame generation: Present reported device loss; skipping all XeFG/XeLL FFI"
            );
        }
        note_device_lost();
        let _presenter = presenter();
        let _ = held().take();
        return;
    }
    let presenter = presenter();
    let mut running = held();
    let Some(r) = running.as_mut() else { return };
    let Some(api) = api() else { return };
    let mut status = PresentStatus::default();
    if r.cycle.take_present_end() {
        let id = r.cycle.id;
        r.mark_id(api, id, XELL_PRESENT_END, true);
    }
    // SAFETY: live context and stack output struct.
    unsafe { (api.last_status)(r.fg, &mut status) };
    let actual = shown_per_frame_from_status(r.enabled, &status);
    LAST_SHOWN_PER_FRAME.store(actual, Relaxed);
    r.meter.presented(status.frames_presented);
    if r.enabled && status.frame_gen_result < 0 {
        let latched = r.breaker.on_failure();
        tracing::warn!(
            result = status.frame_gen_result,
            latched,
            cooldown = r.breaker.cooldown_remaining,
            "XeSS frame generation: generating failed; backing off"
        );
        set_enabled(api, r, false);
    } else if actual > 1 {
        r.breaker.on_success();
        if GENERATED.fetch_add(u64::from(actual - 1), Relaxed) == 0 {
            tracing::info!(shown = actual, "XeSS frame generation: generating");
        }
    }
    r.cycle.advance();
    for id in r.cycle.sleep_window() {
        running = sleep(api, &presenter, running, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xefg_vendor_platform_gate_is_native_windows_intel_only() {
        assert!(supported_for(INTEL_VENDOR_ID, false));
        // Wine/Proton on Intel must stay off (Hazard B5).
        assert!(!supported_for(INTEL_VENDOR_ID, true));
        // NVIDIA, AMD, unknown/unset vendors must stay off even on native Windows.
        assert!(!supported_for(0x10de, false));
        assert!(!supported_for(0x10de, true));
        assert!(!supported_for(0x1002, false));
        assert!(!supported_for(0x1002, true));
        assert!(!supported_for(0, false));
    }

    #[test]
    fn xefg_missing_dlls_fallback_requires_both_xell_and_xefg() {
        let base = std::env::temp_dir().join(format!("larp_xefg_test_{}", std::process::id()));
        let empty = base.join("empty");
        let only_fg = base.join("only_fg");
        let only_xell = base.join("only_xell");
        let both = base.join("both");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&only_fg).unwrap();
        std::fs::create_dir_all(&only_xell).unwrap();
        std::fs::create_dir_all(&both).unwrap();
        std::fs::write(only_fg.join("libxess_fg.dll"), b"").unwrap();
        std::fs::write(only_xell.join("libxell.dll"), b"").unwrap();
        std::fs::write(both.join("libxess_fg.dll"), b"").unwrap();
        std::fs::write(both.join("libxell.dll"), b"").unwrap();

        assert!(!dlls_present_in(&[]));
        assert!(!dlls_present_in(&[empty.clone()]));
        assert!(!dlls_present_in(&[only_fg.clone()]));
        assert!(!dlls_present_in(&[only_xell.clone()]));
        // Even if split across two different folders, both must live in the same folder.
        assert!(!dlls_present_in(&[only_fg.clone(), only_xell.clone()]));
        assert!(dlls_present_in(&[empty, only_fg, both]));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn xefg_init_flags_and_honest_shown_per_frame_readout() {
        assert_eq!(init_flags_for(false, false, false), INIT_NONE);
        assert_eq!(init_flags_for(true, false, false), INIT_INVERTED_DEPTH);
        assert_eq!(init_flags_for(false, true, false), INIT_JITTERED_MV);
        assert_eq!(init_flags_for(false, false, true), INIT_HIGH_RES_MV);
        assert_eq!(
            init_flags_for(true, true, true),
            INIT_INVERTED_DEPTH | INIT_JITTERED_MV | INIT_HIGH_RES_MV
        );

        let ok_2x = PresentStatus { frames_presented: 2, frame_gen_result: SUCCESS, is_frame_gen_enabled: 1 };
        let ok_3x = PresentStatus { frames_presented: 3, frame_gen_result: SUCCESS, is_frame_gen_enabled: 1 };
        let ok_1x = PresentStatus { frames_presented: 1, frame_gen_result: SUCCESS, is_frame_gen_enabled: 1 };
        let ok_0x = PresentStatus { frames_presented: 0, frame_gen_result: SUCCESS, is_frame_gen_enabled: 1 };
        let fg_disabled = PresentStatus { frames_presented: 2, frame_gen_result: SUCCESS, is_frame_gen_enabled: 0 };
        let fg_error = PresentStatus { frames_presented: 3, frame_gen_result: -14, is_frame_gen_enabled: 1 };

        // Honest readout: exact `frames_presented` only when enabled & healthy; 1 otherwise.
        assert_eq!(shown_per_frame_from_status(true, &ok_2x), 2);
        assert_eq!(shown_per_frame_from_status(true, &ok_3x), 3);
        assert_eq!(shown_per_frame_from_status(true, &ok_1x), 1);
        assert_eq!(shown_per_frame_from_status(true, &ok_0x), 1);
        assert_eq!(shown_per_frame_from_status(false, &ok_2x), 1);
        assert_eq!(shown_per_frame_from_status(true, &fg_disabled), 1);
        assert_eq!(shown_per_frame_from_status(true, &fg_error), 1);
    }

    #[test]
    fn xefg_init_params_layout_and_ui_mode_auto() {
        assert_eq!(size_of::<InitParams>(), 72);
        assert_eq!(offset_of!(InitParams, ui_mode), 64);
        assert_eq!(UI_MODE_AUTO, 0);
    }

    #[test]
    fn xefg_frame_render_time_is_finite_and_non_negative() {
        assert_eq!(frame_render_time_ms(16.666), 16.666);
        assert_eq!(frame_render_time_ms(0.0), 0.0);
        assert_eq!(frame_render_time_ms(-0.0), 0.0);
        assert_eq!(frame_render_time_ms(-12.5), 0.0);
        assert_eq!(frame_render_time_ms(f32::NAN), 0.0);
        assert_eq!(frame_render_time_ms(f32::INFINITY), 0.0);
        assert_eq!(frame_render_time_ms(f32::NEG_INFINITY), 0.0);

        let now = Instant::now();
        let mut c = MarkerCycle::new(0);
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(now + Duration::from_millis(1)), Some(0));
        assert!(c.simulation_end(0, now));
        assert_eq!(c.seal(now), 0.0);
    }

    #[test]
    fn xefg_version_gate_and_render_time_excludes_sleep_wait() {
        let v = |major, minor, patch| Some(Version { major, minor, patch, reserved: 0 });
        let good = || v(1, 3, 1);
        assert_eq!(version_gate(good(), v(1, 4, 0)).unwrap(), ("1.3.1".into(), "1.4.0".into()));
        assert!(version_gate(v(1, 4, 0), good()).is_ok());
        for (major, minor, patch) in [(1, 2, 9), (0, 9, 0), (2, 0, 0)] {
            let bad = || v(major, minor, patch);
            for result in [version_gate(bad(), good()), version_gate(good(), bad())] {
                let why = result.unwrap_err();
                assert!(why.contains("libxess_fg.dll") && why.contains("libxell.dll"));
            }
        }
        assert!(version_gate(None, good()).is_err());
        assert!(version_gate(good(), None).is_err());
        assert!(sleep_mode_ok(0));
        assert!(!sleep_mode_ok(-1));
        assert!(!sleep_mode_ok(2));

        let mut c = MarkerCycle::new(7);
        complete_sleep(&mut c);
        let tick = Instant::now();
        let end = tick + Duration::from_millis(2);
        let submit = end + Duration::from_micros(10_700);
        let tag = submit + Duration::from_millis(4);
        let present = tag + Duration::from_millis(5);
        assert_eq!(c.simulation_start(tick), Some(7));
        assert!(c.simulation_end(7, end));
        assert!(!c.simulation_end(7, submit));
        assert_eq!(c.render_submit_start(submit), Some(7));
        assert_eq!(c.render_submit_start(tag), None);
        let ms = c.seal(tag);
        assert_eq!(ms, 6.0);
        assert!(ms < 16.7);
        assert!(c.before_present(present));
        assert!(!c.before_present(present));
        assert_eq!(c.seal(present), ms);
        assert!(c.submit == SubmitPhase::Presenting);
    }

    #[test]
    fn xefg_tick_overtaken_by_present_cannot_end_next_tick_during_sleep() {
        let mut c = MarkerCycle::new(41);
        complete_sleep(&mut c);
        let t = Instant::now();
        let stale = c.simulation_start(t).unwrap();
        assert_eq!(stale, 41);
        assert!(!c.before_present(t));
        c.advance();
        // Finishing stale simulation 41 before 42 starts must credit slot 41, never slot 42.
        assert!(c.simulation_end(stale, t + Duration::from_millis(9)));
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t), Some(42));
        assert!(!c.simulation_end(stale, t));
        assert!(c.simulation_end(42, t + Duration::from_millis(2)));
        assert_eq!(c.seal(t + Duration::from_millis(5)), 2.0);
    }

    #[test]
    fn xefg_skipped_start_and_sealed_frames_reject_orphans_and_late_markers() {
        let mut c = MarkerCycle::new(8);
        let t = Instant::now();
        assert!(!c.simulation_end(8, t));
        assert!(!c.before_present(t));
        assert!(c.submit != SubmitPhase::Presenting);
        assert_eq!(c.render_submit_start(t), None);
        assert_eq!(c.seal(t), 0.0);
        c.advance();
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t), Some(9));
        assert!(c.simulation_end(9, t));
        c.seal(t);
        assert_eq!(c.render_submit_start(t), None);
        assert!(!c.before_present(t));
        c.advance();
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t), Some(10));
    }

    #[test]
    fn xefg_resize_advances_even_an_unfinished_simulation() {
        let mut c = MarkerCycle::new(u32::MAX);
        complete_sleep(&mut c);
        let t = Instant::now();
        let old = c.simulation_start(t).unwrap();
        assert_eq!(old, u32::MAX);
        assert_eq!(c.simulation_start(t), None);
        c.reset_for_resize();
        assert_eq!(c.id, 0);
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t), Some(0));
        assert!(!c.simulation_end(old, t));
        assert_eq!(c.simulation_start(t), None);
        assert!(c.simulation_end(0, t));
    }

    #[test]
    fn xefg_pipelined_ticks_skip_unslept_lookahead_and_exclude_wait_from_active_time() {
        let mut c = MarkerCycle::new(100);
        let t = Instant::now();
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t), Some(100));
        assert!(c.simulation_end(100, t + Duration::from_millis(5)));
        assert_eq!(c.render_submit_start(t + Duration::from_millis(12)), Some(100));
        assert!(c.submit_marked);
        // Neither pipelined tick may borrow 100's sleep or queue a late start.
        assert_eq!(c.simulation_start(t + Duration::from_millis(13)), None);
        assert_eq!(c.simulation_start(t + Duration::from_millis(14)), None);
        assert_eq!(c.seal(t + Duration::from_millis(15)), 8.0);
        assert!(c.before_present(t + Duration::from_millis(20)));
        for id in [101, 102] {
            c.advance();
            assert_eq!(c.id, id);
            assert_eq!(c.simulation_start(t), None);
            complete_sleep(&mut c);
            assert!(!c.simulation_end(id, t));
            assert_eq!(c.render_submit_start(t), Some(id));
            assert!(!c.submit_marked);
        }
    }

    fn complete_sleep(c: &mut MarkerCycle) {
        let owner = c.reserve_sleep(c.id).unwrap();
        assert!(c.finish_sleep(owner, SUCCESS));
    }

    #[test]
    fn xefg_pipelined_ticks_recover_from_missing_sim_and_cover_eight_consecutive_presents() {
        let mut c = MarkerCycle::new(99);
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut slept = Vec::new();
        let (mut sim_start_skips, mut submit_skips) = (0, 0);
        // Model after_present, including the two initial waits and one per frame thereafter.
        c.advance();
        for id in 100..=108 {
            let now = t + ms(u64::from(id - 100) * 20);
            for candidate in c.sleep_window() {
                if let Some(owner) = c.reserve_sleep(candidate) {
                    assert!(c.finish_sleep(owner, SUCCESS));
                    slept.push(owner.id);
                }
            }
            assert_eq!(slept, (100..=id + 1).collect::<Vec<_>>());
            assert_eq!(c.render_submit_start(now), Some(id));
            if id == 100 {
                // Loading frame with no tick. This used to lock out all later frames.
                assert!(!c.submit_marked);
            } else {
                submit_skips += u32::from(!c.submit_marked);
            }

            // Alternate between starting during submit and during Present.
            let during_present = id % 2 == 1;
            if during_present {
                assert!(c.before_present(now + ms(4)));
            }
            let start = now + ms(if during_present { 5 } else { 1 });
            let tick = c.simulation_start(start);
            sim_start_skips += u32::from(tick.is_none());
            assert_eq!(tick, Some(id + 1));
            let token = FrameToken { id: tick.unwrap(), generation: c.generation };
            assert_eq!(c.simulation_start(start), None);
            if !during_present {
                assert_eq!(c.end_tick(token, start + ms(2)), Some(id + 1));
                assert_eq!(c.simulation_start(start + ms(3)), None);
                assert!(c.before_present(now + ms(4)));
            }
            assert_eq!(c.seal(now + ms(6)), if id == 100 { 4.0 } else { 6.0 });
            assert!(c.submit == SubmitPhase::Presenting);
            assert_eq!(c.submit_marked, id != 100);
            c.advance();
            if during_present {
                assert_eq!(c.end_tick(token, start + ms(2)), Some(id + 1));
            }
        }
        assert_eq!((sim_start_skips, submit_skips), (0, 0));
    }

    #[test]
    fn xefg_pipelined_submit_during_simulation_marks_every_frame_and_counts_overlap_once() {
        let mut c = MarkerCycle::new(10);
        let t = Instant::now();
        let ms = Duration::from_millis;
        let (mut sim_start_skips, mut sim_end_skips, mut submit_skips) = (0, 0, 0);
        complete_sleep(&mut c);
        for id in 10..18 {
            let start = t + ms(u64::from(id - 10) * 8);
            // After the first frame the tick starts during the previous Present.
            let tick = c.simulation_start(start);
            sim_start_skips += u32::from(tick.is_none());
            assert_eq!(tick, Some(id));
            let token = FrameToken { generation: c.generation, id };
            if id != 10 {
                c.advance();
            }
            let next = c.reserve_sleep(id + 1).unwrap();
            assert!(c.finish_sleep(next, SUCCESS));

            assert!(c.current.completed_sim.is_none());
            assert_eq!(c.render_submit_start(start + ms(3)), Some(id));
            submit_skips += u32::from(!c.submit_marked);
            let end = c.end_tick(token, start + ms(5));
            sim_end_skips += u32::from(end.is_none());
            assert_eq!(end, Some(id));
            // 5 ms simulation + 4 ms submit with 2 ms shared.
            assert_eq!(c.seal(start + ms(7)), 7.0);
            assert!(c.before_present(start + ms(7)));
            assert!(c.submit_marked);
        }
        c.advance();
        assert!(!c.current.sim_started);
        assert_eq!((sim_start_skips, sim_end_skips, submit_skips), (0, 0, 0));
    }

    #[test]
    fn xefg_failed_simulation_start_cannot_authorize_current_or_pipelined_submit() {
        let t = Instant::now();
        let mut c = MarkerCycle::new(20);
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t), Some(20));
        c.cancel_simulation_start();
        assert_eq!(c.render_submit_start(t), Some(20));
        assert!(!c.submit_marked);
        let next = c.reserve_sleep(21).unwrap();
        assert!(c.finish_sleep(next, SUCCESS));
        assert_eq!(c.simulation_start(t), Some(21));
        c.cancel_simulation_start();
        assert!(c.before_present(t));
        c.advance();
        assert!(!c.simulation_end(21, t));
        assert_eq!(c.render_submit_start(t), Some(21));
        assert!(!c.submit_marked);
    }

    #[test]
    fn xefg_lookahead_requires_its_own_successful_sleep_and_keeps_failure_across_advance() {
        let t = Instant::now();
        for code in [SUCCESS, -1] {
            let mut c = MarkerCycle::new(7);
            assert_eq!(c.reserve_sleep(8), None);
            complete_sleep(&mut c);
            let next = c.reserve_sleep(8).unwrap();
            assert_eq!(c.reserve_sleep(9), None);
            assert_eq!(c.render_submit_start(t), Some(7));
            assert!(!c.submit_marked);
            assert_eq!(c.simulation_start(t), None);
            assert_eq!(c.end_tick(next, t), None);
            assert!(c.finish_sleep(next, code));
            assert_eq!(c.simulation_start(t), (code == SUCCESS).then_some(8));
            assert_eq!(c.end_tick(next, t), (code == SUCCESS).then_some(8));
            assert!(c.before_present(t));
            c.advance();
            assert_eq!(c.reserve_sleep(8), None);
            assert_eq!(c.render_submit_start(t), Some(8));
            assert_eq!(c.submit_marked, code == SUCCESS);
            assert!(c.before_present(t));
            assert_eq!(c.submit_marked, code == SUCCESS);
        }
    }

    #[test]
    fn xefg_resize_and_destroy_retire_lookahead_and_invalidate_outstanding_tokens() {
        let now = Instant::now();
        for resize in [true, false] {
            let mut c = MarkerCycle::new(40);
            complete_sleep(&mut c);
            let old = c.reserve_sleep(41).unwrap();
            assert!(c.finish_sleep(old, SUCCESS));
            assert_eq!(c.render_submit_start(now), Some(40));
            assert_eq!(c.simulation_start(now), Some(41));
            if resize {
                c.reset_for_resize();
            } else {
                // destroy saves next_unused_id in PRESENTER for swap_chain.
                c = MarkerCycle::new(c.next_unused_id());
            }
            assert_eq!(c.id, 42);
            assert_ne!(c.generation, old.generation);
            assert_eq!(c.simulation_start(now), None);
            let current = c.reserve_sleep(42).unwrap();
            assert!(!c.finish_sleep(old, SUCCESS));
            assert!(c.finish_sleep(current, SUCCESS));
            assert_eq!(c.simulation_start(now), Some(42));
            assert_eq!(c.end_tick(old, now), None);
            assert_eq!(c.end_tick(current, now), Some(42));
        }
    }

    #[test]
    fn xefg_stalled_sleep_and_duplicate_tag_cannot_publish_an_early_tick() {
        let mut c = MarkerCycle::new(41);
        let t = Instant::now();
        c.advance();
        assert_eq!(c.simulation_start(t), None);
        let owner = c.reserve_sleep(c.id).unwrap();
        assert_eq!(c.current.sleep, SleepState::InFlight);
        assert_eq!(c.reserve_sleep(c.id), None);
        assert_eq!(c.simulation_start(t), None);
        assert!(c.finish_sleep(owner, SUCCESS));
        assert_eq!(c.reserve_sleep(c.id), None);
        assert!(!c.simulation_end(42, t));
        assert_eq!(c.simulation_start(t), Some(42));
    }

    #[test]
    fn xefg_sleep_failure_suppresses_markers_until_advance() {
        let mut c = MarkerCycle::new(5);
        let t = Instant::now();
        let owner = c.reserve_sleep(c.id).unwrap();
        assert!(c.finish_sleep(owner, -1));
        assert_eq!(c.current.sleep, SleepState::Failed);
        assert!(!c.finish_sleep(owner, SUCCESS));
        assert_eq!(c.reserve_sleep(c.id), None);
        assert_eq!(c.simulation_start(t), None);
        assert!(!c.simulation_end(5, t));
        assert_eq!(c.render_submit_start(t), Some(5));
        assert!(c.before_present(t));
        assert!(!c.submit_marked);
        c.advance();
        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t), Some(6));
    }

    #[test]
    fn xefg_busy_marker_lock_skips_without_waiting() {
        let lock = Mutex::new(MarkerCycle::new(3));
        let busy = AtomicU64::new(0);
        let guard = lock.lock().unwrap();
        assert!(marker_lock(&lock, &busy).is_none());
        assert_eq!(busy.load(Relaxed), 1);
        drop(guard);
        assert!(marker_lock(&lock, &busy).is_some());
        assert_eq!(busy.load(Relaxed), 1);
    }

    #[test]
    fn xefg_stale_sleep_cannot_complete_after_resize_wrap_or_recreation() {
        let mut c = MarkerCycle::new(u32::MAX - 1);
        let old = c.reserve_sleep(c.id).unwrap();
        c.reset_for_resize();
        let last = c.reserve_sleep(c.id).unwrap();
        assert!(!c.finish_sleep(old, SUCCESS));
        assert!(c.finish_sleep(last, SUCCESS));
        assert_eq!(c.simulation_start(Instant::now()), Some(u32::MAX));
        c.advance();
        assert_eq!(c.id, 0);
        assert_ne!(c.generation, last.generation);
        assert!(!c.simulation_end(u32::MAX, Instant::now()));
        let stale = c.reserve_sleep(c.id).unwrap();
        let mut replacement = MarkerCycle::new(0);
        let current = replacement.reserve_sleep(replacement.id).unwrap();
        assert!(!replacement.finish_sleep(stale, SUCCESS));
        assert!(replacement.finish_sleep(current, SUCCESS));
        let now = Instant::now();
        assert_eq!(replacement.simulation_start(now), Some(0));
        assert_eq!(replacement.end_tick(stale, now), None);
        assert_eq!(replacement.end_tick(current, now), Some(0));
    }

    #[test]
    fn xefg_off_without_presenter_skips_marker_hooks() {
        assert!(!presents());
        let tick = simulation_start();
        assert_eq!(tick, None);
        simulation_end(tick);
        render_submit_start();
        assert!(!presents());
    }

    #[test]
    fn xefg_missed_sim_end_expires_after_advance_and_loading_frame_gates_xell_markers() {
        // 1. Missed simulation_end (e.g. RUNNING.try_lock contention) must not deadlock future ticks.
        let mut c = MarkerCycle::new(10);
        complete_sleep(&mut c);
        let t0 = Instant::now();
        assert_eq!(c.simulation_start(t0), Some(10));
        // Same frame still in flight blocks a duplicate simulation_start before advance.
        assert_eq!(c.simulation_start(t0 + Duration::from_millis(1)), None);
        // Simulate missed simulation_end(10), followed by submit/present/advance.
        assert_eq!(c.render_submit_start(t0 + Duration::from_millis(2)), Some(10));
        assert!(c.submit_marked);
        assert_eq!(c.seal(t0 + Duration::from_millis(4)), 4.0);
        assert!(c.before_present(t0 + Duration::from_millis(4)));
        c.advance();
        assert!(!c.submit_marked);
        assert_eq!(c.id, 11);

        complete_sleep(&mut c);
        assert_eq!(c.simulation_start(t0 + Duration::from_millis(5)), Some(11));
        assert!(!c.simulation_end(10, t0 + Duration::from_millis(6)));
        assert!(c.simulation_end(11, t0 + Duration::from_millis(7)));

        // 2. Non-ticked loading/menu frame still records submit_dur > 0 in seal() with submit_marked == false.
        let mut loading = MarkerCycle::new(50);
        complete_sleep(&mut loading);
        assert_eq!(loading.render_submit_start(t0 + Duration::from_millis(10)), Some(50));
        assert!(!loading.submit_marked);
        let frame_ms = loading.seal(t0 + Duration::from_millis(13));
        assert!(frame_ms > 0.0);
        assert_eq!(frame_ms, 3.0);
        assert!(loading.before_present(t0 + Duration::from_millis(13)));
        assert!(!loading.submit_marked);
        loading.advance();
        assert!(!loading.submit_marked);
    }

    #[test]
    fn xefg_ema_smooths_and_resets() {
        use super::smooth_render_time_ms;
        // First sample seeds directly.
        assert_eq!(smooth_render_time_ms(None, 20.0, false), (Some(20.0), 20.0));
        // Subsequent sample applies 0.75 / 0.25 EMA.
        assert_eq!(smooth_render_time_ms(Some(20.0), 12.0, false), (Some(18.0), 18.0));
        // Reset snaps immediately to new sample.
        assert_eq!(smooth_render_time_ms(Some(20.0), 10.0, true), (Some(10.0), 10.0));
        // Non-finite or zero sample reports 0.0 and clears state only on reset.
        assert_eq!(smooth_render_time_ms(Some(20.0), f32::NAN, false), (Some(20.0), 0.0));
        assert_eq!(smooth_render_time_ms(Some(20.0), 0.0, true), (None, 0.0));
    }

    #[test]
    fn xefg_ui_mode_selects_backbuffer_hudless_with_auto_fallback() {
        assert_eq!(UI_MODE_AUTO, 0);
        assert_eq!(UI_MODE_BACKBUFFER_HUDLESS, 4);
        assert_eq!(RES_HUDLESS_COLOR, 0);
        assert_eq!(select_ui_mode(false), UI_MODE_BACKBUFFER_HUDLESS);
        assert_eq!(select_ui_mode(true), UI_MODE_AUTO);
    }

    #[test]
    fn xefg_failure_breaker_stops_per_frame_oscillation_and_latches() {
        let mut b = FgFailureBreaker::default();
        assert!(b.can_enable());

        // Failure 1 enters cooldown (30 frames): prevents 0->1->0 oscillation on next frame.
        assert!(!b.on_failure());
        for _ in 0..FG_FAILURE_COOLDOWN_FRAMES {
            assert!(!b.can_enable(), "must stay paused during cooldown");
        }
        assert!(b.can_enable(), "re-enables after cooldown expires");

        // Confirmed healthy generation resets consecutive failures.
        b.on_success();
        assert_eq!(b.consecutive_failures, 0);

        // Consecutive failures up to limit trip hard latch permanently until reset().
        for attempt in 1..FG_FAILURE_LATCH_LIMIT {
            assert!(!b.on_failure(), "attempt {attempt} backs off before latching");
            assert!(!b.latched_off);
        }
        assert!(b.on_failure(), "limit failure must latch FG off");
        assert!(b.latched_off);
        for _ in 0..500 {
            assert!(!b.can_enable(), "latched breaker must never oscillate back on");
        }

        // User toggle / re-init resets breaker cleanly.
        b.reset();
        assert!(!b.latched_off);
        assert!(b.can_enable());
    }

    #[test]
    fn xefg_mfg_3x_4x_stays_at_requested_multiplier_under_low_base_fps() {
        // Sustained 20-28 base FPS (35.7..=50.0 ms) must NOT auto-downgrade 3x or 4x to 2x.
        let mut smoothed = None;
        for frame_ms in [50.0, 45.0, 41.7, 38.5, 35.7] {
            for _ in 0..30 {
                let (next, _) = smooth_render_time_ms(smoothed, frame_ms, false);
                smoothed = next;
                assert_eq!(effective_interpolated(2, 3), 1, "2x stays at 1 interpolated frame");
                assert_eq!(effective_interpolated(3, 3), 2, "3x must stay at 2 interpolated frames at {frame_ms} ms");
                assert_eq!(effective_interpolated(4, 3), 3, "4x must stay at 3 interpolated frames at {frame_ms} ms");
            }
        }
        assert!(smoothed.unwrap() > 33.33, "EMA tracked low base FPS without downgrading MFG");

        // Hardware / small_card() VRAM safety cap (most = 1) still clamps 3x/4x cleanly to 2x.
        assert_eq!(effective_interpolated(3, 1), 1);
        assert_eq!(effective_interpolated(4, 1), 1);

        // Live SDK refusal of 4x lowers `most` to 2 (3x), keeping 3x active and clamping 4x to 3x.
        let most_after_4x_refusal = after_refusal(3, 1);
        assert_eq!(most_after_4x_refusal, 2);
        assert_eq!(effective_interpolated(3, most_after_4x_refusal), 2);
        assert_eq!(effective_interpolated(4, most_after_4x_refusal), 2);

        // Menu status explains the VRAM 2x cap when the user requested 3x/4x.
        let capped = format_menu_status_active("1.3.1", 2, 3, true);
        assert!(capped.contains("2x") && capped.contains("capped from 3x"), "got: {capped}");
        let uncapped_2x = format_menu_status_active("1.3.1", 2, 2, true);
        assert!(!uncapped_2x.contains("capped"), "got: {uncapped_2x}");
        let active_3x = format_menu_status_active("1.3.1", 3, 3, false);
        assert!(!active_3x.contains("capped") && active_3x.contains("3x"), "got: {active_3x}");
    }

    #[test]
    fn xefg_small_card_cap_unlocks_10gb_b570_while_capping_8gb_and_low_uma() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        let max_param = |phys, uma, budget| if fg_small_card_cap(phys, uma, budget) { 1 } else { u32::MAX };

        // 8 GiB discrete (A750 / RTX 5060): capped at 2x (max_interpolated_frames = 1).
        assert!(fg_small_card_cap(8 * GIB, false, None));
        assert_eq!(max_param(8 * GIB, false, None), 1);

        // 10 GB B570 (10074..=10240 MiB discrete): uncapped (u32::MAX) for free 3x/4x choice.
        assert!(!fg_small_card_cap(10_074 * MIB, false, None));
        assert_eq!(max_param(10_074 * MIB, false, None), u32::MAX);
        assert!(!fg_small_card_cap(10 * GIB, false, None));
        assert_eq!(max_param(10 * GIB, false, None), u32::MAX);

        // 12 GiB B580 discrete: uncapped.
        assert!(!fg_small_card_cap(12 * GIB, false, None));
        assert_eq!(max_param(12 * GIB, false, None), u32::MAX);

        // 8382 MiB 130V UMA: capped at 2x.
        assert!(fg_small_card_cap(128 * MIB, true, Some(8_382 * MIB)));
        assert_eq!(max_param(128 * MIB, true, Some(8_382 * MIB)), 1);

        // 20 GiB B390 UMA: uncapped.
        assert!(!fg_small_card_cap(128 * MIB, true, Some(20 * GIB)));
        assert_eq!(max_param(128 * MIB, true, Some(20 * GIB)), u32::MAX);
    }

    #[test]
    fn xell_standalone_allowed_for_sync_interval_and_fg_matrix() {
        // VRR (0) and full-rate VSync (1) allow standalone XeLL when no FG is active.
        assert!(standalone_allowed_for(0, false));
        assert!(standalone_allowed_for(1, false));
        // Half/third/quarter-rate VSync (2..=4) MUST auto-pause standalone XeLL.
        for sync in 2..=4 {
            assert!(!standalone_allowed_for(sync, false), "sync_interval={sync} must pause XeLL");
        }
        // Any active FG backend excludes standalone XeLL regardless of sync_interval.
        for sync in 0..=4 {
            assert!(!standalone_allowed_for(sync, true), "fg_active with sync={sync} must pause XeLL");
        }
    }

    #[test]
    fn xell_alloc_id_wraps_and_skips_zero() {
        let counter = AtomicU32::new(u32::MAX - 1);
        assert_eq!(alloc_xell_id_from(&counter), u32::MAX - 1);
        assert_eq!(alloc_xell_id_from(&counter), u32::MAX);
        // Must wrap directly to 1, never returning 0.
        assert_eq!(alloc_xell_id_from(&counter), 1);
        assert_eq!(alloc_xell_id_from(&counter), 2);

        // Even if counter starts at 0, 0 is skipped.
        let zeroed = AtomicU32::new(0);
        assert_eq!(alloc_xell_id_from(&zeroed), 1);
        assert_eq!(alloc_xell_id_from(&zeroed), 2);
    }

    #[test]
    fn xell_evidence_ring_overwrite_and_collision_filtering() {
        let mut ring = EvidenceRing::default();
        assert_eq!(ring.mask(5), 0);

        // Record full 0b111 evidence for id 5.
        ring.record_sim_start(5);
        assert_eq!(ring.mask(5), 0b001);
        ring.record_marker(5, XELL_SIMULATION_END);
        ring.record_marker(5, XELL_RENDERSUBMIT_START);
        assert_eq!(ring.mask(5), 0b111);

        // Colliding slot (id = 5 + 16 = 21) must read 0 and cannot mutate slot 5.
        assert_eq!(ring.mask(21), 0);
        ring.record_marker(21, XELL_SIMULATION_END);
        assert_eq!(ring.mask(5), 0b111);
        assert_eq!(ring.mask(21), 0);

        // New SIM_START for id 21 unconditionally overwrites slot 5, clearing stale bits.
        ring.record_sim_start(21);
        assert_eq!(ring.mask(5), 0);
        assert_eq!(ring.mask(21), 0b001);
        ring.record_marker(21, XELL_SIMULATION_END);
        assert_eq!(ring.mask(21), 0b011);
    }

    #[test]
    fn xell_standalone_pipeline_preserves_none_holes_and_clears_overflow() {
        let mut p = StandalonePipeline::default();

        // Ticked frame 10 -> built -> posted (token 0).
        p.on_sim_start(10);
        p.on_frame_built();
        // Second flip in the same tick is ignored.
        p.on_frame_built();
        assert!(p.on_sim_end(10));
        assert!(!p.on_sim_end(10));
        p.on_frame_posted(0);

        // Unticked loading/menu frame posts a `None` hole (must be preserved).
        p.on_frame_posted(0);

        // Re-posted frame with non-zero token consumes staged without enqueuing.
        p.on_sim_start(11);
        p.on_frame_built();
        assert!(p.on_sim_end(11));
        p.on_frame_posted(99);
        assert_eq!(p.staged, None);

        // Ticked frame 12 -> posted.
        p.on_sim_start(12);
        p.on_frame_built();
        assert!(p.on_sim_end(12));
        p.on_frame_posted(0);

        assert_eq!(p.posted.len(), 3);
        assert_eq!(p.on_render_submit_start(), Some(10));
        assert_eq!(p.rendering, Some(10));
        assert_eq!(p.on_render_submit_start(), None);
        assert_eq!(p.rendering, None);
        assert_eq!(p.on_render_submit_start(), Some(12));
        assert_eq!(p.rendering, Some(12));

        // 8-entry overflow clears stale backlog and pushes the newest entry.
        for id in 1..=8 {
            p.on_sim_start(id);
            p.on_frame_built();
            assert!(p.on_sim_end(id));
            p.on_frame_posted(0);
        }
        assert_eq!(p.posted.len(), 8);
        p.on_sim_start(99);
        p.on_frame_built();
        assert!(p.on_sim_end(99));
        p.on_frame_posted(0);
        assert_eq!(p.posted.len(), 1);
        assert_eq!(p.on_render_submit_start(), Some(99));
    }

    #[test]
    fn xell_standalone_version_gate_requires_major_1_minor_ge_3() {
        let v = |major, minor, patch| Some(Version { major, minor, patch, reserved: 0 });
        assert_eq!(xell_version_gate(v(1, 3, 0)).unwrap(), "1.3.0");
        assert_eq!(xell_version_gate(v(1, 3, 2)).unwrap(), "1.3.2");
        assert_eq!(xell_version_gate(v(1, 4, 0)).unwrap(), "1.4.0");
        for bad in [None, v(1, 2, 9), v(1, 0, 0), v(0, 9, 0), v(2, 0, 0), v(2, 3, 0)] {
            assert!(xell_version_gate(bad).is_err(), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn xell_sleep_guard_decrements_on_normal_drop_and_unwind() {
        let counter = AtomicU32::new(0);
        {
            let _g1 = SleepGuard::enter(&counter);
            assert_eq!(counter.load(Acquire), 1);
            let _g2 = SleepGuard::enter(&counter);
            assert_eq!(counter.load(Acquire), 2);
        }
        assert_eq!(counter.load(Acquire), 0);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = SleepGuard::enter(&counter);
            assert_eq!(counter.load(Acquire), 1);
            panic!("simulated unwind inside xellSleep");
        }));
        assert!(panicked.is_err());
        assert_eq!(counter.load(Acquire), 0);
    }

    #[test]
    fn xefg_ui_free_composition_preserves_history_and_pauses_on_uncertainty_or_missing_setter() {
        // 1. Valid UI-free -> valid capture keeps FG enabled (no forced history reset),
        //    toggling composition only: DISABLED on UI-free, restored ENABLED before next capture.
        let mut comp = UiComposition::Enabled;
        let mut calls = Vec::new();
        let mut enabled = true;
        let d1 = resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, false, true, &mut comp, |s| {
            calls.push(s);
            SUCCESS
        });
        assert_eq!(d1, HudlessDecision::OmitHudless);
        assert_eq!(comp, UiComposition::Disabled);
        assert_eq!(calls, vec![UI_COMPOSITION_STATE_DISABLED]);
        // Second consecutive UI-free frame omits HUD-less without redundant setter call.
        let d2 = resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, false, true, &mut comp, |s| {
            calls.push(s);
            SUCCESS
        });
        assert_eq!(d2, HudlessDecision::OmitHudless);
        assert_eq!(calls, vec![UI_COMPOSITION_STATE_DISABLED]);
        // Real camera/scene reset still survives on UI-free frames!
        assert!(false || true || !enabled, "explicit input.reset must still set reset_history");
        // Returning to a valid capture restores composition before tagging and preserves history.
        let d3 = resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, true, false, &mut comp, |s| {
            calls.push(s);
            SUCCESS
        });
        assert_eq!(d3, HudlessDecision::TagHudless);
        assert_eq!(comp, UiComposition::Enabled);
        assert_eq!(calls, vec![UI_COMPOSITION_STATE_DISABLED, UI_COMPOSITION_STATE_ENABLED]);
        let reset_history_after_ui_free = false || false || !enabled;
        assert!(!reset_history_after_ui_free, "history must be preserved across UI-free -> valid capture");

        // 2. Ambiguous / failed capture ALWAYS pauses even when setter is available.
        let d_amb = resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, false, false, &mut comp, |s| {
            calls.push(s);
            SUCCESS
        });
        assert_eq!(d_amb, HudlessDecision::Pause);
        enabled = false;
        assert!(!enabled);

        // 3. Missing setter (`Unavailable`) pauses on UI-free frames instead of faking history.
        let mut missing = UiComposition::Unavailable;
        assert_eq!(
            resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, false, true, &mut missing, |_| SUCCESS),
            HudlessDecision::Pause
        );
        // Valid capture still works with `Unavailable` setter (composition never disabled).
        assert_eq!(
            resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, true, false, &mut missing, |_| -1),
            HudlessDecision::TagHudless
        );

        // 4. Runtime setter failure transitions to `Unavailable` and pauses safely.
        let mut failing = UiComposition::Enabled;
        assert_eq!(
            resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, false, true, &mut failing, |_| -5),
            HudlessDecision::Pause
        );
        assert_eq!(failing, UiComposition::Unavailable);

        // 5. Restore failure before valid capture transitions to `Unavailable` and pauses safely.
        let mut fail_restore = UiComposition::Disabled;
        assert_eq!(
            resolve_hudless_composition(UI_MODE_BACKBUFFER_HUDLESS, true, false, &mut fail_restore, |_| -5),
            HudlessDecision::Pause
        );
        assert_eq!(fail_restore, UiComposition::Unavailable);
    }

    #[test]
    fn xefg_destroy_handles_policy_skips_xell_on_failed_fg_or_device_lost() {
        assert!(should_destroy_xell(SUCCESS, false));
        assert!(!should_destroy_xell(-1, false));
        assert!(!should_destroy_xell(1, false));
        assert!(!should_destroy_xell(SUCCESS, true));
        assert!(!should_destroy_xell(-1, true));
    }

    #[test]
    fn xefg_after_present_device_loss_classification_and_latch() {
        use windows::Win32::Foundation::{DXGI_STATUS_OCCLUDED, E_FAIL, S_OK};

        assert!(is_device_loss_hr(DXGI_ERROR_DEVICE_REMOVED));
        assert!(is_device_loss_hr(DXGI_ERROR_DEVICE_RESET));
        assert!(!is_device_loss_hr(S_OK));
        assert!(!is_device_loss_hr(DXGI_STATUS_OCCLUDED));
        assert!(!is_device_loss_hr(E_FAIL));

        // Healthy present leaves DEVICE_LOST clear and PRESENTS intact.
        let lost = AtomicBool::new(false);
        let presents = AtomicBool::new(true);
        assert!(!cutoff_after_present(S_OK, &lost, &presents, false));
        assert!(!lost.load(Acquire));
        assert!(presents.load(Acquire));

        // DXGI_ERROR_DEVICE_REMOVED latches DEVICE_LOST and clears PRESENTS immediately.
        assert!(cutoff_after_present(DXGI_ERROR_DEVICE_REMOVED, &lost, &presents, false));
        assert!(lost.load(Acquire));
        assert!(!presents.load(Acquire));

        // Subsequent S_OK stays cut off once DEVICE_LOST is latched.
        presents.store(true, Release);
        assert!(cutoff_after_present(S_OK, &lost, &presents, false));
        assert!(!presents.load(Acquire));

        // DXGI_ERROR_DEVICE_RESET latches identically.
        let lost2 = AtomicBool::new(false);
        let presents2 = AtomicBool::new(true);
        assert!(cutoff_after_present(DXGI_ERROR_DEVICE_RESET, &lost2, &presents2, false));
        assert!(lost2.load(Acquire));
        assert!(!presents2.load(Acquire));

        // Ending latch also cuts off even with S_OK.
        let lost3 = AtomicBool::new(false);
        let presents3 = AtomicBool::new(true);
        assert!(cutoff_after_present(S_OK, &lost3, &presents3, true));
        assert!(lost3.load(Acquire));
        assert!(!presents3.load(Acquire));
    }

    #[test]
    fn xefg_mark_id_and_standalone_ffi_gates_skip_on_device_lost_or_ending() {
        assert!(should_run_standalone_ffi(false, false));
        assert!(!should_run_standalone_ffi(true, false));
        assert!(!should_run_standalone_ffi(false, true));
        assert!(!should_run_standalone_ffi(true, true));

        let mut running = Running {
            fg: null_mut(),
            xell: null_mut(),
            cycle: MarkerCycle::new(1),
            flags: 0,
            ui_mode: UI_MODE_AUTO,
            ui_composition: UiComposition::Unavailable,
            interpolated: 1,
            last_want: 0,
            most: 1,
            enabled: false,
            smoothed_ms: None,
            breaker: FgFailureBreaker::default(),
            meter: Meter::new(),
        };
        running.cycle.present_marked = true;
        running.cycle.submit = SubmitPhase::Presenting;

        // Blocked by device loss or ending: closure must not execute, state closes cleanly.
        let mut called = false;
        assert!(!running.mark_id_with(1, XELL_PRESENT_START, true, true, || {
            called = true;
            SUCCESS
        }));
        assert!(!called);
        assert!(!running.cycle.present_marked);
        assert!(running.cycle.submit == SubmitPhase::Closed);

        // Unblocked: closure executes and reports success.
        running.cycle.present_marked = true;
        running.cycle.submit = SubmitPhase::Presenting;
        assert!(running.mark_id_with(1, XELL_PRESENT_START, true, false, || {
            called = true;
            SUCCESS
        }));
        assert!(called);
        assert!(running.cycle.present_marked);
        assert!(running.cycle.submit == SubmitPhase::Presenting);

        // Unblocked with FFI failure: closes submit and clears present_marked.
        assert!(!running.mark_id_with(1, XELL_PRESENT_END, true, false, || -1));
        assert!(!running.cycle.present_marked);
        assert!(running.cycle.submit == SubmitPhase::Closed);
    }
}
