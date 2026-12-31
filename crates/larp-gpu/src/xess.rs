//! Intel XeSS Super Resolution in place of the title's FidelityFX upscaler:
//! the fourth answer of [`crate::dlss`], from Intel's `libxess.dll` loaded at
//! run time from `LARP_XESS_PATH` (file or directory) or beside `larp.exe`
//! (`xess\libxess.dll` / `libxess.dll`).
//!
//! Each dispatch translates the title's `ffxDispatchDescUpscale` into a
//! `xessD3D12Execute` call on the title's host command list, transitions any
//! input or output resource whose title state lacks compute-read / unordered-
//! access (matching [`crate::fsr`]), applies [`crate::sharpen`] if opted in,
//! and forwards depth, motion vectors, jitter, and camera parameters to frame
//! generation ([`crate::dlssfg::dispatched`]) with exact [`crate::fsr`] parity
//! so XeSS SR + MVFG / FSR FG work together cleanly.

use std::ffi::{CStr, OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::{LUID, S_OK};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BOX, D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, D3D12_DESCRIPTOR_HEAP_DESC,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
    D3D12_DESCRIPTOR_RANGE, D3D12_DESCRIPTOR_RANGE_TYPE_SRV, D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
    D3D12_FEATURE_DATA_FORMAT_SUPPORT, D3D12_FEATURE_FORMAT_SUPPORT,
    D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW, D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE,
    D3D12_GPU_DESCRIPTOR_HANDLE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    D3D12_ROOT_DESCRIPTOR_TABLE, D3D12_ROOT_PARAMETER, D3D12_ROOT_PARAMETER_0,
    D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, D3D12_SHADER_BYTECODE,
    D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_SHADER_RESOURCE_VIEW_DESC_0, D3D12_SHADER_VISIBILITY_ALL,
    D3D12_SRV_DIMENSION_TEXTURE2D, D3D12_TEX2D_SRV, D3D12_TEX2D_UAV,
    D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, D3D12_TEXTURE_LAYOUT_UNKNOWN,
    D3D12_UAV_DIMENSION_TEXTURE2D, D3D12_UNORDERED_ACCESS_VIEW_DESC,
    D3D12_UNORDERED_ACCESS_VIEW_DESC_0, ID3D12DescriptorHeap, ID3D12Device, ID3D12Device1,
    ID3D12PipelineLibrary, ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R11G11B10_FLOAT, DXGI_FORMAT_R16_FLOAT, DXGI_FORMAT_R16_SNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16B16A16_TYPELESS,
    DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_R32G32B32A32_TYPELESS,
    DXGI_FORMAT_R8_SNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
use windows::core::{Interface, s};

use crate::ffx::{self, Header};
use crate::host::HostList;
use crate::object::This;

const DLL: &str = "libxess.dll";
const SUCCESS: i32 = 0;

/// What the card's time in a XeSS dispatch goes under (`crate::cardzones`).
pub(crate) const CARD_UPSCALING: &str = "layer: XeSS upscaling";
const CARD_SANITIZE: &str = "layer: XeSS sanitize";

// XeSS SDK 2.x/3.x types (xess.h, xess_d3d12.h).
type XessContext = *mut c_void;
type XessResult = i32;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Size2 {
    x: u32,
    y: u32,
}

const QUALITY_ULTRA_PERFORMANCE: i32 = 100;
const QUALITY_PERFORMANCE: i32 = 101;
const QUALITY_BALANCED: i32 = 102;
const QUALITY_QUALITY: i32 = 103;
const QUALITY_ULTRA_QUALITY: i32 = 104;
const QUALITY_ULTRA_QUALITY_PLUS: i32 = 105;
const QUALITY_AA: i32 = 106;

const QUALITIES: [(i32, &str); 7] = [
    (QUALITY_AA, "native AA"),
    (QUALITY_ULTRA_QUALITY_PLUS, "ultra quality plus"),
    (QUALITY_ULTRA_QUALITY, "ultra quality"),
    (QUALITY_QUALITY, "quality"),
    (QUALITY_BALANCED, "balanced"),
    (QUALITY_PERFORMANCE, "performance"),
    (QUALITY_ULTRA_PERFORMANCE, "ultra performance"),
];

const FLAG_HIGH_RES_MV: u32 = 1 << 0;
const FLAG_INVERTED_DEPTH: u32 = 1 << 1;
const FLAG_EXPOSURE_SCALE_TEXTURE: u32 = 1 << 2;
const FLAG_RESPONSIVE_PIXEL_MASK: u32 = 1 << 3;
const FLAG_LDR_INPUT_COLOR: u32 = 1 << 6;
const FLAG_JITTERED_MV: u32 = 1 << 7;
const FLAG_ENABLE_AUTOEXPOSURE: u32 = 1 << 8;

/// `FFX_UPSCALE_ENABLE_*` create flags from `ffx_upscale.h`.
const FFX_HDR: u32 = 1 << 0;
const FFX_DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const FFX_MV_JITTERED: u32 = 1 << 2;
const FFX_DEPTH_INVERTED: u32 = 1 << 3;
const FFX_AUTO_EXPOSURE: u32 = 1 << 5;

#[repr(C)]
struct InitParams {
    output: Size2,
    quality: i32,
    flags: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
}

#[repr(C)]
struct ExecuteParams {
    color: *mut c_void,
    velocity: *mut c_void,
    depth: *mut c_void,
    exposure_scale: *mut c_void,
    responsive_mask: *mut c_void,
    output: *mut c_void,
    jitter_x: f32,
    jitter_y: f32,
    exposure_scale_value: f32,
    reset_history: u32,
    input_width: u32,
    input_height: u32,
    input_color_base: Size2,
    input_motion_vector_base: Size2,
    input_depth_base: Size2,
    input_responsive_mask_base: Size2,
    reserved0: Size2,
    output_color_base: Size2,
    descriptor_heap: *mut c_void,
    descriptor_heap_offset: u32,
}

/// `ffxDispatchDescUpscale` (matching `crate::fsr`).
#[repr(C)]
#[derive(Clone, Copy)]
struct DispatchUpscale {
    header: Header,
    command_list: *mut c_void,
    /// Colour, depth, motion vectors, exposure, reactive, transparency and
    /// composition, output.
    resources: [ffx::Resource; 7],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    render: [u32; 2],
    upscale: [u32; 2],
    sharpen: u8,
    sharpness: f32,
    frame_ms: f32,
    pre_exposure: f32,
    reset: u8,
    planes: [f32; 2],
    fov: f32,
    meters: f32,
    flags: u32,
}

const _: () = {
    assert!(std::mem::size_of::<InitParams>() == 64);
    assert!(std::mem::size_of::<ExecuteParams>() == 136);
    assert!(std::mem::size_of::<DispatchUpscale>() == 0x1B0);
};

const COLOR: usize = 0;
const DEPTH: usize = 1;
const MOTION: usize = 2;
const EXPOSURE: usize = 3;
const REACTIVE: usize = 4;
const COMPOSITION: usize = 5;
const OUTPUT: usize = 6;
const USED_SLOTS: [usize; 5] = [COLOR, DEPTH, MOTION, EXPOSURE, OUTPUT];
const REQUIRED: [usize; 4] = [COLOR, DEPTH, MOTION, OUTPUT];

type CreateContextFn = unsafe extern "C" fn(device: *mut c_void, context: *mut XessContext) -> XessResult;
type InitFn = unsafe extern "C" fn(context: XessContext, params: *const InitParams) -> XessResult;
type ExecuteFn = unsafe extern "C" fn(context: XessContext, list: *mut c_void, params: *const ExecuteParams) -> XessResult;
type OptimalInputFn = unsafe extern "C" fn(
    context: XessContext,
    output: *const Size2,
    quality: i32,
    optimal: *mut Size2,
    min: *mut Size2,
    max: *mut Size2,
) -> XessResult;
type SetScaleFn = unsafe extern "C" fn(context: XessContext, x: f32, y: f32) -> XessResult;
type SetExposureFn = unsafe extern "C" fn(context: XessContext, scale: f32) -> XessResult;
type DestroyContextFn = unsafe extern "C" fn(context: XessContext) -> XessResult;
type GetVersionFn = unsafe extern "C" fn(version: *mut [u16; 4]) -> XessResult;

struct Api {
    create_context: CreateContextFn,
    init: InitFn,
    execute: ExecuteFn,
    optimal_input: OptimalInputFn,
    set_velocity_scale: SetScaleFn,
    set_jitter_scale: SetScaleFn,
    set_exposure_multiplier: Option<SetExposureFn>,
    destroy_context: DestroyContextFn,
}

// SAFETY: plain function pointers into a DLL that stays loaded for the process.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, String>> = OnceLock::new();
static PREPARED: OnceLock<Result<String, String>> = OnceLock::new();
static VERSION: OnceLock<String> = OnceLock::new();

static CREATED: AtomicU64 = AtomicU64::new(0);
static RECOVERED: AtomicU64 = AtomicU64::new(0);
static DESTROYED: AtomicU64 = AtomicU64::new(0);
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
static SANITIZE_FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// Candidate folders holding Intel's XeSS DLLs (`LARP_XESS_PATH`,
/// `<exe_dir>\xess`, `<exe_dir>`). Shared with [`crate::xefg`].
fn search_dirs_in(
    env_val: Option<&OsStr>,
    exe_dir: Option<&Path>,
    is_file: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = env_val.and_then(larp_core::config::env_path_value) {
        let is_dll_file = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
            || is_file(&path);
        let dir = if is_dll_file {
            path.parent().map(Path::to_path_buf)
        } else {
            Some(path)
        };
        if let Some(dir) = dir.filter(|d| !d.as_os_str().is_empty()) {
            dirs.push(dir);
        }
    }
    if let Some(dir) = exe_dir {
        let sub = dir.join("xess");
        if !dirs.contains(&sub) {
            dirs.push(sub);
        }
        let here = dir.to_path_buf();
        if !dirs.contains(&here) {
            dirs.push(here);
        }
    }
    dirs
}

/// Candidate folders holding Intel's XeSS DLLs (`LARP_XESS_PATH`,
/// `<exe_dir>\xess`, `<exe_dir>`). Shared with [`crate::xefg`].
pub(crate) fn search_dirs() -> Vec<PathBuf> {
    let env = std::env::var_os("LARP_XESS_PATH");
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    search_dirs_in(env.as_deref(), exe_dir, Path::is_file)
}

/// Resolves the `libxess.dll` path from `LARP_XESS_PATH` (file or directory)
/// or auto-discovers `<exe_dir>\xess\libxess.dll` and `<exe_dir>\libxess.dll`.
fn resolve_dll_path_in(
    env_val: Option<&OsStr>,
    exe_dir: Option<&Path>,
    is_file: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    if let Some(path) = env_val.and_then(larp_core::config::env_path_value) {
        let is_dll_file = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
            || is_file(&path);
        return Ok(if is_dll_file { path } else { path.join(DLL) });
    }
    if let Some(dir) = exe_dir {
        let sub = dir.join("xess").join(DLL);
        if is_file(&sub) {
            return Ok(sub);
        }
        let beside = dir.join(DLL);
        if is_file(&beside) {
            return Ok(beside);
        }
        return Err(
            "LARP_XESS_PATH unset (and no xess\\libxess.dll or libxess.dll beside the executable)".to_owned(),
        );
    }
    Err("LARP_XESS_PATH unset (executable folder unknown)".to_owned())
}

fn resolve_dll_path() -> Result<PathBuf, String> {
    let env = std::env::var_os("LARP_XESS_PATH");
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    resolve_dll_path_in(env.as_deref(), exe_dir, Path::is_file)
}

fn load() -> Result<(Api, String), String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
    };
    let path = resolve_dll_path()?;
    let path_display = path.display().to_string();
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: a NUL-terminated full path.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if module.is_null() {
        let err = std::io::Error::last_os_error();
        tracing::warn!(path = %path_display, error = %err, "XeSS: failed to load libxess.dll");
        return Err(format!("{path_display} did not load ({err})"));
    }
    let find = |name: &CStr| -> Result<usize, String> {
        // SAFETY: a loaded module and a NUL-terminated export name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as usize)
            .ok_or_else(|| format!("{DLL} has no {}", name.to_string_lossy()))
    };
    // SAFETY: the XeSS SDK 2.x/3.x signatures for these exports.
    let api = unsafe {
        Api {
            create_context: std::mem::transmute::<usize, CreateContextFn>(find(c"xessD3D12CreateContext")?),
            init: std::mem::transmute::<usize, InitFn>(find(c"xessD3D12Init")?),
            execute: std::mem::transmute::<usize, ExecuteFn>(find(c"xessD3D12Execute")?),
            optimal_input: std::mem::transmute::<usize, OptimalInputFn>(find(c"xessGetOptimalInputResolution")?),
            set_velocity_scale: std::mem::transmute::<usize, SetScaleFn>(find(c"xessSetVelocityScale")?),
            set_jitter_scale: std::mem::transmute::<usize, SetScaleFn>(find(c"xessSetJitterScale")?),
            set_exposure_multiplier: find(c"xessSetExposureMultiplier")
                .ok()
                .map(|p| std::mem::transmute::<usize, SetExposureFn>(p)),
            destroy_context: std::mem::transmute::<usize, DestroyContextFn>(find(c"xessDestroyContext")?),
        }
    };
    let mut ver = [0u16; 4];
    if let Ok(get) = find(c"xessGetVersion") {
        // SAFETY: XeSS SDK `xessGetVersion(xess_version_t*)`.
        let code = unsafe { std::mem::transmute::<usize, GetVersionFn>(get)(&mut ver) };
        if code == SUCCESS && (ver[0] > 0 || ver[1] > 0 || ver[2] > 0) {
            let _ = VERSION.set(format!("{}.{}.{}", ver[0], ver[1], ver[2]));
        }
    }
    let v = VERSION.get().map_or("unknown", String::as_str);
    tracing::info!(path = %path_display, version = v, "XeSS: loaded libxess.dll");
    Ok((api, format!("XeSS {v} ({path_display})")))
}

fn api() -> Option<&'static Api> {
    API.get().and_then(|r| r.as_ref().ok())
}

/// Loads `libxess.dll` from `LARP_XESS_PATH` or beside `larp.exe` and resolves
/// its D3D12 entry points.
pub fn prepare() -> Result<String, String> {
    let mut initialized = false;
    let result = PREPARED
        .get_or_init(|| {
            initialized = true;
            let mut line = String::new();
            let res = API.get_or_init(|| match load() {
                Ok((api, desc)) => {
                    line = desc;
                    Ok(api)
                }
                Err(why) => {
                    tracing::info!(reason = %why, "XeSS: Super Resolution unavailable");
                    Err(why)
                }
            });
            match res {
                Ok(_) => Ok(line),
                Err(why) => Err(why.clone()),
            }
        })
        .clone();
    if initialized {
        crate::dlss::refresh_mip_bias();
    }
    result
}

/// XeSS can answer: [`prepare`] loaded `libxess.dll` cleanly.
pub fn ready() -> bool {
    PREPARED.get().is_some_and(Result::is_ok)
}

/// The loaded XeSS version string (e.g. `"2.1.0"` or `"3.0.2"`), if reported by `xessGetVersion`.
pub fn version() -> Option<String> {
    VERSION.get().cloned()
}

/// Parses an optional `"x,y"` multiplier override from an environment variable.
fn parse_pair(text: Option<&str>) -> [f32; 2] {
    let Some(t) = text else { return [1.0, 1.0] };
    let mut parts = t.split(',').map(|s| s.trim().parse::<f32>().ok());
    match (parts.next().flatten(), parts.next().flatten(), parts.next()) {
        (Some(x), Some(y), None) if x.is_finite() && y.is_finite() => [x, y],
        _ => [1.0, 1.0],
    }
}

fn env_pair(name: &str) -> [f32; 2] {
    parse_pair(std::env::var(name).ok().as_deref())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReactiveMode {
    Auto,
    CompositionOnly,
    Off,
}

/// Parses an explicit `LARP_XESS_REACTIVE` override, or `None` when unset/empty/other:
/// - `composition`/`comp`/`slot5` -> `CompositionOnly` (slot 5 `COMPOSITION` only)
/// - `1`/`on`/`true`/`reactive` -> `Auto` (slot 4 `REACTIVE`, falling back to slot 5 `COMPOSITION`)
/// - `0`/`off`/`false` -> `Off`
fn parse_reactive_override(val: Option<&str>) -> Option<ReactiveMode> {
    match val.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("composition" | "comp" | "slot5") => Some(ReactiveMode::CompositionOnly),
        Some("1" | "on" | "true" | "reactive") => Some(ReactiveMode::Auto),
        Some("0" | "off" | "false") => Some(ReactiveMode::Off),
        _ => None,
    }
}

fn resolve_reactive_mode(override_mode: Option<ReactiveMode>, is_intel_host: bool) -> ReactiveMode {
    override_mode.unwrap_or(if is_intel_host {
        ReactiveMode::Off
    } else {
        ReactiveMode::Auto
    })
}

/// Resolves `LARP_XESS_REACTIVE`: defaults to `Off` on Intel hosts (Stage A2 B580
/// 296-frame bursts proved disabling the FSR reactive mask eliminates water/ripple
/// smearing and reduces motion flicker) and `Auto` on non-Intel hosts (NVIDIA/AMD).
#[cfg(test)]
fn parse_reactive_for(val: Option<&str>, is_intel_host: bool) -> ReactiveMode {
    resolve_reactive_mode(parse_reactive_override(val), is_intel_host)
}

fn reactive_mode() -> ReactiveMode {
    // Cache ONLY the env override so adapter vendor detection (`is_intel_vendor`)
    // is never frozen before D3D12 initialization.
    static OVERRIDE: OnceLock<Option<ReactiveMode>> = OnceLock::new();
    let ov = *OVERRIDE.get_or_init(|| {
        let parsed = parse_reactive_override(std::env::var("LARP_XESS_REACTIVE").ok().as_deref());
        match parsed {
            Some(ReactiveMode::Auto) => {
                tracing::info!("XeSS: FSR reactive mask enabled (LARP_XESS_REACTIVE=1)");
            }
            Some(ReactiveMode::CompositionOnly) => {
                tracing::info!(
                    "XeSS: responsive mask restricted to composition slot 5 (LARP_XESS_REACTIVE=composition)"
                );
            }
            Some(ReactiveMode::Off) => {
                tracing::info!("XeSS: FSR reactive mask disabled (LARP_XESS_REACTIVE=0)");
            }
            None => {}
        }
        parsed
    });
    resolve_reactive_mode(ov, crate::host::is_intel_vendor())
}

/// Parses `LARP_XESS_PRE_EXPOSURE`: off by default when `FLAG_ENABLE_AUTOEXPOSURE`
/// is active (XeSS auto-exposure already reads the pre-exposed HDR input buffer).
fn parse_pre_exposure_override(val: Option<&str>) -> bool {
    matches!(
        val.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "on" | "true")
    )
}

fn pre_exposure_override() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_pre_exposure_override(std::env::var("LARP_XESS_PRE_EXPOSURE").ok().as_deref()))
}

/// Returns `true` when the live `upscaler_sharpening` strength should run
/// the NIS sharpening pass after XeSS dispatch (matching DLSS's live slider).
fn should_record_xess_sharpen(strength: f32) -> bool {
    strength.is_finite() && strength > 0.0
}

/// Converts the title's `pre_exposure` into XeSS's `xessSetExposureMultiplier`.
/// Suppressed (`1.0`) when `FLAG_ENABLE_AUTOEXPOSURE` is active unless explicitly
/// opted in via `LARP_XESS_PRE_EXPOSURE=1`.
fn exposure_multiplier_for(flags: u32, pre_exposure: f32, force: bool) -> f32 {
    if (flags & FLAG_ENABLE_AUTOEXPOSURE != 0) && !force {
        return 1.0;
    }
    exposure_multiplier_of(pre_exposure)
}

/// Converts the title's `pre_exposure` into XeSS's `xessSetExposureMultiplier`.
/// Guards against smallest positive subnormal `f32` values whose reciprocal
/// overflows to infinity, falling back to neutral `1.0`.
fn exposure_multiplier_of(pre_exposure: f32) -> f32 {
    if pre_exposure > 0.0 && pre_exposure.is_finite() {
        let inv = 1.0 / pre_exposure;
        if inv.is_finite() && inv > 0.0 {
            inv
        } else {
            1.0
        }
    } else {
        1.0
    }
}

/// Validates integer render/output extents before recording barriers or calling XeSS.
/// Rejects zero extents and dimensions exceeding D3D12's 2D texture limit (`16_384`).
fn valid_dispatch_extents(render: [u32; 2], upscale: [u32; 2]) -> bool {
    [render[0], render[1], upscale[0], upscale[1]]
        .into_iter()
        .all(|v| v > 0 && v <= 16_384)
}

/// Validates the title's motion-vector scale and `LARP_XESS_MV` multiplier and
/// computes their product before calling XeSS SDK. Preserves the zero-vector
/// convention (`0.0 -> 1.0` before applying `mv_mul`) and signed axis flips;
/// returns `None` if any input or resulting product is non-finite.
fn resolve_velocity_scale(title_scale: [f32; 2], mv_mul: [f32; 2]) -> Option<[f32; 2]> {
    let mut out = [0.0f32; 2];
    for i in 0..2 {
        let raw = title_scale[i];
        let mul = mv_mul[i];
        if !raw.is_finite() || !mul.is_finite() {
            return None;
        }
        let base = if raw == 0.0 { 1.0 } else { raw };
        let prod = base * mul;
        if !prod.is_finite() {
            return None;
        }
        out[i] = prod;
    }
    Some(out)
}

const CONTRACT_LOG_PRE_EXPOSURE_INTERVAL: u32 = 600;

#[derive(Clone, Copy, PartialEq, Eq)]
struct InputContractKey {
    ctx_flags: u32,
    has_exposure: bool,
    input_format: i32,
    xess_flags: u32,
    sanitize_active: bool,
}

#[derive(Clone, Copy)]
struct InputContract {
    key: InputContractKey,
    pre_exposure_bits: u32,
    exposure_mult_bits: u32,
}

impl InputContract {
    fn new(
        ctx_flags: u32,
        has_exposure: bool,
        input_format: i32,
        xess_flags: u32,
        pre_exposure: f32,
        exposure_mult: f32,
        sanitize_active: bool,
    ) -> Self {
        Self {
            key: InputContractKey {
                ctx_flags,
                has_exposure,
                input_format,
                xess_flags,
                sanitize_active,
            },
            pre_exposure_bits: pre_exposure.to_bits(),
            exposure_mult_bits: exposure_mult.to_bits(),
        }
    }
}

#[derive(Default)]
struct InputContractTracker {
    last_logged: Option<InputContract>,
    dispatches_since_log: u32,
}

impl InputContractTracker {
    fn should_log(&mut self, contract: InputContract) -> bool {
        let Some(prev) = self.last_logged else {
            self.last_logged = Some(contract);
            self.dispatches_since_log = 0;
            return true;
        };
        if prev.key != contract.key {
            self.last_logged = Some(contract);
            self.dispatches_since_log = 0;
            return true;
        }
        self.dispatches_since_log = self.dispatches_since_log.saturating_add(1);
        let exp_changed = prev.pre_exposure_bits != contract.pre_exposure_bits
            || prev.exposure_mult_bits != contract.exposure_mult_bits;
        if exp_changed && self.dispatches_since_log >= CONTRACT_LOG_PRE_EXPOSURE_INTERVAL {
            self.last_logged = Some(contract);
            self.dispatches_since_log = 0;
            return true;
        }
        false
    }
}

/// Persistent `ID3D12PipelineLibrary` backing XeSS's compiled XMX kernels.
/// D3D12 requires the initial blob buffer to outlive the library object; `lib`
/// is declared before `_backing` so Rust drops `lib` first.
struct PipelineCache {
    lib: ID3D12PipelineLibrary,
    _backing: Vec<u8>,
}

// SAFETY: `ID3D12PipelineLibrary` is free-threaded; `_backing` is immutable after creation.
unsafe impl Send for PipelineCache {}
// SAFETY: as above.
unsafe impl Sync for PipelineCache {}

fn pso_cache_path() -> Option<PathBuf> {
    let dir = std::env::var_os("LARP_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::pipeline::blob_dir().and_then(|d| d.parent().map(Path::to_path_buf)))?;
    Some(dir.join("xess_pso.bin"))
}

fn open_pipeline_library(device: &ID3D12Device) -> Option<(PipelineCache, Option<PathBuf>, usize)> {
    let dev1 = device.cast::<ID3D12Device1>().ok()?;
    let path = pso_cache_path();
    if let Some(ref p) = path
        && let Ok(data) = std::fs::read(p)
        && !data.is_empty()
    {
        let len = data.len();
        // SAFETY: `data` stays alive inside `PipelineCache._backing` until after `lib` drops.
        match unsafe { dev1.CreatePipelineLibrary::<ID3D12PipelineLibrary>(&data) } {
            Ok(lib) => return Some((PipelineCache { lib, _backing: data }, path, len)),
            Err(e) => {
                tracing::info!(
                    error = %e,
                    path = %p.display(),
                    "XeSS: cached pipeline library rejected by driver/device; rebuilding"
                );
            }
        }
    }
    // SAFETY: empty initial library.
    let lib: ID3D12PipelineLibrary = unsafe { dev1.CreatePipelineLibrary(&[]) }.ok()?;
    Some((PipelineCache { lib, _backing: Vec::new() }, path, 0))
}

fn save_pipeline_library(lib: &ID3D12PipelineLibrary, path: &Path, loaded_len: usize) {
    // SAFETY: live pipeline library.
    let size = unsafe { lib.GetSerializedSize() };
    if size == 0 || size == loaded_len {
        return;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: live pipeline library and writable buffer of `GetSerializedSize()` bytes.
    if let Err(e) = unsafe { lib.Serialize(&mut buf) } {
        tracing::warn!(error = %e, "XeSS: failed to serialize pipeline library");
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("bin.tmp");
    if let Err(e) = std::fs::write(&tmp, &buf) {
        tracing::warn!(error = %e, path = %tmp.display(), "XeSS: failed to write temporary pipeline library");
        return;
    }
    let renamed = std::fs::rename(&tmp, path).or_else(|_| {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path)
    });
    match renamed {
        Ok(()) => {
            tracing::info!(
                bytes = size,
                path = %path.display(),
                "XeSS: saved compiled pipeline library"
            );
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(error = %e, path = %path.display(), "XeSS: failed to save pipeline library");
        }
    }
}

/// Maps FidelityFX upscale create flags and optional textures to XeSS init flags.
fn is_responsive_mask_format(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_R8_UNORM
            | DXGI_FORMAT_R8_SNORM
            | DXGI_FORMAT_R16_UNORM
            | DXGI_FORMAT_R16_SNORM
            | DXGI_FORMAT_R16_FLOAT
            | DXGI_FORMAT_R32_FLOAT
    )
}

fn is_valid_responsive_mask_desc(desc: &D3D12_RESOURCE_DESC, render: Size2) -> bool {
    render.x > 0
        && render.y > 0
        && desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.Width >= u64::from(render.x)
        && desc.Height >= render.y
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
        && is_responsive_mask_format(desc.Format)
}

/// Picks the first valid render-sized single-channel mask across `[0xD8, 0x108]`
/// (`REACTIVE`, falling back to `COMPOSITION` in `Auto`, or `COMPOSITION` only
/// in `CompositionOnly`).
fn select_responsive_mask<T>(
    mode: ReactiveMode,
    render: Size2,
    candidates: [(usize, ffx::Resource, Option<T>); 2],
    mut is_valid: impl FnMut(&T, Size2) -> bool,
) -> Option<(usize, T)> {
    if mode == ReactiveMode::Off || render.x == 0 || render.y == 0 {
        return None;
    }
    candidates
        .into_iter()
        .filter(|(slot, _, _)| mode != ReactiveMode::CompositionOnly || *slot == COMPOSITION)
        .find_map(|(slot, res, host)| {
            let host = host?;
            if res.resource.is_null() {
                return None;
            }
            if (res.description.width != 0 || res.description.height != 0)
                && (res.description.width < render.x || res.description.height < render.y)
            {
                return None;
            }
            is_valid(&host, render).then_some((slot, host))
        })
}

fn flags_of(ctx_flags: u32, has_exposure: bool, has_reactive: bool) -> u32 {
    let mut flags = 0;
    if ctx_flags & FFX_DEPTH_INVERTED != 0 {
        flags |= FLAG_INVERTED_DEPTH;
    }
    if ctx_flags & FFX_DISPLAY_RESOLUTION_MV != 0 {
        flags |= FLAG_HIGH_RES_MV;
    }
    if ctx_flags & FFX_MV_JITTERED != 0 {
        flags |= FLAG_JITTERED_MV;
    }
    let is_hdr = ctx_flags & FFX_HDR != 0;
    if !is_hdr {
        flags |= FLAG_LDR_INPUT_COLOR;
    }
    if is_hdr && has_exposure && (ctx_flags & FFX_AUTO_EXPOSURE == 0) {
        flags |= FLAG_EXPOSURE_SCALE_TEXTURE;
    } else if is_hdr && (ctx_flags & FFX_AUTO_EXPOSURE != 0) {
        flags |= FLAG_ENABLE_AUTOEXPOSURE;
    }
    if has_reactive {
        flags |= FLAG_RESPONSIVE_PIXEL_MASK;
    }
    flags
}

/// Dedicated single owning thread for all XeSS SDK calls (`CreateContext`,
/// `GetOptimalInputResolution`, `Init`, `SetJitterScale`, `SetVelocityScale`,
/// `SetExposureMultiplier`, `Execute`, `DestroyContext`), ensuring strict
/// thread affinity including fence-deferred `OwnedContext::drop` destructions.
struct SdkWorker {
    tx: std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
}

thread_local! {
    static ON_XESS_SDK_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl SdkWorker {
    fn spawn(name: &str) -> Result<Self, String> {
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                ON_XESS_SDK_THREAD.set(true);
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .map_err(|e| format!("failed to spawn XeSS SDK thread: {e}"))?;
        Ok(Self { tx })
    }

    fn call<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> Result<R, String> {
        if ON_XESS_SDK_THREAD.get() {
            return Ok(f());
        }
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        self.tx
            .send(Box::new(move || {
                let _ = done_tx.send(f());
            }))
            .map_err(|_| "XeSS SDK thread stopped".to_owned())?;
        done_rx
            .recv()
            .map_err(|_| "XeSS SDK thread exited during call".to_owned())
    }

    fn send(&self, f: impl FnOnce() + Send + 'static) {
        if ON_XESS_SDK_THREAD.get() {
            f();
            return;
        }
        if self.tx.send(Box::new(f)).is_err() {
            tracing::warn!("XeSS: SDK worker stopped before queued destruction ran");
        }
    }
}

fn sdk_worker() -> Result<&'static SdkWorker, String> {
    static WORKER: OnceLock<Result<SdkWorker, String>> = OnceLock::new();
    match WORKER.get_or_init(|| SdkWorker::spawn("larp-xess-sdk")) {
        Ok(w) => Ok(w),
        Err(e) => Err(e.clone()),
    }
}

/// Validates XeSS SDK `GetOptimalInputResolution` min/max bounds against zero,
/// inverted ranges, output bounds, and grid-rounding overflow.
fn valid_quality_range(output: Size2, opt: Size2, min: Size2, max: Size2) -> bool {
    min.x > 0
        && min.y > 0
        && max.x >= min.x
        && max.y >= min.y
        && max.x <= output.x
        && max.y <= output.y
        && opt.x >= min.x
        && opt.x <= max.x
        && opt.y >= min.y
        && opt.y <= max.y
}

/// Picks the candidate XeSS quality preset whose `[min..=max]` range contains
/// `render` and whose `optimal` size is closest to `render` (L1 distance).
fn pick_closest_quality(
    render: Size2,
    candidates: &[(i32, &'static str, Size2, Size2, Size2)],
) -> Option<(i32, &'static str, (Size2, Size2), Size2)> {
    candidates
        .iter()
        .copied()
        .filter(|(_, _, _, min, max)| {
            (min.x..=max.x).contains(&render.x) && (min.y..=max.y).contains(&render.y)
        })
        .min_by_key(|(_, _, opt, _, _)| opt.x.abs_diff(render.x) + opt.y.abs_diff(render.y))
        .map(|(q, name, opt, min, max)| (q, name, (min, max), opt))
}

/// `FfxApiResourceState` bits as legacy D3D12 states (matching `crate::fsr`).
fn legacy_state(state: u32) -> u32 {
    const MAP: [(u32, u32); 9] = [
        (ffx::STATE_UNORDERED_ACCESS, 0x8),
        (ffx::STATE_COMPUTE_READ, 0x40),
        (1 << 3, 0x80),  // pixel read
        (1 << 4, 0x800), // copy source
        (1 << 5, 0x400), // copy destination
        (1 << 6, 0x200), // indirect argument
        (1 << 8, 0x4),   // render target
        (1 << 9, 0x10),  // depth attachment
        (1 << 0, 0),     // common
    ];
    MAP.iter().filter(|(bit, _)| state & bit != 0).fold(0, |s, (_, legacy)| s | legacy)
}

/// Pre-XeSS HDR color sanitizer (default on for HDR float inputs):
/// - Zeroes stale/uninitialized sub-rect border texels (`id.x >= width || id.y >= height`)
///   so non-native scale boundaries never bleed into XMX blocks.
/// - Replaces NaN/±Inf and isolated HDR firefly spikes (`mx > cap * 16` or
///   `mx > cap && mx > mn * 8 + cap * 0.25`) with a clamped 4-neighbor average.
/// - Clamps negative channels to `0` and hue-preserving caps HDR luminance at
///   `cap = SANITIZE_HDR_CAP * clamp(pre_exposure, 2^-6, 2^6)` in pre-exposed space.
const SANITIZE_HDR_CAP: f32 = 64.0;
const SANITIZE_PRE_EXPOSURE_MIN: f32 = 1.0 / 64.0;
const SANITIZE_PRE_EXPOSURE_MAX: f32 = 64.0;
const SANITIZE_THREADS: u32 = 8;
const SANITIZE_CONSTANTS: u32 = 5;
/// Ring buffer of shader-visible descriptor pairs `[SRV(t0), UAV(u0)]` (32 in-flight dispatches).
const SANITIZE_VIEWS: u32 = 64;
const SANITIZE_PAIRS: usize = (SANITIZE_VIEWS / 2) as usize;

/// Adaptive HDR sanitizer cap in raw pre-exposed `C_in` space:
/// `64.0 * clamp(P, 2^-6, 2^6)` (bit-identical to `64.0` when `P = 1.0` or invalid).
fn sanitize_hdr_cap(pre_exposure: f32) -> f32 {
    let p = if pre_exposure > 0.0 && pre_exposure.is_finite() {
        pre_exposure.clamp(SANITIZE_PRE_EXPOSURE_MIN, SANITIZE_PRE_EXPOSURE_MAX)
    } else {
        1.0
    };
    SANITIZE_HDR_CAP * p
}

const SANITIZE_HLSL: &str = r#"
Texture2D<float4> src : register(t0);
RWTexture2D<float4> dst : register(u0);
cbuffer Extent : register(b0) { uint width; uint height; uint tex_w; uint tex_h; float hdr_cap; };

bool is_nonfinite_rgb(float3 rgb) {
    uint3 b = asuint(rgb);
    return any((b & 0x7F800000u) == 0x7F800000u);
}

bool is_firefly_rgb(float3 rgb, float cap) {
    if (is_nonfinite_rgb(rgb)) return true;
    float mx = max(rgb.x, max(rgb.y, rgb.z));
    float mn = max(0.0, min(rgb.x, min(rgb.y, rgb.z)));
    if (mx > cap * 16.0) return true;
    if (mx > cap && mx > mn * 8.0 + cap * 0.25) return true;
    return false;
}

float3 clamp_hdr(float3 rgb, float cap) {
    rgb = max(rgb, 0.0.xxx);
    float mx = max(rgb.x, max(rgb.y, rgb.z));
    if (mx > cap) {
        rgb *= (cap / mx);
    }
    return rgb;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= tex_w || id.y >= tex_h) return;
    if (id.x >= width || id.y >= height) {
        dst[id.xy] = float4(0.0, 0.0, 0.0, 1.0);
        return;
    }
    float4 c = src.Load(int3(id.xy, 0));
    uint a_bits = asuint(c.w);
    float a = ((a_bits & 0x7F800000u) != 0x7F800000u) ? clamp(c.w, 0.0, 1.0) : 1.0;
    bool nonfin = is_nonfinite_rgb(c.xyz);
    float3 rgb;
    if (nonfin || is_firefly_rgb(c.xyz, hdr_cap)) {
        float3 sum = 0.0.xxx;
        float cnt = 0.0;
        int2 p = int2(id.xy);
        int2 lim = int2(width - 1, height - 1);
        int2 offs[4] = { int2(-1, 0), int2(1, 0), int2(0, -1), int2(0, 1) };
        [unroll]
        for (int i = 0; i < 4; ++i) {
            int2 q = clamp(p + offs[i], int2(0, 0), lim);
            float3 n = src.Load(int3(q, 0)).xyz;
            if (!is_firefly_rgb(n, hdr_cap)) {
                sum += clamp_hdr(n, hdr_cap);
                cnt += 1.0;
            }
        }
        if (nonfin) {
            if (cnt > 0.0) {
                rgb = sum / cnt;
            } else {
                float3 fsum = 0.0.xxx;
                float fcnt = 0.0;
                [unroll]
                for (int i = 0; i < 4; ++i) {
                    int2 q = clamp(p + offs[i], int2(0, 0), lim);
                    float3 n = src.Load(int3(q, 0)).xyz;
                    if (!is_nonfinite_rgb(n)) {
                        fsum += clamp_hdr(n, hdr_cap);
                        fcnt += 1.0;
                    }
                }
                rgb = (fcnt > 0.0) ? (fsum / fcnt) : 0.0.xxx;
            }
        } else if (cnt >= 3.0) {
            rgb = sum / cnt;
        } else {
            rgb = clamp_hdr(c.xyz, hdr_cap);
        }
    } else {
        rgb = clamp_hdr(c.xyz, hdr_cap);
    }
    dst[id.xy] = float4(rgb, a);
}
"#;

/// Maps HDR floating-point texture formats (including typeless variants) to their typed SRV format.
/// Non-HDR / integer / UNORM formats return `None` so the raw color resource passes through unchanged.
fn hdr_srv_format(fmt: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match fmt {
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_TYPELESS => {
            Some(DXGI_FORMAT_R16G16B16A16_FLOAT)
        }
        DXGI_FORMAT_R11G11B10_FLOAT => Some(DXGI_FORMAT_R11G11B10_FLOAT),
        DXGI_FORMAT_R32G32B32A32_FLOAT | DXGI_FORMAT_R32G32B32A32_TYPELESS => {
            Some(DXGI_FORMAT_R32G32B32A32_FLOAT)
        }
        _ => None,
    }
}

/// Computes root constants `[dispatch_w, dispatch_h, tex_w, tex_h, hdr_cap_bits]` and
/// 8x8 thread-group counts covering the full `(tex_w, tex_h)` texture (including border clear).
fn sanitize_constants(render: [u32; 2], tex: [u32; 2], pre_exposure: f32) -> Option<([u32; 5], [u32; 2])> {
    let [tex_w, tex_h] = tex;
    let dispatch_w = render[0].min(tex_w);
    let dispatch_h = render[1].min(tex_h);
    if dispatch_w == 0 || dispatch_h == 0 {
        return None;
    }
    let cap = sanitize_hdr_cap(pre_exposure);
    let groups = [tex_w.div_ceil(SANITIZE_THREADS), tex_h.div_ceil(SANITIZE_THREADS)];
    Some(([dispatch_w, dispatch_h, tex_w, tex_h, cap.to_bits()], groups))
}

/// Holds `reset_history` across initial zero-jitter black/loading frames AND on the first frame
/// with finite non-zero jitter so XeSS auto-exposure and temporal history never calibrate on black.
fn compute_reset_history(title_reset: bool, jitter: [f32; 2], had_nonzero_jitter: &mut bool) -> bool {
    let nonzero_jitter =
        (jitter[0].is_finite() && jitter[0] != 0.0) || (jitter[1].is_finite() && jitter[1] != 0.0);
    let jitter_started = nonzero_jitter && !*had_nonzero_jitter;
    if nonzero_jitter {
        *had_nonzero_jitter = true;
    }
    title_reset || !*had_nonzero_jitter || jitter_started
}

/// Temporary runtime A/B switch. Remove LARP_XESS_SANITIZE and its gate
/// once v0.4 HDR visuals pass on B580.
fn sanitize_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = sanitize_on_value(std::env::var_os("LARP_XESS_SANITIZE").as_deref());
        tracing::info!(on, "XeSS: pre-XeSS HDR sanitizer (LARP_XESS_SANITIZE)");
        on
    })
}

fn sanitize_on_value(value: Option<&OsStr>) -> bool {
    value.and_then(OsStr::to_str).map(str::trim).is_none_or(|v| {
        !["0", "off", "false", "no"].iter().any(|off| v.eq_ignore_ascii_case(off))
    })
}

#[derive(Default)]
struct SanitizeRing {
    next: AtomicU32,
    busy: [AtomicBool; SANITIZE_PAIRS],
    // HostList::id is unique per recording. Only used to cancel CPU
    // ownership when #2246 keeps a discarded recording indefinitely.
    owners: [AtomicU64; SANITIZE_PAIRS],
}

struct SanitizeSlotGuard<'a> {
    ring: &'a SanitizeRing,
    index: usize,
    recording: u64,
}

impl Drop for SanitizeSlotGuard<'_> {
    fn drop(&mut self) {
        // A discarded guard must never clear a subsequent recording's claim.
        if self.ring.owners[self.index]
            .compare_exchange(self.recording, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.ring.busy[self.index].store(false, Ordering::Release);
        }
    }
}

fn claim_sanitize_slot(ring: &SanitizeRing, recording: u64) -> Option<(usize, SanitizeSlotGuard<'_>)> {
    let start = ring.next.fetch_add(1, Relaxed) as usize;
    for offset in 0..SANITIZE_PAIRS {
        let index = start.wrapping_add(offset) % SANITIZE_PAIRS;
        if ring.busy[index]
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            ring.owners[index].store(recording, Ordering::Release);
            return Some((index, SanitizeSlotGuard { ring, index, recording }));
        }
    }
    SANITIZE_FALLBACKS.fetch_add(1, Relaxed);
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Relaxed) {
        tracing::warn!("XeSS: all sanitizer descriptor pairs busy, using raw color (said once)");
    }
    None
}

impl SanitizeRing {
    fn discard(&self, recording: u64) {
        for (index, owner) in self.owners.iter().enumerate() {
            if owner.load(Ordering::Acquire) == recording {
                drop(SanitizeSlotGuard { ring: self, index, recording });
            }
        }
    }
}

static SANITIZE_PIPELINE: OnceLock<Option<SanitizePipeline>> = OnceLock::new();

pub(crate) fn discard_sanitize_slots(recording: u64) {
    if let Some(Some(pipe)) = SANITIZE_PIPELINE.get() {
        pipe.ring.discard(recording);
    }
}

struct SanitizePipeline {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    ring: SanitizeRing,
    luid: LUID,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
}

// SAFETY: D3D12 descriptor heap, root signature, and compute PSO are free-threaded.
unsafe impl Send for SanitizePipeline {}
// SAFETY: as above.
unsafe impl Sync for SanitizePipeline {}

impl SanitizePipeline {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let ranges = [
            D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            },
            D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 1,
            },
        ];
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: ranges.len() as u32,
                        pDescriptorRanges: ranges.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            crate::host::root_param_constants(0, SANITIZE_CONSTANTS),
        ];
        let root = crate::host::root_signature_from_params(device, &params)?;
        let code = crate::host::compile(SANITIZE_HLSL, s!("main"), s!("cs_5_1"))?;
        // SAFETY: live device, root signature, and compiled CS bytecode.
        unsafe {
            let pipeline = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: SANITIZE_VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            Ok(Self {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                ring: SanitizeRing::default(),
                luid: device.GetAdapterLuid(),
                root,
                pipeline,
            })
        }
    }
}

fn check_sanitize_adapter(bound: LUID, current: LUID) -> Option<()> {
    if bound.LowPart != current.LowPart || bound.HighPart != current.HighPart {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Relaxed) {
            tracing::warn!("XeSS: sanitizer belongs to another adapter, using raw color (said once)");
        }
        return None;
    }
    Some(())
}

fn sanitize_pipeline(device: &ID3D12Device) -> Option<&'static SanitizePipeline> {
    let pipe = SANITIZE_PIPELINE
        .get_or_init(|| match SanitizePipeline::new(device) {
            Ok(p) => Some(p),
            Err(error) => {
                tracing::warn!(%error, "XeSS: could not create pre-XeSS HDR sanitizer pipeline; falling back to raw color");
                None
            }
        })
        .as_ref()?;
    // SAFETY: plain adapter identity query on the live host device.
    check_sanitize_adapter(pipe.luid, unsafe { device.GetAdapterLuid() })?;
    Some(pipe)
}

fn uav_store_supported(device: &ID3D12Device, format: DXGI_FORMAT) -> bool {
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: format, ..Default::default() };
    // SAFETY: plain query into a struct of its own size on a live device.
    let ok = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            (&raw mut support).cast(),
            std::mem::size_of_val(&support) as u32,
        )
    };
    ok.is_ok()
        && support.Support1.0 & D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0 != 0
        && support.Support2.0 & D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE.0 != 0
}

fn choose_sanitize_uav_format(device: &ID3D12Device, srv_fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    if srv_fmt == DXGI_FORMAT_R16G16B16A16_FLOAT || uav_store_supported(device, srv_fmt) {
        srv_fmt
    } else {
        DXGI_FORMAT_R16G16B16A16_FLOAT
    }
}

/// Cached per-`(width, height, format)` legacy-state UAV scratch texture owned by [`RuntimeState`].
/// Stays in `D3D12_RESOURCE_STATE_UNORDERED_ACCESS` between dispatches and drops cleanly when
/// the XeSS [`Runtime`] is recreated or input dimensions/format change.
struct SanitizeScratch {
    tex: ID3D12Resource,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl SanitizeScratch {
    fn allocate(device: &ID3D12Device, width: u32, height: u32, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut tex: Option<ID3D12Resource> = None;
        // SAFETY: valid default-heap 2D UAV texture created directly in UNORDERED_ACCESS.
        unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                None,
                &mut tex,
            )?;
        }
        let tex = tex.ok_or_else(windows::core::Error::empty)?;
        crate::hostmem::committed_tex(crate::hostmem::TextureCat::Xess, &heap, &tex);
        crate::residency::set_resource(device, &tex, crate::residency::Priority::Elevated);
        Ok(Self { tex, width, height, format })
    }
}

/// Records the pre-XeSS HDR sanitizer pass into `list`, returning the sanitized scratch texture
/// transitioned to `NON_PIXEL_SHADER_RESOURCE` (caller MUST call [`restore_sanitize_uav`] after
/// `xessD3D12Execute`), or `None` to fall back safely to the raw `color_tex`.
fn record_sanitize(
    list: &HostList,
    slot: &mut Option<SanitizeScratch>,
    color_tex: &ID3D12Resource,
    render: Size2,
    pre_exposure: f32,
) -> Option<ID3D12Resource> {
    if !sanitize_enabled() {
        return None;
    }
    let host = crate::host::host()?;
    let pipe = sanitize_pipeline(&host.device)?;
    // SAFETY: live D3D12 color texture resource.
    let desc = unsafe { color_tex.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.DepthOrArraySize != 1
        || desc.SampleDesc.Count != 1
    {
        return None;
    }
    let srv_fmt = hdr_srv_format(desc.Format)?;
    let tex_w = u32::try_from(desc.Width).ok()?;
    let tex_h = desc.Height;
    let (constants, groups) = sanitize_constants([render.x, render.y], [tex_w, tex_h], pre_exposure)?;
    let uav_fmt = choose_sanitize_uav_format(&host.device, srv_fmt);

    let needs_alloc = slot
        .as_ref()
        .is_none_or(|s| s.width != tex_w || s.height != tex_h || s.format != uav_fmt);
    if needs_alloc {
        match SanitizeScratch::allocate(&host.device, tex_w, tex_h, uav_fmt) {
            Ok(new_scratch) => {
                tracing::debug!(
                    size = format_args!("{tex_w}x{tex_h}"),
                    render = format_args!("{}x{}", render.x, render.y),
                    srv_format = srv_fmt.0,
                    uav_format = uav_fmt.0,
                    "XeSS: allocated pre-XeSS HDR sanitizer scratch texture"
                );
                *slot = Some(new_scratch);
            }
            Err(error) => {
                static WARNED: AtomicBool = AtomicBool::new(false);
                if !WARNED.swap(true, Relaxed) {
                    tracing::warn!(
                        %error,
                        tex_w,
                        tex_h,
                        format = uav_fmt.0,
                        "XeSS: pre-XeSS sanitizer scratch allocation failed; falling back to raw color (said once)"
                    );
                }
                return None;
            }
        }
    }

    let scratch = slot.as_ref()?;
    let (index, guard) = claim_sanitize_slot(&pipe.ring, list.id())?;
    let pair = index as u32 * 2;
    let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pipe.cpu + ((pair + at) * pipe.step) as usize };
    let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: pipe.gpu + u64::from(pair * pipe.step) };
    let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: srv_fmt,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: scratch.format,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 },
        },
    };

    list.keep(color_tex);
    list.keep(&scratch.tex);
    crate::cardzones::own(list, CARD_SANITIZE);
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("XeSS HDR sanitize ({}x{} inside {tex_w}x{tex_h})", constants[0], constants[1]));
    #[cfg(not(feature = "diagnostics"))]
    list.note_own("layer: XeSS HDR sanitize");

    // SAFETY: live device, open host list, valid descriptors in static ring heap, `color_tex`
    // in compute-readable state and `scratch.tex` in legacy UNORDERED_ACCESS state.
    unsafe {
        host.device.CreateShaderResourceView(color_tex, Some(&srv_desc), cpu(0));
        crate::shows::wrote(cpu(0), Some(color_tex), "as XeSS sanitizer's view of the HDR colour input");
        host.device.CreateUnorderedAccessView(&scratch.tex, None::<&ID3D12Resource>, Some(&uav_desc), cpu(1));
        crate::shows::wrote(cpu(1), Some(&scratch.tex), "as XeSS sanitizer's view of its scratch texture");
        let l = list.list();
        l.SetDescriptorHeaps(&[Some(pipe.views.clone())]);
        l.SetComputeRootSignature(&pipe.root);
        l.SetPipelineState(&pipe.pipeline);
        l.SetComputeRootDescriptorTable(0, gpu);
        l.SetComputeRoot32BitConstants(1, SANITIZE_CONSTANTS, constants.as_ptr().cast(), 0);
        l.Dispatch(groups[0], groups[1], 1);
        l.ResourceBarrier(&[crate::host::transition(
            &scratch.tex,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        )]);
    }
    // Keep the pair on the part that recorded the dispatch and transition.
    list.hold(Box::new(guard));
    Some(scratch.tex.clone())
}

fn restore_sanitize_uav(list: &HostList, tex: &ID3D12Resource) {
    // SAFETY: `tex` is our legacy-state scratch texture transitioned to NON_PIXEL_SHADER_RESOURCE
    // by `record_sanitize` and kept alive on `list`.
    unsafe {
        list.list().ResourceBarrier(&[crate::host::transition(
            tex,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )]);
    }
}

/// Bounded circuit breaker for healthy-device XeSS `-1000` (or other error)
/// recovery. Prevents unbounded `xessD3D12Init` rebuild thrash while still
/// permitting recovery from transient SDK errors on a verified healthy device.
const MAX_CONSECUTIVE_RECOVERIES: u32 = 3;
const MAX_TOTAL_RECOVERIES: u32 = 12;

#[derive(Default)]
struct RecoveryBreaker {
    consecutive: u32,
    total: u32,
    tripped: bool,
}

impl RecoveryBreaker {
    fn record_success(&mut self) {
        self.consecutive = 0;
    }

    fn try_recover(&mut self) -> bool {
        if self.tripped {
            return false;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        self.total = self.total.saturating_add(1);
        if self.consecutive > MAX_CONSECUTIVE_RECOVERIES || self.total > MAX_TOTAL_RECOVERIES {
            self.tripped = true;
            return false;
        }
        true
    }

    fn is_tripped(&self) -> bool {
        self.tripped
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecuteOutcome {
    Success,
    /// `GetDeviceRemovedReason() != S_OK`: route straight into device-loss
    /// handling; NEVER attempt recovery or return `FFX_OK_RC` (`14820`).
    DeviceRemoved(windows::core::HRESULT),
    /// Verified `GetDeviceRemovedReason() == S_OK` and circuit breaker allows recovery.
    HealthyRecoverable(i32),
    /// Verified `GetDeviceRemovedReason() == S_OK`, but recovery budget exhausted.
    BreakerTripped(i32),
}

/// Queries the raw `HRESULT` from `ID3D12Device::GetDeviceRemovedReason`
/// without `windows-rs` collapsing positive non-`S_OK` codes (like `S_FALSE`)
/// into `Ok(())`, so only exact `S_OK` (`0`) is treated as a healthy device.
fn raw_device_removed_reason(device: &ID3D12Device) -> windows::core::HRESULT {
    // SAFETY: `device` is a live `ID3D12Device` COM interface pointer.
    unsafe { (Interface::vtable(device).GetDeviceRemovedReason)(device.as_raw()) }
}

/// Fail-closed device-removal reason: missing host device is treated as removed.
fn device_removed_reason_for(reason: Option<windows::core::HRESULT>) -> windows::core::HRESULT {
    reason.unwrap_or(DXGI_ERROR_DEVICE_REMOVED)
}

fn host_device_removed_reason() -> windows::core::HRESULT {
    device_removed_reason_for(crate::host::host().map(|h| raw_device_removed_reason(&h.device)))
}

fn classify_execute_result(
    result: i32,
    device_removed_reason: windows::core::HRESULT,
    breaker: &mut RecoveryBreaker,
) -> ExecuteOutcome {
    if result == SUCCESS {
        breaker.record_success();
        return ExecuteOutcome::Success;
    }
    // Exact `S_OK` check: any non-S_OK HRESULT (including S_FALSE or DXGI removal)
    // routes straight into device-loss handling.
    if device_removed_reason != S_OK {
        return ExecuteOutcome::DeviceRemoved(device_removed_reason);
    }
    if breaker.try_recover() {
        ExecuteOutcome::HealthyRecoverable(result)
    } else {
        ExecuteOutcome::BreakerTripped(result)
    }
}

/// Checks whether an existing XeSS runtime with `runtime_flags` can serve a
/// dispatch requesting `requested_flags` without rebuilding. A runtime
/// initialized with `FLAG_RESPONSIVE_PIXEL_MASK` safely accepts a NULL
/// responsive mask on frames where the reactive mask flickers absent
/// (`xess.rs:1434` rebuild thrash fix).
fn flags_compatible(runtime_flags: u32, requested_flags: u32) -> bool {
    runtime_flags == requested_flags
        || runtime_flags == (requested_flags | FLAG_RESPONSIVE_PIXEL_MASK)
}

/// Owns a raw `xess_context_handle_t` and its COM dependencies (pipeline
/// library + D3D12 device). Destroyed **exactly once** on the dedicated XeSS
/// owning thread, strictly after `crate::host::retire` confirms all referencing
/// GPU fences have completed.
struct OwnedContext {
    handle: XessContext,
    destroy: DestroyContextFn,
    /// Kept alive until after `destroy(handle)` completes on the owning thread.
    pso_cache: Option<PipelineCache>,
    device: Option<ID3D12Device>,
}

// SAFETY: handle and COM dependencies are sent strictly to the owning XeSS SDK thread for drop.
unsafe impl Send for OwnedContext {}

impl Drop for OwnedContext {
    fn drop(&mut self) {
        let ctx = std::mem::replace(&mut self.handle, null_mut());
        if !ctx.is_null() {
            let ctx_addr = ctx as usize;
            let destroy = self.destroy;
            let pso_cache = self.pso_cache.take();
            let device = self.device.take();
            let run_destroy = move || {
                // Keep COM dependencies alive until after `xessDestroyContext` completes.
                let _pso_cache = pso_cache;
                let _device = device;
                // SAFETY: created by `xessD3D12CreateContext`, with all referencing GPU work retired.
                let code = unsafe { destroy(ctx_addr as XessContext) };
                if code != SUCCESS {
                    tracing::warn!(code, "XeSS: xessDestroyContext failed");
                }
                DESTROYED.fetch_add(1, Relaxed);
            };
            match sdk_worker() {
                Ok(worker) => worker.send(run_destroy),
                Err(_) => run_destroy(),
            }
        }
    }
}

struct RuntimeState {
    context: XessContext,
    velocity_scale: Option<[f32; 2]>,
    exposure_multiplier: Option<f32>,
    had_nonzero_jitter: bool,
    /// Latched when a dispatch that needed a history reset did not complete
    /// (`Execute` skipped or failed), so the next valid dispatch still resets history.
    pending_history_reset: bool,
    /// Set to `true` under `state` mutex on any failed `xessD3D12Execute` or SDK
    /// worker abort so no concurrent caller holding an `Arc<Runtime>` can execute
    /// on a broken handle.
    invalidated: bool,
    history_rules: crate::historyrules::HistoryRules,
    sanitizer: Option<SanitizeScratch>,
    contract_tracker: InputContractTracker,
}

/// An initialized XeSS D3D12 context. Held by `Arc` inside both [`Context`] and
/// every host command list that recorded an execution of it (`list.hold(...)`
/// armed BEFORE `xessD3D12Execute`), and retired through [`crate::host::retire`]
/// on final `Arc` drop so `xessDestroyContext` only runs after all referencing
/// GPU fences — including failed Execute and recorded-but-unsubmitted lists —
/// have completed (`#2246`).
struct Runtime {
    state: Mutex<RuntimeState>,
    output: Size2,
    flags: u32,
    range: (Size2, Size2),
    quality: i32,
    candidates: Vec<(i32, &'static str, Size2, Size2, Size2)>,
    owned: Mutex<Option<OwnedContext>>,
}

// SAFETY: XeSS context handle is accessed strictly under `state` mutex and on the owning SDK thread.
unsafe impl Send for Runtime {}
// SAFETY: as above.
unsafe impl Sync for Runtime {}

impl Drop for Runtime {
    fn drop(&mut self) {
        let owned = self.owned.get_mut().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(owned) = owned {
            crate::host::retire(owned);
        }
    }
}

impl Runtime {
    fn fits(&self, output: Size2, render: Size2, flags: u32) -> bool {
        if self.output != output
            || !flags_compatible(self.flags, flags)
            || !(self.range.0.x..=self.range.1.x).contains(&render.x)
            || !(self.range.0.y..=self.range.1.y).contains(&render.y)
        {
            return false;
        }
        // Refresh tier selection on explicit scale/preset changes even when
        // SDK `[min..=max]` ranges overlap across adjacent presets.
        pick_closest_quality(render, &self.candidates)
            .is_some_and(|(q, _, _, _)| q == self.quality)
    }
}

/// The XeSS side of a FidelityFX upscale context created by the title.
pub(crate) struct Context {
    runtime: Mutex<Option<Arc<Runtime>>>,
    refused: Mutex<Option<(Size2, Size2, u32)>>,
    recovery: Mutex<RecoveryBreaker>,
}

/// Creates a lazy XeSS context for `ffxCreateContext`.
pub(crate) fn create(_desc: *const u8) -> (Context, u32) {
    let code = if ready() { ffx::OK } else { ffx::ERROR };
    (
        Context {
            runtime: Mutex::new(None),
            refused: Mutex::new(None),
            recovery: Mutex::new(RecoveryBreaker::default()),
        },
        code,
    )
}

fn once_failed(what: &str, code: i32) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            code,
            "XeSS: a call failed; the title's upscaled picture is not written (said once; counted)"
        );
    }
}

fn make_runtime(api: &'static Api, output: Size2, render: Size2, flags: u32) -> Result<Arc<Runtime>, String> {
    let host = crate::host::host().ok_or_else(|| "no host D3D12 device".to_owned())?;
    let worker = sdk_worker()?;
    let device = host.device.clone();
    let jitter_scale = env_pair("LARP_XESS_JITTER");
    let pso_cache = open_pipeline_library(&device);
    let device_for_worker = device.clone();
    let (ctx_addr, quality, mode_name, range, optimal, candidates, pso_cache, init_ms) =
        worker.call(move || -> Result<_, String> {
            let mut context: XessContext = null_mut();
            // SAFETY: live D3D12 device and valid out pointer, executed on owning SDK thread.
            let code = unsafe { (api.create_context)(device_for_worker.as_raw(), &mut context) };
            if code != SUCCESS || context.is_null() {
                return Err(format!("xessD3D12CreateContext failed ({code})"));
            }
            let mut candidates = Vec::with_capacity(QUALITIES.len());
            for (quality, name) in QUALITIES {
                let (mut opt, mut min, mut max) = (Size2::default(), Size2::default(), Size2::default());
                // SAFETY: live XeSS context and valid pointers on owning SDK thread.
                let r = unsafe { (api.optimal_input)(context, &output, quality, &mut opt, &mut min, &mut max) };
                if r == SUCCESS && valid_quality_range(output, opt, min, max) {
                    candidates.push((quality, name, opt, min, max));
                } else if r == SUCCESS {
                    tracing::warn!(
                        mode = name,
                        output = format_args!("{}x{}", output.x, output.y),
                        opt = format_args!("{}x{}", opt.x, opt.y),
                        min = format_args!("{}x{}", min.x, min.y),
                        max = format_args!("{}x{}", max.x, max.y),
                        "XeSS: ignoring invalid SDK optimal/min/max bounds"
                    );
                }
            }
            let Some((quality, mode_name, range, optimal)) = pick_closest_quality(render, &candidates) else {
                // SAFETY: context created above on this owning thread.
                unsafe { (api.destroy_context)(context) };
                return Err(format!(
                    "no XeSS quality preset accepts {}x{} -> {}x{}",
                    render.x, render.y, output.x, output.y
                ));
            };
            let mut pso_cache = pso_cache;
            let mut params = InitParams {
                output,
                quality,
                flags,
                creation_node_mask: 0,
                visible_node_mask: 0,
                temp_buffer_heap: null_mut(),
                buffer_heap_offset: 0,
                temp_texture_heap: null_mut(),
                texture_heap_offset: 0,
                pipeline_library: pso_cache.as_ref().map_or(null_mut(), |(c, _, _)| c.lib.as_raw()),
            };
            let init_started = std::time::Instant::now();
            // SAFETY: live XeSS context and valid InitParams (and pipeline_library if non-null).
            let mut code = unsafe { (api.init)(context, &params) };
            if code != SUCCESS && !params.pipeline_library.is_null() {
                // Check GetDeviceRemovedReason BEFORE retrying Init without cache:
                // never retry Init on a removed/hung GPU device.
                let reason = raw_device_removed_reason(&device_for_worker);
                if reason != S_OK {
                    // SAFETY: context created above on this owning thread.
                    unsafe { (api.destroy_context)(context) };
                    return Err(format!(
                        "xessD3D12Init failed ({code}) on a removed host GPU device ({reason})"
                    ));
                }
                tracing::warn!(code, "XeSS: xessD3D12Init failed with pipeline library; retrying without cache");
                pso_cache = None;
                params.pipeline_library = null_mut();
                // SAFETY: live XeSS context and valid InitParams.
                code = unsafe { (api.init)(context, &params) };
            }
            if code != SUCCESS {
                // SAFETY: context created above on this owning thread.
                unsafe { (api.destroy_context)(context) };
                return Err(format!("xessD3D12Init failed ({code})"));
            }
            let init_ms = init_started.elapsed().as_millis() as u64;
            // SAFETY: initialized XeSS context on this owning thread.
            let jitter_code = unsafe { (api.set_jitter_scale)(context, jitter_scale[0], jitter_scale[1]) };
            if jitter_code != SUCCESS {
                // SAFETY: context created above on this owning thread.
                unsafe { (api.destroy_context)(context) };
                return Err(format!("xessSetJitterScale failed ({jitter_code})"));
            }
            Ok((
                context as usize,
                quality,
                mode_name,
                range,
                optimal,
                candidates,
                pso_cache,
                init_ms,
            ))
        })??;
    let context = ctx_addr as XessContext;
    let cached_pso_bytes = pso_cache.as_ref().map_or(0, |(_, _, loaded)| *loaded);
    if let Some((ref cache, Some(ref path), loaded_len)) = pso_cache {
        save_pipeline_library(&cache.lib, path, loaded_len);
    }
    CREATED.fetch_add(1, Relaxed);
    tracing::info!(
        version = VERSION.get().map_or("unknown", String::as_str),
        render = format_args!("{}x{}", render.x, render.y),
        output = format_args!("{}x{}", output.x, output.y),
        mode = mode_name,
        quality,
        optimal = format_args!("{}x{}", optimal.x, optimal.y),
        min = format_args!("{}x{}", range.0.x, range.0.y),
        max = format_args!("{}x{}", range.1.x, range.1.y),
        flags = format_args!("{flags:#x}"),
        init_ms,
        cached_pso_bytes,
        "XeSS: Super Resolution context initialized"
    );
    Ok(Arc::new(Runtime {
        state: Mutex::new(RuntimeState {
            context,
            velocity_scale: None,
            exposure_multiplier: None,
            had_nonzero_jitter: false,
            pending_history_reset: false,
            invalidated: false,
            history_rules: crate::historyrules::HistoryRules::default(),
            sanitizer: None,
            contract_tracker: InputContractTracker::default(),
        }),
        output,
        flags,
        range,
        quality,
        candidates,
        owned: Mutex::new(Some(OwnedContext {
            handle: context,
            destroy: api.destroy_context,
            pso_cache: pso_cache.map(|(c, _, _)| c),
            device: Some(device),
        })),
    }))
}

fn recover_sample(at: u32, source: u32, dest: u32) -> u32 {
    (2 * at + 1) * source / (2 * dest)
}

fn tex_loc(tex: &ID3D12Resource) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: non-owning COM pointer for the immediate copy; caller pins `tex` on `list`.
        pResource: unsafe { std::mem::transmute_copy(tex) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    }
}

/// Healthy-device fallback copy (`COLOR -> OUTPUT`) after a failed
/// `xessD3D12Execute` (`-1000` on `GetDeviceRemovedReason() == S_OK`).
/// Caller has already ordered any partial UAV writes on `OUTPUT` and keeps
/// `COLOR` in `COMPUTE_READ` and `OUTPUT` in `UNORDERED_ACCESS`.
fn recover_output_copy(
    list: &HostList,
    color_guest: This,
    output_guest: This,
    color: Option<&ID3D12Resource>,
    output: Option<&ID3D12Resource>,
    [w, h]: [u32; 2],
    [ow, oh]: [u32; 2],
) -> Result<(), &'static str> {
    if [w, h, ow, oh].into_iter().any(|v| v == 0 || v > 16_384) {
        return Err("invalid recovery bounds");
    }
    if color_guest.is_null() || output_guest.is_null() || color_guest == output_guest {
        return Err("missing or aliased recovery surfaces");
    }
    let (Some(src), Some(dst)) = (color, output) else {
        return Err("missing host recovery texture");
    };
    if src == dst {
        return Err("aliased host recovery texture");
    }
    // SAFETY: live D3D12 resources held on `list`.
    let (sd, dd) = unsafe { (src.GetDesc(), dst.GetDesc()) };
    if sd.Format != dd.Format
        || sd.SampleDesc.Count != 1
        || dd.SampleDesc.Count != 1
        || u64::from(w) > sd.Width
        || h > sd.Height
        || u64::from(ow) > dd.Width
        || oh > dd.Height
    {
        return Err("incompatible recovery texture shape or format");
    }
    let compute_read = legacy_state(ffx::STATE_COMPUTE_READ);
    let uav = legacy_state(ffx::STATE_UNORDERED_ACCESS);
    let copy_src = D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32;
    let copy_dst = D3D12_RESOURCE_STATE_COPY_DEST.0 as u32;
    crate::barriers::title_transition(list, color_guest as usize, u32::MAX, compute_read, copy_src);
    crate::barriers::title_transition(list, output_guest as usize, u32::MAX, uav, copy_dst);
    let from = tex_loc(src);
    let to = tex_loc(dst);
    let cmd = list.list();
    let res = if [w, h] == [ow, oh] {
        let rect = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        // SAFETY: checked single-sample bounds and matching formats.
        unsafe { cmd.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&rect)) };
        Ok(())
    } else {
        let scratch_desc = D3D12_RESOURCE_DESC {
            Alignment: 0,
            Width: u64::from(ow),
            Height: h,
            MipLevels: 1,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..dd
        };
        if let Some(scratch) = crate::dlssfg::texture(&scratch_desc, D3D12_RESOURCE_STATE_COPY_DEST) {
            list.keep(&scratch);
            let middle = tex_loc(&scratch);
            // SAFETY: checked single-sample subresource-0 regions; private legacy-state scratch.
            unsafe {
                for x in 0..ow {
                    let left = recover_sample(x, w, ow);
                    let col = D3D12_BOX { left, top: 0, front: 0, right: left + 1, bottom: h, back: 1 };
                    cmd.CopyTextureRegion(&middle, x, 0, 0, &from, Some(&col));
                }
                cmd.ResourceBarrier(&[crate::host::transition(
                    &scratch,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                for y in 0..oh {
                    let top = recover_sample(y, h, oh);
                    let row = D3D12_BOX { left: 0, top, front: 0, right: ow, bottom: top + 1, back: 1 };
                    cmd.CopyTextureRegion(&to, 0, y, 0, &middle, Some(&row));
                }
            }
            Ok(())
        } else {
            Err("recovery scratch allocation failed")
        }
    };
    crate::barriers::title_transition(list, color_guest as usize, u32::MAX, copy_src, compute_read);
    crate::barriers::title_transition(list, output_guest as usize, u32::MAX, copy_dst, uav);
    res
}

/// Locks `runtime.state` if the runtime is still valid. If a prior failed
/// `xessD3D12Execute` invalidated it, drops the lock, evicts `ctx.runtime`
/// when it still points to this exact `Arc<Runtime>`, increments `SKIPPED`,
/// and returns `None` so `dispatch` falls through to barrier rollback.
fn try_lock_valid_runtime<'a>(
    ctx: &Context,
    runtime: &'a Arc<Runtime>,
) -> Option<std::sync::MutexGuard<'a, RuntimeState>> {
    let xess_state = runtime.state.lock().unwrap_or_else(|e| e.into_inner());
    if xess_state.invalidated {
        drop(xess_state);
        let mut slot = ctx.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, runtime)) {
            let _ = slot.take();
        }
        SKIPPED.fetch_add(1, Relaxed);
        None
    } else {
        Some(xess_state)
    }
}

/// Runs the `exec_result == None` exit path of `dispatch`: executes the copy
/// fallback when the recovery breaker is tripped and all required inputs exist,
/// then rolls back every barrier recorded in `moved`.
fn finish_unexecuted_dispatch(
    ctx: &Context,
    missing_empty: bool,
    moved: &[(usize, u32, u32)],
    mut copy_fallback: impl FnMut() -> bool,
    mut transition: impl FnMut(usize, u32, u32),
) -> u32 {
    let mut code = ffx::ERROR;
    let tripped = ctx.recovery.lock().unwrap_or_else(|e| e.into_inner()).is_tripped();
    if tripped && missing_empty && copy_fallback() {
        code = ffx::OK;
    }
    for &(i, from, to) in moved {
        transition(i, to, from);
    }
    code
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetterOutcome {
    NotAttempted,
    Succeeded,
    Failed(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DispatchStepOutcome {
    vel: SetterOutcome,
    exp: SetterOutcome,
    execute: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RuntimeDispatchResult {
    code: i32,
    failed_what: &'static str,
    executed: bool,
    invalidated: bool,
}

/// Runs only the needed XeSS setters and then `execute`, stopping immediately
/// on the first setter failure so `execute` never runs with stale state.
fn run_setters_and_execute(
    update_vel: Option<[f32; 2]>,
    update_exp: Option<f32>,
    mut set_vel: impl FnMut(f32, f32) -> i32,
    mut set_exp: impl FnMut(f32) -> i32,
    mut execute: impl FnMut() -> i32,
) -> DispatchStepOutcome {
    let vel = match update_vel {
        Some([vx, vy]) => {
            let rc = set_vel(vx, vy);
            if rc == SUCCESS {
                SetterOutcome::Succeeded
            } else {
                return DispatchStepOutcome {
                    vel: SetterOutcome::Failed(rc),
                    exp: SetterOutcome::NotAttempted,
                    execute: None,
                };
            }
        }
        None => SetterOutcome::NotAttempted,
    };
    let exp = match update_exp {
        Some(em) => {
            let rc = set_exp(em);
            if rc == SUCCESS {
                SetterOutcome::Succeeded
            } else {
                return DispatchStepOutcome {
                    vel,
                    exp: SetterOutcome::Failed(rc),
                    execute: None,
                };
            }
        }
        None => SetterOutcome::NotAttempted,
    };
    let rc = execute();
    DispatchStepOutcome {
        vel,
        exp,
        execute: Some(rc),
    }
}

/// Executes one XeSS dispatch step under `runtime.state`: previews history
/// rules without mutating upfront, updates each cached setter independently
/// ONLY on `SUCCESS`, invalidates failed or uncertain cache entries, preserves
/// pending history resets on failure, and invalidates the runtime on failed
/// `Execute` or worker abort.
fn execute_locked_runtime(
    xess_state: &mut RuntimeState,
    vel_scale: [f32; 2],
    exp_mul: Option<f32>,
    jitter: [f32; 2],
    title_reset: bool,
    run_step: impl FnOnce(Option<[f32; 2]>, Option<f32>, bool) -> Result<DispatchStepOutcome, ()>,
) -> RuntimeDispatchResult {
    let mut next_had_nonzero_jitter = xess_state.had_nonzero_jitter;
    let pending_history = xess_state.history_rules.preview(jitter, title_reset);
    let reset_requested =
        title_reset || pending_history.why().is_some() || xess_state.pending_history_reset;
    let reset_history =
        compute_reset_history(reset_requested, jitter, &mut next_had_nonzero_jitter);
    let update_vel = if xess_state.velocity_scale != Some(vel_scale) {
        Some(vel_scale)
    } else {
        None
    };
    let update_exp = exp_mul.filter(|&em| xess_state.exposure_multiplier != Some(em));

    match run_step(update_vel, update_exp, reset_history) {
        Ok(outcome) => {
            match outcome.vel {
                SetterOutcome::Succeeded => {
                    if let Some(vel) = update_vel {
                        xess_state.velocity_scale = Some(vel);
                    }
                }
                SetterOutcome::Failed(_) => {
                    xess_state.velocity_scale = None;
                }
                SetterOutcome::NotAttempted => {}
            }
            match outcome.exp {
                SetterOutcome::Succeeded => {
                    if let Some(em) = update_exp {
                        xess_state.exposure_multiplier = Some(em);
                    }
                }
                SetterOutcome::Failed(_) => {
                    xess_state.exposure_multiplier = None;
                }
                SetterOutcome::NotAttempted => {}
            }
            match (outcome.vel, outcome.exp, outcome.execute) {
                (SetterOutcome::Failed(rc), _, _) => {
                    if reset_history {
                        xess_state.pending_history_reset = true;
                    }
                    RuntimeDispatchResult {
                        code: rc,
                        failed_what: "xessSetVelocityScale",
                        executed: false,
                        invalidated: false,
                    }
                }
                (_, SetterOutcome::Failed(rc), _) => {
                    if reset_history {
                        xess_state.pending_history_reset = true;
                    }
                    RuntimeDispatchResult {
                        code: rc,
                        failed_what: "xessSetExposureMultiplier",
                        executed: false,
                        invalidated: false,
                    }
                }
                (_, _, Some(SUCCESS)) => {
                    xess_state.had_nonzero_jitter = next_had_nonzero_jitter;
                    xess_state.pending_history_reset = false;
                    xess_state.history_rules.commit(pending_history);
                    RuntimeDispatchResult {
                        code: SUCCESS,
                        failed_what: "",
                        executed: true,
                        invalidated: false,
                    }
                }
                (_, _, Some(rc)) => {
                    if reset_history {
                        xess_state.pending_history_reset = true;
                    }
                    // Invalidate the failed runtime UNDER the execution mutex before releasing lock
                    // so no concurrent caller can reuse this broken handle.
                    xess_state.invalidated = true;
                    RuntimeDispatchResult {
                        code: rc,
                        failed_what: "xessD3D12Execute",
                        executed: true,
                        invalidated: true,
                    }
                }
                (_, _, None) => {
                    if update_vel.is_some() {
                        xess_state.velocity_scale = None;
                    }
                    if update_exp.is_some() {
                        xess_state.exposure_multiplier = None;
                    }
                    if reset_history {
                        xess_state.pending_history_reset = true;
                    }
                    xess_state.invalidated = true;
                    RuntimeDispatchResult {
                        code: -1000,
                        failed_what: "xessD3D12Execute",
                        executed: false,
                        invalidated: true,
                    }
                }
            }
        }
        Err(()) => {
            // Worker panicked or exited mid-call: any attempted setter's SDK state is uncertain.
            if update_vel.is_some() {
                xess_state.velocity_scale = None;
            }
            if update_exp.is_some() {
                xess_state.exposure_multiplier = None;
            }
            if reset_history {
                xess_state.pending_history_reset = true;
            }
            xess_state.invalidated = true;
            RuntimeDispatchResult {
                code: -1000,
                failed_what: "XeSS SDK worker",
                executed: false,
                invalidated: true,
            }
        }
    }
}

/// Latches `pending_history_reset` on the active runtime (if any) when a
/// dispatch with `title.reset != 0` is rejected before executing.
fn preserve_pending_reset(ctx: &Context, title_reset: bool) {
    if !title_reset {
        return;
    }
    if let Some(runtime) = ctx.runtime.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        runtime.state.lock().unwrap_or_else(|e| e.into_inner()).pending_history_reset = true;
    }
}

/// `ffxDispatch` on a XeSS context: records `xessD3D12Execute` into the title's
/// host command list, runs optional [`crate::sharpen`], and notifies frame
/// generation ([`crate::dlssfg::dispatched`]).
pub(crate) fn dispatch(ctx: &Context, ctx_flags: u32, desc: *const u8, title_list: This) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: XeSS dispatch");
    let Some(api) = api() else { return ffx::ERROR };
    // SAFETY: the title's `ffxDispatchDescUpscale`.
    let title = unsafe { desc.cast::<DispatchUpscale>().read_unaligned() };
    if !valid_dispatch_extents(title.render, title.upscale) {
        preserve_pending_reset(ctx, title.reset != 0);
        SKIPPED.fetch_add(1, Relaxed);
        static SAID_EXTENTS: AtomicBool = AtomicBool::new(false);
        if !SAID_EXTENTS.swap(true, Relaxed) {
            tracing::warn!(
                render = ?title.render,
                upscale = ?title.upscale,
                "XeSS: rejecting dispatch with invalid render/upscale extents before work (said once; counted)"
            );
        }
        return ffx::ERROR;
    }
    let mv_mul = env_pair("LARP_XESS_MV");
    let Some([sx, sy]) = resolve_velocity_scale(title.vectors_scale, mv_mul) else {
        preserve_pending_reset(ctx, title.reset != 0);
        SKIPPED.fetch_add(1, Relaxed);
        static SAID_VEL_SCALE: AtomicBool = AtomicBool::new(false);
        if !SAID_VEL_SCALE.swap(true, Relaxed) {
            tracing::warn!(
                vectors_scale = ?title.vectors_scale,
                mv_mul = ?mv_mul,
                "XeSS: rejecting dispatch with non-finite velocity scale before SDK entry (said once; counted)"
            );
        }
        return ffx::ERROR;
    };
    let mut code = ffx::ERROR;
    let mut ran = false;
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        let mode = reactive_mode();
        let named = title.resources.map(|r| r.resource as This);
        let render = Size2 { x: title.render[0], y: title.render[1] };
        let selected_mask_slot = select_responsive_mask(
            mode,
            render,
            [
                (REACTIVE, title.resources[REACTIVE], crate::resource::host_resource(named[REACTIVE])),
                (COMPOSITION, title.resources[COMPOSITION], crate::resource::host_resource(named[COMPOSITION])),
            ],
            |res, render| {
                // SAFETY: `res` is a live host D3D12 resource returned by `host_resource`.
                let desc = unsafe { res.GetDesc() };
                is_valid_responsive_mask_desc(&desc, render)
            },
        )
        .map(|(slot, _)| slot);
        let needs = |i: usize| if i == OUTPUT { ffx::STATE_UNORDERED_ACCESS } else { ffx::STATE_COMPUTE_READ };
        let moved: Vec<(usize, u32, u32)> = USED_SLOTS
            .into_iter()
            .chain(selected_mask_slot)
            .filter(|&i| !named[i].is_null() && crate::resource::host_side(named[i]).is_some())
            .filter(|&i| title.resources[i].state & needs(i) == 0)
            .map(|i| (i, legacy_state(title.resources[i].state), legacy_state(needs(i))))
            .collect();
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, from, to);
        }
        let host: [Option<&ID3D12Resource>; 7] = std::array::from_fn(|i| match i {
            OUTPUT => crate::dlss::output_resource(list, named[i]),
            COLOR | DEPTH | MOTION | EXPOSURE => crate::dlss::input_resource(list, named[i]),
            REACTIVE | COMPOSITION if selected_mask_slot == Some(i) => crate::dlss::input_resource(list, named[i]),
            _ => None,
        });
        let responsive_mask = selected_mask_slot.and_then(|slot| host[slot]);
        let missing: Vec<usize> = REQUIRED.into_iter().filter(|&i| host[i].is_none()).collect();
        let mut exec_result: Option<(RuntimeDispatchResult, Arc<Runtime>, *mut c_void)> = None;
        if missing.is_empty() {
            let output = Size2 { x: title.upscale[0], y: title.upscale[1] };
            crate::mip_bias::set_scale(render.x, render.y, output.x, output.y);
            crate::mip_bias::set_xess_upscaling(
                crate::mip_bias::ratio_from_dims(render.x, render.y, output.x, output.y).is_some(),
            );
            let has_exposure = host[EXPOSURE].is_some() && (ctx_flags & FFX_AUTO_EXPOSURE == 0);
            let has_reactive = mode != ReactiveMode::Off && responsive_mask.is_some();
            let flags = flags_of(ctx_flags, has_exposure, has_reactive);
            static LOGGED_REACTIVE: AtomicBool = AtomicBool::new(false);
            if !LOGGED_REACTIVE.swap(true, Relaxed) {
                let mask_desc = |slot: usize| -> Option<(DXGI_FORMAT, u64, u32, u16)> {
                    if named[slot].is_null() {
                        return None;
                    }
                    let res = crate::resource::host_resource(named[slot])?;
                    // SAFETY: `res` is a live host D3D12 resource returned by `host_resource`.
                    let d = unsafe { res.GetDesc() };
                    Some((d.Format, d.Width, d.Height, d.DepthOrArraySize))
                };
                tracing::info!(
                    reactive_mode = ?mode,
                    reactive_enabled = mode != ReactiveMode::Off,
                    reactive_title_null = named[REACTIVE].is_null(),
                    composition_title_null = named[COMPOSITION].is_null(),
                    reactive_desc = ?mask_desc(REACTIVE),
                    composition_desc = ?mask_desc(COMPOSITION),
                    render = ?(render.x, render.y),
                    reactive_slot = ?selected_mask_slot,
                    reactive_has_host = responsive_mask.is_some(),
                    flags = format_args!("{flags:#x}"),
                    "XeSS: first dispatch input flags"
                );
            }
            let breaker_tripped = ctx.recovery.lock().unwrap_or_else(|e| e.into_inner()).is_tripped();
            let (runtime, old) = if breaker_tripped {
                (None, None)
            } else {
                let mut slot = ctx.runtime.lock().unwrap_or_else(|e| e.into_inner());
                let mut refused = ctx.refused.lock().unwrap_or_else(|e| e.into_inner());
                let asked = (output, render, flags);
                if slot.as_ref().is_some_and(|r| r.fits(output, render, flags)) {
                    (slot.clone(), None)
                } else if *refused == Some(asked) {
                    (None, None)
                } else {
                    match make_runtime(api, output, render, flags) {
                        Ok(made) => {
                            *refused = None;
                            let old = slot.replace(made.clone());
                            (Some(made), old)
                        }
                        Err(why) => {
                            // Fail closed on missing or removed host device: never cache refusal on a dead device.
                            let reason = host_device_removed_reason();
                            if reason != S_OK {
                                drop(refused);
                                drop(slot);
                                crate::host::fail(format_args!(
                                    "XeSS context init failed ({why}) on a missing or removed host GPU device ({reason})"
                                ));
                            }
                            *refused = Some(asked);
                            FAILED.fetch_add(1, Relaxed);
                            tracing::warn!("XeSS: {why}");
                            (None, None)
                        }
                    }
                }
            };
            // `Runtime::drop` retires `OwnedContext` through `host::retire` once the last
            // list referencing `old` retires, so dropping `old` here never destroys live handles.
            drop(old);
            if let Some(runtime) = runtime {
                // Pin `Arc<Runtime>` on `list` BEFORE calling `xessD3D12Execute` so failed
                // Execute and recorded-but-unsubmitted lists keep the handle alive (`#2246`).
                list.hold(Box::new(Arc::clone(&runtime)));
                let raw = |i: usize| host[i].map_or(null_mut(), ID3D12Resource::as_raw);
                let out_raw = raw(OUTPUT);
                let exp_mul = exposure_multiplier_for(runtime.flags, title.pre_exposure, pre_exposure_override());
                let executed = if let Some(mut xess_state) = try_lock_valid_runtime(ctx, &runtime) {
                    let sanitized = host[COLOR].and_then(|color_tex| {
                        record_sanitize(list, &mut xess_state.sanitizer, color_tex, render, title.pre_exposure)
                    });
                    // SAFETY: `host[COLOR]` is a live D3D12 texture resource when present.
                    let input_format = host[COLOR].map_or(0, |tex| unsafe { tex.GetDesc().Format.0 });
                    if xess_state.contract_tracker.should_log(InputContract::new(
                        ctx_flags,
                        has_exposure,
                        input_format,
                        flags,
                        title.pre_exposure,
                        exp_mul,
                        sanitized.is_some(),
                    )) {
                        tracing::info!(
                            "XeSS: input contract ctx_flags={:#x} hdr={} ffx_auto_exp={} has_exposure={} input_format={} xess_flags={:#x} pre_exposure={:.6} exposure_mult={:.6} sanitize={}",
                            ctx_flags,
                            ctx_flags & FFX_HDR != 0,
                            ctx_flags & FFX_AUTO_EXPOSURE != 0,
                            has_exposure,
                            input_format,
                            flags,
                            title.pre_exposure,
                            exp_mul,
                            sanitized.is_some(),
                        );
                    }
                    let color_raw = sanitized.as_ref().map_or_else(|| raw(COLOR), ID3D12Resource::as_raw);
                    let mut params = ExecuteParams {
                        color: color_raw,
                        velocity: raw(MOTION),
                        depth: raw(DEPTH),
                        exposure_scale: if runtime.flags & FLAG_EXPOSURE_SCALE_TEXTURE != 0 { raw(EXPOSURE) } else { null_mut() },
                        responsive_mask: responsive_mask.map_or(null_mut(), ID3D12Resource::as_raw),
                        output: out_raw,
                        jitter_x: title.jitter[0],
                        jitter_y: title.jitter[1],
                        exposure_scale_value: 1.0,
                        reset_history: 0,
                        input_width: render.x,
                        input_height: render.y,
                        input_color_base: Size2::default(),
                        input_motion_vector_base: Size2::default(),
                        input_depth_base: Size2::default(),
                        input_responsive_mask_base: Size2::default(),
                        reserved0: Size2::default(),
                        output_color_base: Size2::default(),
                        descriptor_heap: null_mut(),
                        descriptor_heap_offset: 0,
                    };
                    crate::cardzones::own(list, CARD_UPSCALING);
                    let cmd_raw = list.list().as_raw();
                    let ctx_addr = xess_state.context as usize;
                    let cmd_addr = cmd_raw as usize;
                    let exp_mul_opt = api.set_exposure_multiplier.map(|_| exp_mul);
                    let step = execute_locked_runtime(
                        &mut xess_state,
                        [sx, sy],
                        exp_mul_opt,
                        title.jitter,
                        title.reset != 0,
                        |update_vel, update_exp, reset_history| {
                            params.reset_history = u32::from(reset_history);
                            let params_addr = (&params as *const ExecuteParams) as usize;
                            // Execute strictly on the owning XeSS SDK thread; wait synchronously so
                            // `cmd_raw` and `params` remain valid for the entire call.
                            sdk_worker()
                                .map_err(|_| ())?
                                .call(move || {
                                    // SAFETY: initialized XeSS context, open host list, live resources in required states;
                                    // caller holds `runtime.state` mutex and waits synchronously.
                                    unsafe {
                                        let ctx_ptr = ctx_addr as XessContext;
                                        run_setters_and_execute(
                                            update_vel,
                                            update_exp,
                                            |vx, vy| (api.set_velocity_scale)(ctx_ptr, vx, vy),
                                            |em| match api.set_exposure_multiplier {
                                                Some(set_exp) => set_exp(ctx_ptr, em),
                                                None => SUCCESS,
                                            },
                                            || (api.execute)(ctx_ptr, cmd_addr as *mut c_void, params_addr as *const ExecuteParams),
                                        )
                                    }
                                })
                                .map_err(|_| ())
                        },
                    );
                    if let Some(ref tex) = sanitized {
                        restore_sanitize_uav(list, tex);
                    }
                    Some(step)
                } else {
                    None
                };
                if let Some(step) = executed {
                    let _ = runtime.quality;
                    exec_result = Some((step, runtime, out_raw));
                }
            }
        } else {
            preserve_pending_reset(ctx, title.reset != 0);
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    missing = ?missing,
                    render = ?title.render,
                    upscale = ?title.upscale,
                    "XeSS: a dispatch recorded nothing; a required resource has no host copy or size is zero (said once; counted)"
                );
            }
        }
        let Some((step, runtime, out_raw)) = exec_result else {
            code = finish_unexecuted_dispatch(
                ctx,
                missing.is_empty(),
                &moved,
                || {
                    let reason = host_device_removed_reason();
                    if reason != S_OK {
                        crate::host::fail(format_args!(
                            "XeSS copy fallback skipped on a missing or removed host GPU device ({reason})"
                        ));
                    }
                    recover_output_copy(
                        list,
                        named[COLOR],
                        named[OUTPUT],
                        host[COLOR],
                        host[OUTPUT],
                        title.render,
                        title.upscale,
                    )
                    .is_ok()
                },
                |i, from, to| {
                    crate::barriers::title_transition(list, named[i] as usize, u32::MAX, from, to);
                },
            );
            return;
        };
        state.after_foreign(list);
        if step.code != SUCCESS {
            // Exact `GetDeviceRemovedReason() == S_OK` gate BEFORE any recovery (`14820`):
            // missing host fails closed to DXGI_ERROR_DEVICE_REMOVED; any non-S_OK HRESULT
            // routes straight into device-loss handling.
            let reason = host_device_removed_reason();
            let outcome = {
                let mut breaker = ctx.recovery.lock().unwrap_or_else(|e| e.into_inner());
                classify_execute_result(step.code, reason, &mut breaker)
            };
            match outcome {
                ExecuteOutcome::DeviceRemoved(hr) => {
                    // `runtime` is already pinned on `list`; never recover or return FFX_OK on a dead device.
                    crate::host::fail(format_args!(
                        "XeSS {} failed ({}) on a removed host GPU device ({hr})",
                        step.failed_what, step.code
                    ));
                }
                ExecuteOutcome::HealthyRecoverable(_) | ExecuteOutcome::BreakerTripped(_) => {
                    once_failed(step.failed_what, step.code);
                    // Order any partial UAV writes by a failed Execute before fallback writes `OUTPUT`.
                    if step.executed && !out_raw.is_null() {
                        let barrier = crate::barriers::Texture {
                            sync: [
                                crate::barriers::SYNC_ALL_SHADING | crate::barriers::SYNC_COMPUTE_SHADING,
                                crate::barriers::SYNC_ALL,
                            ],
                            access: [
                                crate::barriers::ACCESS_UNORDERED_ACCESS,
                                crate::barriers::ACCESS_COMMON,
                            ],
                            layout: [
                                crate::barriers::LAYOUT_UNORDERED_ACCESS,
                                crate::barriers::LAYOUT_UNORDERED_ACCESS,
                            ],
                            resource: out_raw,
                            sub: crate::barriers::WHOLE,
                            flags: 0,
                        };
                        crate::barriers::record_textures(list.list7(), &[barrier]);
                    }
                    // Evict only when the runtime was invalidated or the breaker tripped
                    // (preserve concurrent swaps and keep healthy runtimes reusable after a
                    // transient setter failure). `list.hold` + `Runtime::drop -> host::retire`
                    // pin the handle through final GPU fences.
                    if step.invalidated || matches!(outcome, ExecuteOutcome::BreakerTripped(_)) {
                        let mut slot = ctx.runtime.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &runtime)) {
                            let _ = slot.take();
                        }
                    }
                    if matches!(outcome, ExecuteOutcome::BreakerTripped(_)) {
                        static SAID_TRIPPED: AtomicBool = AtomicBool::new(false);
                        if !SAID_TRIPPED.swap(true, Relaxed) {
                            tracing::error!(
                                result = step.code,
                                what = step.failed_what,
                                "XeSS: recovery circuit breaker tripped on healthy device; disabling XeSS context rebuilds and using copy fallback"
                            );
                        }
                    }
                    match recover_output_copy(
                        list,
                        named[COLOR],
                        named[OUTPUT],
                        host[COLOR],
                        host[OUTPUT],
                        title.render,
                        title.upscale,
                    ) {
                        Ok(()) => {
                            RECOVERED.fetch_add(1, Relaxed);
                            code = ffx::OK;
                        }
                        Err(why) => {
                            tracing::warn!(
                                result = step.code,
                                what = step.failed_what,
                                why,
                                "XeSS: healthy-device output recovery copy failed"
                            );
                        }
                    }
                    for &(i, from, to) in &moved {
                        crate::barriers::title_transition(list, named[i] as usize, u32::MAX, to, from);
                    }
                    crate::cardzones::own(list, crate::cardzones::AFTER_UPSCALER);
                    return;
                }
                ExecuteOutcome::Success => {}
            }
        } else {
            ctx.recovery.lock().unwrap_or_else(|e| e.into_inner()).record_success();
        }
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, to, from);
        }
        EVALUATED.fetch_add(1, Relaxed);
        code = ffx::OK;
        let hdr = ctx_flags & FFX_HDR != 0;
        if should_record_xess_sharpen(crate::sharpen::strength()) {
            crate::sharpen::record(list, state, out_raw, hdr);
        } else {
            crate::sharpen::note_dispatch(hdr);
        }
        crate::dlssfg::dispatched(
            list,
            title_list,
            &crate::dlssfg::Dispatched {
                depth: named[DEPTH],
                vectors: named[MOTION],
                depth_state: title.resources[DEPTH].state,
                vectors_state: title.resources[MOTION].state,
                render: title.render,
                upscale: title.upscale,
                vectors_scale: title.vectors_scale,
                jitter: title.jitter,
                reset: title.reset != 0,
                planes: title.planes,
                fov: title.fov,
                depth_inverted: ctx_flags & FFX_DEPTH_INVERTED != 0,
                vectors_jittered: ctx_flags & FFX_MV_JITTERED != 0,
                vectors_at_output: ctx_flags & FFX_DISPLAY_RESOLUTION_MV != 0,
            },
        );
        crate::cardzones::own(list, crate::cardzones::AFTER_UPSCALER);
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
    }
    code
}

/// The XeSS part of the upscaler's report line (diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) -> String {
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    format!(
        "XeSS {:.2} dispatched, {:.2} failed, {:.2} skipped; since the start {} contexts made, {} destroyed; {} sanitize fallbacks to raw color",
        per(&EVALUATED),
        per(&FAILED),
        per(&SKIPPED),
        CREATED.load(Relaxed),
        DESTROYED.load(Relaxed),
        SANITIZE_FALLBACKS.swap(0, Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xess_abi_struct_sizes() {
        assert_eq!(std::mem::size_of::<InitParams>(), 64);
        assert_eq!(std::mem::size_of::<ExecuteParams>(), 136);
        assert_eq!(std::mem::size_of::<DispatchUpscale>(), 0x1B0);
    }

    #[test]
    fn flags_of_maps_hdr_depth_mv_exposure_and_reactive() {
        let f = flags_of(FFX_HDR | FFX_DEPTH_INVERTED | FFX_MV_JITTERED, true, true);
        assert_eq!(
            f,
            FLAG_INVERTED_DEPTH | FLAG_JITTERED_MV | FLAG_EXPOSURE_SCALE_TEXTURE | FLAG_RESPONSIVE_PIXEL_MASK
        );

        let ldr_auto = flags_of(FFX_DISPLAY_RESOLUTION_MV | FFX_AUTO_EXPOSURE, true, false);
        assert_eq!(ldr_auto, FLAG_HIGH_RES_MV | FLAG_LDR_INPUT_COLOR);

        // Case E: LDR input must never enable FLAG_EXPOSURE_SCALE_TEXTURE even if an exposure texture is supplied.
        let ldr_with_exp = flags_of(0, true, false);
        assert_eq!(ldr_with_exp, FLAG_LDR_INPUT_COLOR);
        assert_eq!(ldr_with_exp & FLAG_EXPOSURE_SCALE_TEXTURE, 0);
        assert_eq!(ldr_with_exp & FLAG_ENABLE_AUTOEXPOSURE, 0);

        let ldr_no_exp = flags_of(0, false, false);
        assert_eq!(ldr_no_exp, FLAG_LDR_INPUT_COLOR);
        assert_eq!(ldr_no_exp & FLAG_ENABLE_AUTOEXPOSURE, 0);

        let hdr_with_exp = flags_of(FFX_HDR, true, false);
        assert_eq!(hdr_with_exp, FLAG_EXPOSURE_SCALE_TEXTURE);

        // Case D: HDR with neither exposure texture nor FFX_AUTO_EXPOSURE sets neither exposure flag
        // (XeSS uses exposureScaleValue = 1.0, matching FFX E = 1.0).
        let hdr_manual_default = flags_of(FFX_HDR, false, false);
        assert_eq!(hdr_manual_default, 0);

        // HDR with FFX_AUTO_EXPOSURE sets FLAG_ENABLE_AUTOEXPOSURE regardless of has_exposure.
        assert_eq!(flags_of(FFX_HDR | FFX_AUTO_EXPOSURE, false, false), FLAG_ENABLE_AUTOEXPOSURE);
        assert_eq!(flags_of(FFX_HDR | FFX_AUTO_EXPOSURE, true, false), FLAG_ENABLE_AUTOEXPOSURE);
    }

    #[test]
    fn pick_closest_quality_selects_nearest_optimal_preset() {
        let s = |x, y| Size2 { x, y };
        // Official XeSS 2.x 1080p scaling ratios:
        // AA=1.0x, Ultra Quality Plus=1.3x, Ultra Quality=1.5x, Quality=1.7x,
        // Balanced=2.0x, Performance=2.3x, Ultra Performance=3.0x.
        let candidates = [
            (QUALITY_AA, "native AA", s(1920, 1080), s(1920, 1080), s(1920, 1080)),
            (QUALITY_ULTRA_QUALITY_PLUS, "ultra quality plus", s(1477, 831), s(1280, 720), s(1920, 1080)),
            (QUALITY_ULTRA_QUALITY, "ultra quality", s(1280, 720), s(960, 540), s(1920, 1080)),
            (QUALITY_QUALITY, "quality", s(1129, 635), s(960, 540), s(1920, 1080)),
            (QUALITY_BALANCED, "balanced", s(960, 540), s(640, 360), s(1920, 1080)),
            (QUALITY_PERFORMANCE, "performance", s(835, 470), s(640, 360), s(1920, 1080)),
            (QUALITY_ULTRA_PERFORMANCE, "ultra performance", s(640, 360), s(480, 270), s(1280, 720)),
        ];
        assert_eq!(pick_closest_quality(s(1920, 1080), &candidates).unwrap().0, QUALITY_AA);
        assert_eq!(pick_closest_quality(s(1477, 831), &candidates).unwrap().0, QUALITY_ULTRA_QUALITY_PLUS);
        assert_eq!(pick_closest_quality(s(1280, 720), &candidates).unwrap().0, QUALITY_ULTRA_QUALITY);
        assert_eq!(pick_closest_quality(s(1120, 624), &candidates).unwrap().0, QUALITY_QUALITY);
        assert_eq!(pick_closest_quality(s(960, 540), &candidates).unwrap().0, QUALITY_BALANCED);
        assert_eq!(pick_closest_quality(s(832, 468), &candidates).unwrap().0, QUALITY_PERFORMANCE);
        assert_eq!(pick_closest_quality(s(640, 360), &candidates).unwrap().0, QUALITY_ULTRA_PERFORMANCE);

        // Validate SDK min/max clamping against zero, inverted, and out-of-output bounds.
        let out = s(1920, 1080);
        assert!(valid_quality_range(out, s(1129, 635), s(960, 540), s(1920, 1080)));
        assert!(!valid_quality_range(out, s(1129, 635), s(0, 540), s(1920, 1080)));
        assert!(!valid_quality_range(out, s(1129, 635), s(1200, 540), s(1000, 1080)));
        assert!(!valid_quality_range(out, s(1129, 635), s(960, 540), s(1928, 1080)));
        assert!(!valid_quality_range(out, s(800, 450), s(960, 540), s(1920, 1080)));
    }

    #[test]
    fn sdk_worker_enforces_single_owning_thread_and_missing_host_fails_closed() {
        let worker = SdkWorker::spawn("test-xess-owner").unwrap();
        let init_tid = worker.call(|| std::thread::current().id()).unwrap();
        let exec_tid = worker.call(|| std::thread::current().id()).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            worker.send(move || {
                let _ = tx.send(std::thread::current().id());
            });
        })
        .join()
        .unwrap();
        let destroy_tid = rx.recv().unwrap();
        assert_eq!(init_tid, exec_tid);
        assert_eq!(init_tid, destroy_tid);

        assert_eq!(device_removed_reason_for(None), DXGI_ERROR_DEVICE_REMOVED);
        assert_eq!(device_removed_reason_for(Some(S_OK)), S_OK);
    }

    #[test]
    fn parse_pair_parses_valid_and_defaults_invalid() {
        assert_eq!(parse_pair(None), [1.0, 1.0]);
        assert_eq!(parse_pair(Some("-1, -1")), [-1.0, -1.0]);
        assert_eq!(parse_pair(Some("0.5,2.0")), [0.5, 2.0]);
        assert_eq!(parse_pair(Some("bad")), [1.0, 1.0]);
        assert_eq!(parse_pair(Some("1,2,3")), [1.0, 1.0]);
    }

    #[test]
    fn reactive_default_and_exposure_multiplier() {
        assert_eq!(FFX_AUTO_EXPOSURE, 1 << 5);
        // Unset / empty / unknown defaults to Off on Intel, Auto on non-Intel.
        for unset in [None, Some(""), Some("   "), Some("unknown")] {
            assert_eq!(parse_reactive_for(unset, true), ReactiveMode::Off, "intel {unset:?}");
            assert_eq!(parse_reactive_for(unset, false), ReactiveMode::Auto, "non-intel {unset:?}");
        }
        // Explicit overrides win on both Intel and non-Intel.
        for is_intel in [true, false] {
            assert_eq!(parse_reactive_for(Some("0"), is_intel), ReactiveMode::Off);
            assert_eq!(parse_reactive_for(Some("off"), is_intel), ReactiveMode::Off);
            assert_eq!(parse_reactive_for(Some(" FALSE "), is_intel), ReactiveMode::Off);
            assert_eq!(parse_reactive_for(Some("1"), is_intel), ReactiveMode::Auto);
            assert_eq!(parse_reactive_for(Some(" 1 "), is_intel), ReactiveMode::Auto);
            assert_eq!(parse_reactive_for(Some("on"), is_intel), ReactiveMode::Auto);
            assert_eq!(parse_reactive_for(Some(" TRUE "), is_intel), ReactiveMode::Auto);
            assert_eq!(parse_reactive_for(Some("reactive"), is_intel), ReactiveMode::Auto);
            assert_eq!(parse_reactive_for(Some("composition"), is_intel), ReactiveMode::CompositionOnly);
            assert_eq!(parse_reactive_for(Some(" COMP "), is_intel), ReactiveMode::CompositionOnly);
            assert_eq!(parse_reactive_for(Some("slot5"), is_intel), ReactiveMode::CompositionOnly);
        }

        assert_eq!(exposure_multiplier_of(2.0), 0.5);
        assert_eq!(exposure_multiplier_of(0.25), 4.0);
        assert_eq!(exposure_multiplier_of(0.0), 1.0);
        assert_eq!(exposure_multiplier_of(-1.0), 1.0);
        assert_eq!(exposure_multiplier_of(f32::NAN), 1.0);
        assert_eq!(exposure_multiplier_of(f32::INFINITY), 1.0);

        // Suppressed when auto-exposure is active unless explicitly forced.
        assert_eq!(exposure_multiplier_for(FLAG_ENABLE_AUTOEXPOSURE, 0.25, false), 1.0);
        assert_eq!(exposure_multiplier_for(FLAG_ENABLE_AUTOEXPOSURE, 0.25, true), 4.0);
        assert_eq!(exposure_multiplier_for(FLAG_EXPOSURE_SCALE_TEXTURE, 0.25, false), 4.0);
    }

    #[test]
    fn xess_records_sharpen_iff_strength_positive() {
        assert!(!should_record_xess_sharpen(0.0));
        assert!(!should_record_xess_sharpen(-0.0));
        assert!(!should_record_xess_sharpen(-0.5));
        assert!(!should_record_xess_sharpen(f32::NAN));
        assert!(!should_record_xess_sharpen(f32::INFINITY));
        assert!(!should_record_xess_sharpen(f32::NEG_INFINITY));
        assert!(should_record_xess_sharpen(0.1));
        assert!(should_record_xess_sharpen(0.3));
        assert!(should_record_xess_sharpen(0.5));
        assert!(should_record_xess_sharpen(1.0));
    }

    #[test]
    fn resolve_dll_path_supports_env_file_or_dir_and_exe_adjacent_fallback() {
        let exe_dir = Path::new(r"D:\Runners\bin");
        let sub_dll = exe_dir.join("xess").join(DLL);
        let root_dll = exe_dir.join(DLL);

        // Explicit LARP_XESS_PATH directory (quoted + trailing slash, as cmd sets).
        let dir_res = resolve_dll_path_in(
            Some(OsStr::new(r#" "D:\My SDK\xess\" "#)),
            Some(exe_dir),
            |_| false,
        );
        assert_eq!(dir_res, Ok(PathBuf::from(r"D:\My SDK\xess\libxess.dll")));

        // Explicit LARP_XESS_PATH pointing directly to a .dll file.
        let file_res = resolve_dll_path_in(
            Some(OsStr::new(r"D:\Custom\libxess.dll")),
            Some(exe_dir),
            |_| false,
        );
        assert_eq!(file_res, Ok(PathBuf::from(r"D:\Custom\libxess.dll")));

        // Unset LARP_XESS_PATH prefers <exe_dir>\xess\libxess.dll over <exe_dir>\libxess.dll.
        let sub_res = resolve_dll_path_in(None, Some(exe_dir), |p| p == sub_dll || p == root_dll);
        assert_eq!(sub_res, Ok(sub_dll.clone()));

        // Blank LARP_XESS_PATH falls back to <exe_dir>\libxess.dll when xess\ subfolder lacks it.
        let root_res = resolve_dll_path_in(Some(OsStr::new("  ")), Some(exe_dir), |p| p == root_dll);
        assert_eq!(root_res, Ok(root_dll));

        // Neither env nor adjacent DLL present returns a clear error.
        let err = resolve_dll_path_in(None, Some(exe_dir), |_| false).unwrap_err();
        assert!(err.contains("LARP_XESS_PATH unset"), "{err}");
        assert!(err.contains(r"xess\libxess.dll"), "{err}");

        // Shared search dirs for XeSS-FG / XeLL: env dir (or parent of env DLL), <exe_dir>\xess, <exe_dir>.
        assert_eq!(
            search_dirs_in(Some(OsStr::new(r"D:\Custom\libxess.dll")), Some(exe_dir), |_| false),
            vec![PathBuf::from(r"D:\Custom"), exe_dir.join("xess"), exe_dir.to_path_buf()]
        );
        assert_eq!(
            search_dirs_in(Some(OsStr::new(r"D:\Runners\bin\xess")), Some(exe_dir), |_| false),
            vec![exe_dir.join("xess"), exe_dir.to_path_buf()]
        );
    }

    #[test]
    fn zero_jitter_reset_history_state_machine() {
        let mut had_nonzero = false;

        // Initial zero-jitter black/loading frames keep reset_history = 1.
        assert!(compute_reset_history(false, [0.0, 0.0], &mut had_nonzero));
        assert!(!had_nonzero);
        assert!(compute_reset_history(false, [-0.0, 0.0], &mut had_nonzero));
        assert!(!had_nonzero);
        // Non-finite jitter does not falsely latch nonzero jitter during boot.
        assert!(compute_reset_history(false, [f32::NAN, 0.0], &mut had_nonzero));
        assert!(!had_nonzero);

        // First real nonzero-jitter frame STILL resets history so XeSS never calibrates on black.
        assert!(compute_reset_history(false, [0.25, -0.125], &mut had_nonzero));
        assert!(had_nonzero);

        // Subsequent nonzero-jitter frames accumulate normally without resetting.
        assert!(!compute_reset_history(false, [-0.25, 0.125], &mut had_nonzero));
        assert!(!compute_reset_history(false, [0.0, 0.5], &mut had_nonzero));
        // Later zero-jitter frames after 3D has started do not spurious-reset.
        assert!(!compute_reset_history(false, [0.0, 0.0], &mut had_nonzero));

        // Explicit title reset always resets even after nonzero jitter has been seen.
        assert!(compute_reset_history(true, [0.1, -0.1], &mut had_nonzero));
        assert!(had_nonzero);
    }

    #[test]
    fn sanitize_ring_refuses_in_flight_slot_overwrite_and_honors_disable_switch() {
        let ring = SanitizeRing::default();
        let mut held: Vec<_> = (1..=32).map(|id| claim_sanitize_slot(&ring, id).unwrap()).collect();
        held.sort_by_key(|&(index, _)| index);
        assert_eq!(held.iter().map(|p| p.0).collect::<Vec<_>>(), (0..32).collect::<Vec<_>>());
        let before = SANITIZE_FALLBACKS.load(Relaxed);
        assert!(claim_sanitize_slot(&ring, 33).is_none());
        assert_eq!(SANITIZE_FALLBACKS.load(Relaxed), before + 1);
        let (freed, guard) = held.remove(17);
        drop(guard);
        let (reused, replacement) = claim_sanitize_slot(&ring, 34).unwrap();
        assert_eq!(reused, freed);

        // A kept recording can relinquish its slot without dropping its holds.
        ring.discard(34);
        let (again, _live) = claim_sanitize_slot(&ring, 35).unwrap();
        assert_eq!(again, freed);
        drop(replacement);
        assert!(claim_sanitize_slot(&ring, 36).is_none());

        let concurrent = SanitizeRing::default();
        std::thread::scope(|scope| {
            let workers: Vec<_> = (1..=8)
                .map(|id| {
                    let ring = &concurrent;
                    scope.spawn(move || (0..32).filter_map(|_| claim_sanitize_slot(ring, id)).collect::<Vec<_>>())
                })
                .collect();
            let mut claims: Vec<_> = workers.into_iter().flat_map(|w| w.join().unwrap()).collect();
            claims.sort_by_key(|p| p.0);
            assert_eq!(claims.len(), 32);
            assert!(claims.iter().enumerate().all(|(i, p)| i == p.0));
        });

        let bound = LUID { LowPart: 1, HighPart: 2 };
        assert_eq!(check_sanitize_adapter(bound, bound), Some(()));
        assert_eq!(check_sanitize_adapter(bound, LUID { LowPart: 3, ..bound }), None);
        assert_eq!(check_sanitize_adapter(bound, LUID { HighPart: 3, ..bound }), None);
        assert!(sanitize_on_value(None));
        for value in ["1", "garbage"] {
            assert!(sanitize_on_value(Some(OsStr::new(value))));
        }
        for value in ["0", "off", "false", "no", " OFF "] {
            assert!(!sanitize_on_value(Some(OsStr::new(value))));
        }
    }

    #[test]
    fn sanitize_helpers_formats_dimensions_cap_and_hlsl() {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_UNKNOWN,
        };

        assert_eq!(SANITIZE_HDR_CAP, 64.0);
        assert_eq!(SANITIZE_CONSTANTS, 5);
        assert_eq!(SANITIZE_THREADS, 8);

        // HDR formats resolve to typed float SRV formats; non-HDR formats skip sanitizer.
        assert_eq!(hdr_srv_format(DXGI_FORMAT_R16G16B16A16_FLOAT), Some(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert_eq!(hdr_srv_format(DXGI_FORMAT_R16G16B16A16_TYPELESS), Some(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert_eq!(hdr_srv_format(DXGI_FORMAT_R11G11B10_FLOAT), Some(DXGI_FORMAT_R11G11B10_FLOAT));
        assert_eq!(hdr_srv_format(DXGI_FORMAT_R32G32B32A32_FLOAT), Some(DXGI_FORMAT_R32G32B32A32_FLOAT));
        assert_eq!(hdr_srv_format(DXGI_FORMAT_R32G32B32A32_TYPELESS), Some(DXGI_FORMAT_R32G32B32A32_FLOAT));
        assert_eq!(hdr_srv_format(DXGI_FORMAT_R8G8B8A8_UNORM), None);
        assert_eq!(hdr_srv_format(DXGI_FORMAT_R10G10B10A2_UNORM), None);
        assert_eq!(hdr_srv_format(DXGI_FORMAT_UNKNOWN), None);

        // Adaptive cap: 64.0 * clamp(P, 2^-6, 2^6), bit-identical to 64.0 at P = 1.0 or invalid P.
        assert_eq!(sanitize_hdr_cap(1.0).to_bits(), 64.0f32.to_bits());
        assert_eq!(sanitize_hdr_cap(0.25), 16.0);
        assert_eq!(sanitize_hdr_cap(4.0), 256.0);
        assert_eq!(sanitize_hdr_cap(1.0 / 64.0), 1.0);
        assert_eq!(sanitize_hdr_cap(1e-5), 1.0); // clamped at 2^-6
        assert_eq!(sanitize_hdr_cap(64.0), 4096.0);
        assert_eq!(sanitize_hdr_cap(1e5), 4096.0); // clamped at 2^6
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(sanitize_hdr_cap(bad).to_bits(), 64.0f32.to_bits(), "bad={bad:?}");
        }
        // At P = 1.0, HLSL scaled thresholds match the historical 1024.0 and +16.0 exactly.
        let cap1 = sanitize_hdr_cap(1.0);
        assert_eq!(cap1 * 16.0, 1024.0);
        assert_eq!(cap1 * 0.25, 16.0);

        // Sub-rect Balanced render (1136x640) inside 1920x1080 dispatches over full texture so border clears.
        let (consts, groups) = sanitize_constants([1136, 640], [1920, 1080], 1.0).expect("valid extent");
        assert_eq!(consts, [1136, 640, 1920, 1080, 64.0f32.to_bits()]);
        assert_eq!(groups, [240, 135]);

        // Pre-exposure scaling propagates directly into root constant slot 4.
        let (consts, _) = sanitize_constants([1136, 640], [1920, 1080], 4.0).expect("scaled extent");
        assert_eq!(consts[4], 256.0f32.to_bits());

        // Render larger than backing texture clamps active extent cleanly; non-multiple-of-8 rounds up.
        let (consts, groups) = sanitize_constants([1920, 1080], [1285, 723], 1.0).expect("clamped extent");
        assert_eq!(consts, [1285, 723, 1285, 723, 64.0f32.to_bits()]);
        assert_eq!(groups, [161, 91]);

        // Zero dimensions reject cleanly.
        assert!(sanitize_constants([0, 640], [1920, 1080], 1.0).is_none());
        assert!(sanitize_constants([1136, 0], [1920, 1080], 1.0).is_none());
        assert!(sanitize_constants([1136, 640], [0, 1080], 1.0).is_none());
        assert!(sanitize_constants([1136, 640], [1920, 0], 1.0).is_none());

        // HLSL source must compile cleanly via D3DCompile (cs_5_1).
        let bytecode = crate::host::compile(SANITIZE_HLSL, s!("main"), s!("cs_5_1"))
            .expect("pre-XeSS sanitizer HLSL must compile");
        assert!(!bytecode.is_empty());
    }

    #[test]
    fn input_contract_tracker_logs_on_init_structural_change_and_rate_limits_pre_exposure() {
        let mut tracker = InputContractTracker::default();
        let base = InputContract::new(FFX_HDR, false, 10, FLAG_ENABLE_AUTOEXPOSURE, 1.0, 1.0, true);
        assert!(tracker.should_log(base), "first dispatch after init must log");
        assert!(!tracker.should_log(base), "identical contract must not re-log");

        // Pre-exposure jitter alone is rate-limited to once every 600 dispatches.
        let jitter = InputContract::new(FFX_HDR, false, 10, FLAG_ENABLE_AUTOEXPOSURE, 1.25, 1.0, true);
        for _ in 0..598 {
            assert!(!tracker.should_log(jitter));
        }
        assert!(tracker.should_log(jitter), "600th dispatch since log must emit pre_exposure change");
        assert!(!tracker.should_log(jitter), "steady new pre_exposure must not re-log");

        // Structural changes (flags, format, has_exposure, sanitize) log immediately.
        let fmt_changed = InputContract::new(FFX_HDR, false, 2, FLAG_ENABLE_AUTOEXPOSURE, 1.25, 1.0, true);
        assert!(tracker.should_log(fmt_changed));
        let sanitize_changed = InputContract::new(FFX_HDR, false, 2, FLAG_ENABLE_AUTOEXPOSURE, 1.25, 1.0, false);
        assert!(tracker.should_log(sanitize_changed));
        let exp_changed = InputContract::new(FFX_HDR, true, 2, FLAG_EXPOSURE_SCALE_TEXTURE, 1.25, 0.8, false);
        assert!(tracker.should_log(exp_changed));
    }

    #[test]
    fn simulated_removal_skips_recovery_and_signals_device_loss() {
        use windows::Win32::Foundation::{S_FALSE, S_OK};
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
        };
        let mut breaker = RecoveryBreaker::default();
        for hr in [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_RESET, S_FALSE] {
            let outcome = classify_execute_result(-1000, hr, &mut breaker);
            assert_eq!(outcome, ExecuteOutcome::DeviceRemoved(hr));
            assert_eq!(breaker.consecutive, 0, "removal must not consume recovery budget");
            assert_eq!(breaker.total, 0);
            assert!(!breaker.is_tripped());
        }
        // Only exact S_OK permits recovery on -1000.
        assert_eq!(
            classify_execute_result(-1000, S_OK, &mut breaker),
            ExecuteOutcome::HealthyRecoverable(-1000)
        );
    }

    #[test]
    fn healthy_minus_1000_bounded_recovery_and_circuit_breaker() {
        let mut breaker = RecoveryBreaker::default();
        for _ in 0..MAX_CONSECUTIVE_RECOVERIES {
            assert_eq!(
                classify_execute_result(-1000, S_OK, &mut breaker),
                ExecuteOutcome::HealthyRecoverable(-1000)
            );
            assert!(!breaker.is_tripped());
        }
        // A healthy frame resets the consecutive counter before tripping.
        assert_eq!(classify_execute_result(SUCCESS, S_OK, &mut breaker), ExecuteOutcome::Success);
        assert_eq!(breaker.consecutive, 0);

        // Exceeding MAX_CONSECUTIVE_RECOVERIES trips the breaker permanently.
        for _ in 0..MAX_CONSECUTIVE_RECOVERIES {
            assert_eq!(
                classify_execute_result(-1000, S_OK, &mut breaker),
                ExecuteOutcome::HealthyRecoverable(-1000)
            );
        }
        assert_eq!(
            classify_execute_result(-1000, S_OK, &mut breaker),
            ExecuteOutcome::BreakerTripped(-1000)
        );
        assert!(breaker.is_tripped());
        // Once tripped, stays tripped on further errors.
        assert_eq!(
            classify_execute_result(-1000, S_OK, &mut breaker),
            ExecuteOutcome::BreakerTripped(-1000)
        );

        // Recovery separable copy sampling stays strictly in-bounds.
        for (src, dst) in [(1280u32, 2560u32), (1088, 1440), (1072, 1080), (1, 16_384)] {
            assert_eq!(recover_sample(0, src, dst), 0);
            assert_eq!(recover_sample(dst - 1, src, dst), src - 1);
            assert!((0..dst).all(|x| recover_sample(x, src, dst) < src));
        }
    }

    #[test]
    fn reactive_mask_flicker_reuses_context_without_rebuild_thrash() {
        let base = FLAG_INVERTED_DEPTH | FLAG_JITTERED_MV | FLAG_ENABLE_AUTOEXPOSURE;
        let with_reactive = base | FLAG_RESPONSIVE_PIXEL_MASK;
        // Context built with reactive mask serves both reactive and absent-reactive frames.
        assert!(flags_compatible(with_reactive, with_reactive));
        assert!(flags_compatible(with_reactive, base));
        // Context without reactive mask still upgrades once when reactive appears.
        assert!(!flags_compatible(base, with_reactive));
        // Unrelated flag changes (HDR/exposure) still force a rebuild.
        assert!(!flags_compatible(with_reactive, base | FLAG_LDR_INPUT_COLOR));
        assert!(!flags_compatible(with_reactive, with_reactive ^ FLAG_ENABLE_AUTOEXPOSURE));
    }

    #[test]
    fn responsive_mask_selects_composition_fallback_and_rejects_invalid_extent_or_format() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R8_TYPELESS,
            DXGI_FORMAT_R8_UINT, DXGI_FORMAT_R8G8B8A8_UNORM,
        };

        let render = Size2 { x: 1280, y: 720 };
        let res_with = |id: usize, width: u32, height: u32| {
            let mut r = ffx::Resource::NONE;
            r.resource = id as *mut c_void;
            r.description.width = width;
            r.description.height = height;
            r
        };
        let desc = |dim, w: u64, h: u32, format, array: u16, samples: u32| D3D12_RESOURCE_DESC {
            Dimension: dim,
            Width: w,
            Height: h,
            DepthOrArraySize: array,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: samples, Quality: 0 },
            ..Default::default()
        };

        // `0xD8 == NULL` falls back to valid render-sized `0x108` composition mask.
        let picked = select_responsive_mask(
            ReactiveMode::Auto,
            render,
            [
                (REACTIVE, ffx::Resource::NONE, None),
                (COMPOSITION, res_with(2, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
            ],
            is_valid_responsive_mask_desc,
        );
        assert_eq!(picked.map(|(s, _)| s), Some(COMPOSITION));

        // Valid `0xD8` wins over valid `0x108` in `Auto`.
        let picked = select_responsive_mask(
            ReactiveMode::Auto,
            render,
            [
                (REACTIVE, res_with(1, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R16_FLOAT, 1, 1))),
                (COMPOSITION, res_with(2, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
            ],
            is_valid_responsive_mask_desc,
        );
        assert_eq!(picked.map(|(s, _)| s), Some(REACTIVE));

        // `CompositionOnly` skips valid `0xD8` and selects `0x108`.
        let picked = select_responsive_mask(
            ReactiveMode::CompositionOnly,
            render,
            [
                (REACTIVE, res_with(1, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R16_FLOAT, 1, 1))),
                (COMPOSITION, res_with(2, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
            ],
            is_valid_responsive_mask_desc,
        );
        assert_eq!(picked.map(|(s, _)| s), Some(COMPOSITION));

        // `CompositionOnly` returns `None` when `0x108` is null or invalid even if `0xD8` is valid.
        assert!(select_responsive_mask(
            ReactiveMode::CompositionOnly,
            render,
            [
                (REACTIVE, res_with(1, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
                (COMPOSITION, ffx::Resource::NONE, None),
            ],
            is_valid_responsive_mask_desc,
        ).is_none());
        assert!(select_responsive_mask(
            ReactiveMode::CompositionOnly,
            render,
            [
                (REACTIVE, res_with(1, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
                (COMPOSITION, res_with(2, 1, 1), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
            ],
            is_valid_responsive_mask_desc,
        ).is_none());

        // Undersized title descriptor on `0xD8` (e.g. 1x1 dummy) falls back to `0x108`.
        let picked = select_responsive_mask(
            ReactiveMode::Auto,
            render,
            [
                (REACTIVE, res_with(1, 1, 1), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
                (COMPOSITION, res_with(2, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1920, 1080, DXGI_FORMAT_R32_FLOAT, 1, 1))),
            ],
            is_valid_responsive_mask_desc,
        );
        assert_eq!(picked.map(|(s, _)| s), Some(COMPOSITION));

        // Disabled reactive flag or zero render size skips both slots.
        assert!(select_responsive_mask(
            ReactiveMode::Off,
            render,
            [
                (REACTIVE, res_with(1, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
                (COMPOSITION, res_with(2, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
            ],
            is_valid_responsive_mask_desc,
        ).is_none());
        assert!(select_responsive_mask(
            ReactiveMode::Auto,
            Size2 { x: 0, y: 720 },
            [
                (REACTIVE, res_with(1, 1280, 720), Some(desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1))),
                (COMPOSITION, ffx::Resource::NONE, None),
            ],
            is_valid_responsive_mask_desc,
        ).is_none());

        // Reject invalid dimensions, array/MSAA textures, and non-single-channel/typeless/uint/depth formats.
        for bad in [
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1279, 720, DXGI_FORMAT_R8_UNORM, 1, 1),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 719, DXGI_FORMAT_R8_UNORM, 1, 1),
            desc(D3D12_RESOURCE_DIMENSION_BUFFER, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 1),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 2, 1),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UNORM, 1, 4),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R16G16_FLOAT, 1, 1),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_TYPELESS, 1, 1),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_R8_UINT, 1, 1),
            desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, DXGI_FORMAT_D32_FLOAT, 1, 1),
        ] {
            assert!(!is_valid_responsive_mask_desc(&bad, render), "expected rejection for {bad:?}");
        }
        for good in [
            DXGI_FORMAT_R8_UNORM,
            DXGI_FORMAT_R8_SNORM,
            DXGI_FORMAT_R16_UNORM,
            DXGI_FORMAT_R16_SNORM,
            DXGI_FORMAT_R16_FLOAT,
            DXGI_FORMAT_R32_FLOAT,
        ] {
            assert!(
                is_valid_responsive_mask_desc(
                    &desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1280, 720, good, 1, 1),
                    render
                ),
                "expected acceptance for {good:?}"
            );
        }
    }

    #[test]
    fn fence_gated_handle_pinning_destroys_exactly_once_under_concurrent_replacement() {
        use std::sync::atomic::AtomicUsize;

        struct MockHandle {
            id: usize,
            destroyed: Arc<AtomicUsize>,
        }
        impl Drop for MockHandle {
            fn drop(&mut self) {
                self.destroyed.fetch_add(1, Ordering::SeqCst);
            }
        }
        struct MockRuntime {
            owned: Mutex<Option<MockHandle>>,
            fence_queue: Arc<Mutex<Vec<MockHandle>>>,
        }
        impl Drop for MockRuntime {
            fn drop(&mut self) {
                if let Some(h) = self.owned.get_mut().unwrap().take() {
                    self.fence_queue.lock().unwrap().push(h);
                }
            }
        }

        let fence_queue = Arc::new(Mutex::new(Vec::new()));
        let d1 = Arc::new(AtomicUsize::new(0));
        let d2 = Arc::new(AtomicUsize::new(0));
        let slot: Arc<Mutex<Option<Arc<MockRuntime>>>> = Arc::new(Mutex::new(Some(Arc::new(MockRuntime {
            owned: Mutex::new(Some(MockHandle { id: 1, destroyed: d1.clone() })),
            fence_queue: fence_queue.clone(),
        }))));

        // Simulate recorded-but-unsubmitted list + failed Execute list pinning Runtime 1 BEFORE replacement.
        let r1_exec = slot.lock().unwrap().as_ref().unwrap().clone();
        let r1_unsubmitted = slot.lock().unwrap().as_ref().unwrap().clone();

        // Concurrent thread replaces Runtime 1 with Runtime 2.
        let r2 = Arc::new(MockRuntime {
            owned: Mutex::new(Some(MockHandle { id: 2, destroyed: d2.clone() })),
            fence_queue: fence_queue.clone(),
        });
        let old = slot.lock().unwrap().replace(r2.clone());
        drop(old);

        // Runtime 1 must NOT be destroyed or queued yet while lists still hold it.
        assert_eq!(d1.load(Ordering::SeqCst), 0);
        assert!(fence_queue.lock().unwrap().is_empty());

        // Failed Execute checks Arc::ptr_eq before invalidating slot: must NOT clobber Runtime 2!
        {
            let mut guard = slot.lock().unwrap();
            if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &r1_exec)) {
                let _ = guard.take();
            }
        }
        assert!(Arc::ptr_eq(slot.lock().unwrap().as_ref().unwrap(), &r2));

        // Failed list drops; unsubmitted list still pins Runtime 1.
        drop(r1_exec);
        assert_eq!(d1.load(Ordering::SeqCst), 0);
        assert!(fence_queue.lock().unwrap().is_empty());

        // Unsubmitted list finally drops -> Runtime 1 enters fence retirement queue, still NOT destroyed until fence retires!
        drop(r1_unsubmitted);
        assert_eq!(d1.load(Ordering::SeqCst), 0);
        assert_eq!(fence_queue.lock().unwrap().len(), 1);
        assert_eq!(fence_queue.lock().unwrap()[0].id, 1);

        // GPU fence retires -> Runtime 1 destroyed EXACTLY ONCE; Runtime 2 still live.
        fence_queue.lock().unwrap().clear();
        assert_eq!(d1.load(Ordering::SeqCst), 1);
        assert_eq!(d2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn invalidated_runtime_evicts_matching_slot_and_rolls_back_moved_barriers() {
        let make_test_runtime = |invalidated: bool| {
            Arc::new(Runtime {
                state: Mutex::new(RuntimeState {
                    context: null_mut(),
                    velocity_scale: None,
                    exposure_multiplier: None,
                    had_nonzero_jitter: false,
                    pending_history_reset: false,
                    invalidated,
                    history_rules: crate::historyrules::HistoryRules::default(),
                    sanitizer: None,
                    contract_tracker: InputContractTracker::default(),
                }),
                output: Size2 { x: 1920, y: 1080 },
                flags: 0,
                range: (Size2 { x: 1280, y: 720 }, Size2 { x: 1920, y: 1080 }),
                quality: QUALITY_QUALITY,
                candidates: Vec::new(),
                owned: Mutex::new(None),
            })
        };

        let r_invalid = make_test_runtime(true);
        let ctx = Context {
            runtime: Mutex::new(Some(Arc::clone(&r_invalid))),
            refused: Mutex::new(None),
            recovery: Mutex::new(RecoveryBreaker::default()),
        };

        // 1. Invalidated runtime returns None, clears matching slot, increments SKIPPED.
        let skipped_before = SKIPPED.load(Relaxed);
        assert!(try_lock_valid_runtime(&ctx, &r_invalid).is_none());
        assert!(ctx.runtime.lock().unwrap().is_none());
        assert_eq!(SKIPPED.load(Relaxed), skipped_before + 1);

        // 2. Fallthrough with untripped breaker skips copy fallback and rolls back every moved barrier.
        let moved = [(COLOR, 0x10, 0x40), (OUTPUT, 0x20, 0x08)];
        let mut fallback_ran = false;
        let mut rolled_back = Vec::new();
        let code = finish_unexecuted_dispatch(
            &ctx,
            true,
            &moved,
            || {
                fallback_ran = true;
                true
            },
            |slot, from, to| rolled_back.push((slot, from, to)),
        );
        assert_eq!(code, ffx::ERROR);
        assert!(!fallback_ran);
        assert_eq!(rolled_back, vec![(COLOR, 0x40, 0x10), (OUTPUT, 0x08, 0x20)]);

        // 3. Stale invalidated runtime must not clobber a concurrently installed valid runtime.
        let r_live = make_test_runtime(false);
        *ctx.runtime.lock().unwrap() = Some(Arc::clone(&r_live));
        assert!(try_lock_valid_runtime(&ctx, &r_invalid).is_none());
        assert!(Arc::ptr_eq(ctx.runtime.lock().unwrap().as_ref().unwrap(), &r_live));
        assert!(try_lock_valid_runtime(&ctx, &r_live).is_some());

        // 4. Tripped recovery breaker runs copy fallback (returning OK) AND still rolls back barriers.
        {
            let mut breaker = ctx.recovery.lock().unwrap();
            for _ in 0..=MAX_CONSECUTIVE_RECOVERIES {
                let _ = classify_execute_result(-1000, S_OK, &mut breaker);
            }
            assert!(breaker.is_tripped());
        }
        rolled_back.clear();
        let code = finish_unexecuted_dispatch(
            &ctx,
            true,
            &moved,
            || {
                fallback_ran = true;
                true
            },
            |slot, from, to| rolled_back.push((slot, from, to)),
        );
        assert_eq!(code, ffx::OK);
        assert!(fallback_ran);
        assert_eq!(rolled_back, vec![(COLOR, 0x40, 0x10), (OUTPUT, 0x08, 0x20)]);
    }

    #[test]
    fn xess_numeric_hardening_guards_subnormal_reciprocal_nonfinite_scales_and_extents() {
        // Subnormal pre_exposure values whose reciprocal overflows f32 must fall back to 1.0.
        let min_subnormal = f32::from_bits(1);
        assert!(min_subnormal > 0.0 && min_subnormal.is_finite());
        assert!((1.0_f32 / min_subnormal).is_infinite());
        assert_eq!(exposure_multiplier_of(min_subnormal), 1.0);
        assert_eq!(exposure_multiplier_of(f32::from_bits(0x0000_00ff)), 1.0);

        let inv_max = 1.0_f32 / f32::MAX;
        let just_below_inv_max = f32::from_bits(inv_max.to_bits() - 1);
        assert!((1.0_f32 / just_below_inv_max).is_infinite());
        assert_eq!(exposure_multiplier_of(just_below_inv_max), 1.0);

        // Positive finite reciprocals remain exact.
        let min_norm_inv = exposure_multiplier_of(f32::MIN_POSITIVE);
        assert!(min_norm_inv.is_finite() && min_norm_inv > 0.0);
        let max_inv = exposure_multiplier_of(f32::MAX);
        assert!(max_inv.is_finite() && max_inv > 0.0);
        assert_eq!(exposure_multiplier_of(-0.0), 1.0);
        assert_eq!(exposure_multiplier_of(f32::NEG_INFINITY), 1.0);

        // Velocity scale: preserves zero-vector convention (0.0 / -0.0 -> 1.0) and signed flips.
        assert_eq!(resolve_velocity_scale([0.0, 0.0], [1.0, 1.0]), Some([1.0, 1.0]));
        assert_eq!(resolve_velocity_scale([-0.0, 0.0], [-1.0, 2.0]), Some([-1.0, 2.0]));
        assert_eq!(resolve_velocity_scale([-1.0, 0.5], [1.0, -2.0]), Some([-1.0, -1.0]));
        assert_eq!(resolve_velocity_scale([-1920.0, 1080.0], [-1.0, 1.0]), Some([1920.0, 1080.0]));

        // Rejects NaN, +/-Inf inputs, and finite-by-finite multiplication overflow.
        assert_eq!(resolve_velocity_scale([f32::NAN, 1.0], [1.0, 1.0]), None);
        assert_eq!(resolve_velocity_scale([1.0, f32::NAN], [1.0, 1.0]), None);
        assert_eq!(resolve_velocity_scale([f32::INFINITY, 1.0], [1.0, 1.0]), None);
        assert_eq!(resolve_velocity_scale([1.0, f32::NEG_INFINITY], [1.0, 1.0]), None);
        assert_eq!(resolve_velocity_scale([1.0, 1.0], [f32::NAN, 1.0]), None);
        assert_eq!(resolve_velocity_scale([1.0, 1.0], [1.0, f32::INFINITY]), None);
        assert_eq!(resolve_velocity_scale([f32::MAX, 1.0], [2.0, 1.0]), None);
        assert_eq!(resolve_velocity_scale([1.0, f32::MIN], [1.0, 2.0]), None);
        assert_eq!(resolve_velocity_scale([1e30, 1.0], [1e10, 1.0]), None);

        // Integer extents validation rejects zero and >16_384 bounds before work.
        assert!(valid_dispatch_extents([1280, 720], [1920, 1080]));
        assert!(valid_dispatch_extents([16_384, 16_384], [16_384, 16_384]));
        assert!(!valid_dispatch_extents([0, 720], [1920, 1080]));
        assert!(!valid_dispatch_extents([1280, 0], [1920, 1080]));
        assert!(!valid_dispatch_extents([1280, 720], [0, 1080]));
        assert!(!valid_dispatch_extents([1280, 720], [1920, 0]));
        assert!(!valid_dispatch_extents([16_385, 720], [1920, 1080]));
        assert!(!valid_dispatch_extents([1280, 720], [1920, 16_385]));
    }

    #[test]
    fn xess_setter_cache_advances_only_on_success_and_preserves_reset_on_failure() {
        let make_state = || RuntimeState {
            context: null_mut(),
            velocity_scale: None,
            exposure_multiplier: None,
            had_nonzero_jitter: false,
            pending_history_reset: false,
            invalidated: false,
            history_rules: crate::historyrules::HistoryRules::default(),
            sanitizer: None,
            contract_tracker: InputContractTracker::default(),
        };
        let make_runtime = || {
            Arc::new(Runtime {
                state: Mutex::new(make_state()),
                output: Size2 { x: 1920, y: 1080 },
                flags: 0,
                range: (Size2 { x: 1280, y: 720 }, Size2 { x: 1920, y: 1080 }),
                quality: QUALITY_QUALITY,
                candidates: Vec::new(),
                owned: Mutex::new(None),
            })
        };

        // 1. Velocity setter fails once (even with a prior cached value): invalidates velocity
        //    cache, skips exposure setter and Execute, preserves history reset, then retries on
        //    next call and suppresses both setters once succeeded.
        {
            let mut state = make_state();
            state.velocity_scale = Some([1.0, 1.0]);
            let (mut vel_calls, mut exp_calls, mut exec_calls) = (0, 0, 0);
            let res = execute_locked_runtime(
                &mut state,
                [2.0, -2.0],
                Some(0.5),
                [0.25, -0.25],
                true,
                |uv, ue, _| {
                    Ok(run_setters_and_execute(
                        uv,
                        ue,
                        |_, _| {
                            vel_calls += 1;
                            -1
                        },
                        |_| {
                            exp_calls += 1;
                            SUCCESS
                        },
                        || {
                            exec_calls += 1;
                            SUCCESS
                        },
                    ))
                },
            );
            assert_eq!(res.code, -1);
            assert_eq!(res.failed_what, "xessSetVelocityScale");
            assert!(!res.executed);
            assert!(!res.invalidated);
            assert_eq!((vel_calls, exp_calls, exec_calls), (1, 0, 0));
            assert_eq!(state.velocity_scale, None);
            assert_eq!(state.exposure_multiplier, None);
            assert!(state.pending_history_reset);
            assert!(!state.had_nonzero_jitter);

            // Retry with title_reset=false must retry velocity setter AND preserve reset_history=true.
            let mut saw_reset = false;
            let res2 = execute_locked_runtime(
                &mut state,
                [2.0, -2.0],
                Some(0.5),
                [0.25, -0.25],
                false,
                |uv, ue, reset| {
                    saw_reset = reset;
                    Ok(run_setters_and_execute(
                        uv,
                        ue,
                        |_, _| {
                            vel_calls += 1;
                            SUCCESS
                        },
                        |_| {
                            exp_calls += 1;
                            SUCCESS
                        },
                        || {
                            exec_calls += 1;
                            SUCCESS
                        },
                    ))
                },
            );
            assert_eq!(res2.code, SUCCESS);
            assert!(res2.executed);
            assert!(saw_reset);
            assert_eq!((vel_calls, exp_calls, exec_calls), (2, 1, 1));
            assert_eq!(state.velocity_scale, Some([2.0, -2.0]));
            assert_eq!(state.exposure_multiplier, Some(0.5));
            assert!(!state.pending_history_reset);
            assert!(state.had_nonzero_jitter);

            // Third call with identical scales suppresses both setters on the valid context.
            let mut saw_reset_3 = true;
            let res3 = execute_locked_runtime(
                &mut state,
                [2.0, -2.0],
                Some(0.5),
                [-0.25, 0.25],
                false,
                |uv, ue, reset| {
                    saw_reset_3 = reset;
                    Ok(run_setters_and_execute(
                        uv,
                        ue,
                        |_, _| {
                            vel_calls += 1;
                            SUCCESS
                        },
                        |_| {
                            exp_calls += 1;
                            SUCCESS
                        },
                        || {
                            exec_calls += 1;
                            SUCCESS
                        },
                    ))
                },
            );
            assert_eq!(res3.code, SUCCESS);
            assert!(!saw_reset_3);
            assert_eq!((vel_calls, exp_calls, exec_calls), (2, 1, 2));
        }

        // 2. Velocity setter succeeds, exposure setter fails once: velocity cache advances
        //    independently while exposure cache is invalidated and Execute is skipped; next call
        //    suppresses velocity setter and retries only exposure setter.
        {
            let mut state = make_state();
            state.exposure_multiplier = Some(1.0);
            let (mut vel_calls, mut exp_calls, mut exec_calls) = (0, 0, 0);
            let res = execute_locked_runtime(
                &mut state,
                [-1.0, 1.0],
                Some(4.0),
                [0.125, -0.125],
                false,
                |uv, ue, _| {
                    Ok(run_setters_and_execute(
                        uv,
                        ue,
                        |_, _| {
                            vel_calls += 1;
                            SUCCESS
                        },
                        |_| {
                            exp_calls += 1;
                            -2
                        },
                        || {
                            exec_calls += 1;
                            SUCCESS
                        },
                    ))
                },
            );
            assert_eq!(res.code, -2);
            assert_eq!(res.failed_what, "xessSetExposureMultiplier");
            assert!(!res.executed);
            assert!(!res.invalidated);
            assert_eq!((vel_calls, exp_calls, exec_calls), (1, 1, 0));
            assert_eq!(state.velocity_scale, Some([-1.0, 1.0]));
            assert_eq!(state.exposure_multiplier, None);

            let res2 = execute_locked_runtime(
                &mut state,
                [-1.0, 1.0],
                Some(4.0),
                [0.125, -0.125],
                false,
                |uv, ue, _| {
                    Ok(run_setters_and_execute(
                        uv,
                        ue,
                        |_, _| {
                            vel_calls += 1;
                            SUCCESS
                        },
                        |_| {
                            exp_calls += 1;
                            SUCCESS
                        },
                        || {
                            exec_calls += 1;
                            SUCCESS
                        },
                    ))
                },
            );
            assert_eq!(res2.code, SUCCESS);
            assert_eq!((vel_calls, exp_calls, exec_calls), (1, 2, 1));
            assert_eq!(state.exposure_multiplier, Some(4.0));
        }

        // 3. Optional exposure setter absent (`None`): never attempts exposure setter or caches it.
        {
            let mut state = make_state();
            let (mut vel_calls, mut exp_calls, mut exec_calls) = (0, 0, 0);
            for jitter in [[0.1, 0.2], [-0.1, -0.2]] {
                let res = execute_locked_runtime(
                    &mut state,
                    [1.0, 1.0],
                    None,
                    jitter,
                    false,
                    |uv, ue, _| {
                        Ok(run_setters_and_execute(
                            uv,
                            ue,
                            |_, _| {
                                vel_calls += 1;
                                SUCCESS
                            },
                            |_| {
                                exp_calls += 1;
                                SUCCESS
                            },
                            || {
                                exec_calls += 1;
                                SUCCESS
                            },
                        ))
                    },
                );
                assert_eq!(res.code, SUCCESS);
            }
            assert_eq!((vel_calls, exp_calls, exec_calls), (1, 0, 2));
            assert_eq!(state.velocity_scale, Some([1.0, 1.0]));
            assert_eq!(state.exposure_multiplier, None);
        }

        // 4. Panic on the SDK worker invalidates all attempted setter caches, marks the runtime
        //    invalidated, preserves history reset, and causes eviction on next lock.
        {
            let runtime = make_runtime();
            let ctx = Context {
                runtime: Mutex::new(Some(Arc::clone(&runtime))),
                refused: Mutex::new(None),
                recovery: Mutex::new(RecoveryBreaker::default()),
            };
            {
                let mut state = runtime.state.lock().unwrap();
                state.velocity_scale = Some([1.0, 1.0]);
                state.exposure_multiplier = Some(1.0);
                let worker = SdkWorker::spawn("test-xess-panic").unwrap();
                let res = execute_locked_runtime(
                    &mut state,
                    [3.0, 3.0],
                    Some(2.0),
                    [0.25, 0.25],
                    true,
                    |uv, ue, _| {
                        worker
                            .call(move || {
                                run_setters_and_execute(
                                    uv,
                                    ue,
                                    |_, _| SUCCESS,
                                    |_| panic!("simulated XeSS setter panic"),
                                    || SUCCESS,
                                )
                            })
                            .map_err(|_| ())
                    },
                );
                assert_eq!(res.code, -1000);
                assert_eq!(res.failed_what, "XeSS SDK worker");
                assert!(!res.executed);
                assert!(res.invalidated);
                assert_eq!(state.velocity_scale, None);
                assert_eq!(state.exposure_multiplier, None);
                assert!(state.pending_history_reset);
                assert!(!state.had_nonzero_jitter);
                assert!(state.invalidated);
            }
            assert!(try_lock_valid_runtime(&ctx, &runtime).is_none());
            assert!(ctx.runtime.lock().unwrap().is_none());
        }

        // 5. Failed Execute after successful setters invalidates the runtime, preserves pending
        //    history reset, and prevents reuse via `try_lock_valid_runtime`.
        {
            let runtime = make_runtime();
            let ctx = Context {
                runtime: Mutex::new(Some(Arc::clone(&runtime))),
                refused: Mutex::new(None),
                recovery: Mutex::new(RecoveryBreaker::default()),
            };
            {
                let mut state = runtime.state.lock().unwrap();
                let res = execute_locked_runtime(
                    &mut state,
                    [1.0, 1.0],
                    Some(0.5),
                    [0.25, -0.25],
                    true,
                    |uv, ue, _| {
                        Ok(run_setters_and_execute(
                            uv,
                            ue,
                            |_, _| SUCCESS,
                            |_| SUCCESS,
                            || -1000,
                        ))
                    },
                );
                assert_eq!(res.code, -1000);
                assert_eq!(res.failed_what, "xessD3D12Execute");
                assert!(res.executed);
                assert!(res.invalidated);
                assert!(state.pending_history_reset);
                assert!(!state.had_nonzero_jitter);
                assert!(state.invalidated);
            }
            assert!(try_lock_valid_runtime(&ctx, &runtime).is_none());
            assert!(ctx.runtime.lock().unwrap().is_none());
        }

        // 6. Early rejection helper preserves title.reset on a live runtime without losing it.
        {
            let runtime = make_runtime();
            let ctx = Context {
                runtime: Mutex::new(Some(Arc::clone(&runtime))),
                refused: Mutex::new(None),
                recovery: Mutex::new(RecoveryBreaker::default()),
            };
            preserve_pending_reset(&ctx, false);
            assert!(!runtime.state.lock().unwrap().pending_history_reset);
            preserve_pending_reset(&ctx, true);
            assert!(runtime.state.lock().unwrap().pending_history_reset);
        }
    }
}
