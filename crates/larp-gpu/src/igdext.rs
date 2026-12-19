//! Dynamic loader for Intel Graphics Extensions (`igdext64.dll`), scoped
//! strictly to Intel's emulated 64-bit atomics on typed resources for Intel
//! Arc Alchemist (Xe-HPG) GPUs where `D3D12_OPTIONS9::AtomicInt64OnTypedResourceSupported`
//! is `false`.
//!
//! Never bundles or redistributes `igdext64.dll`: discovers it dynamically next
//! to the loaded Intel D3D12 UMD driver (or in `DriverStore` / `System32` /
//! `LARP_IGDEXT_PATH`). On Battlemage (Xe2 / B580), NVIDIA, AMD, and Wine/Proton,
//! `igdext64.dll` is never loaded and no `IntelExtContext` is created.
//!
//! ABI definitions match Intel `GameTechDev/d3dext-sdk` `sdk/include/igdext.h`
//! (verified against Intel Arc driver `32.0.101.9175` / Alchemist drivers).

use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
use windows::core::{GUID, HRESULT, Interface};
use windows_sys::Win32::Foundation::{GetLastError, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH,
    LoadLibraryExW, LoadLibraryW,
};
use windows_sys::Win32::System::ProcessStatus::EnumProcessModules;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const INTEL_VENDOR_ID: u32 = 0x8086;

/// Intel's emulation of 64-bit atomics on typed resources is active for the
/// host device (and extension-created R32G32 UAV textures are enabled).
static TYPED_ATOMIC64_EMULATED: AtomicBool = AtomicBool::new(false);
/// Textures created through `_INTC_D3D12_CreateCommittedResource1`.
pub(crate) static EMULATED_TEXTURES: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct IntcExtensionContext {
    _opaque: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct IntcExtensionVersion {
    hw_feature_level: u32,
    api_version: u32,
    revision: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IntcDeviceInfo {
    gpu_max_freq: u32,
    gpu_min_freq: u32,
    gt_generation: u32,
    eu_count: u32,
    package_tdp: u32,
    max_fill_rate: u32,
    gt_generation_name: [u16; 64],
}

impl Default for IntcDeviceInfo {
    fn default() -> Self {
        // SAFETY: plain POD integer array.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IntcDeviceInfo1 {
    base: IntcDeviceInfo,
    gmd_id: u32,
    xe_cores_count: u32,
}

impl Default for IntcDeviceInfo1 {
    fn default() -> Self {
        // SAFETY: plain POD fields.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
struct IntcExtensionInfo {
    requested_extension_version: IntcExtensionVersion,
    intel_device_info: IntcDeviceInfo,
    device_driver_desc: *const u16,
    device_driver_version: *const u16,
    device_driver_build_number: u32,
}

impl Default for IntcExtensionInfo {
    fn default() -> Self {
        // SAFETY: plain POD fields and null pointers.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
struct IntcExtensionInfo1 {
    requested_extension_version: IntcExtensionVersion,
    intel_device_info: IntcDeviceInfo1,
    device_driver_desc: *const u16,
    device_driver_version: *const u16,
    device_driver_build_number: u32,
}

impl Default for IntcExtensionInfo1 {
    fn default() -> Self {
        // SAFETY: plain POD fields and null pointers.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct IntcAppInfoVersion {
    major: u32,
    minor: u32,
    patch: u32,
    reserved: u32,
}

#[repr(C)]
struct IntcExtensionAppInfo1 {
    application_name: *const u16,
    application_version: IntcAppInfoVersion,
    engine_name: *const u16,
    engine_version: IntcAppInfoVersion,
}

/// MSVC x64 C++ inheritance layout (`INTC_D3D12_RESOURCE_DESC_0002`, 32 bytes).
#[repr(C)]
struct IntcD3d12ResourceDesc {
    d3d12_desc: *const D3D12_RESOURCE_DESC,
    texture2d_array_mip_pack: i32,
}

#[repr(C)]
struct IntcD3d12ResourceDesc0001 {
    base: IntcD3d12ResourceDesc,
    emulated_typed_64bit_atomics: i32,
}

#[repr(C)]
struct IntcD3d12ResourceDesc0002 {
    base: IntcD3d12ResourceDesc0001,
    resource_flag_cpu_visible_video_memory: i32,
}

/// `INTC_D3D12_FEATURE`.
#[repr(C)]
struct IntcD3d12Feature {
    emulated_typed_64bit_atomics: i32,
}

const _: () = assert!(size_of::<IntcExtensionVersion>() == 12);
const _: () = assert!(size_of::<IntcDeviceInfo>() == 152);
const _: () = assert!(size_of::<IntcDeviceInfo1>() == 160);
const _: () = assert!(size_of::<IntcExtensionInfo>() == 192);
const _: () = assert!(size_of::<IntcExtensionInfo1>() == 200);
const _: () = assert!(size_of::<IntcExtensionAppInfo1>() == 48);
const _: () = assert!(size_of::<IntcD3d12ResourceDesc>() == 16);
const _: () = assert!(size_of::<IntcD3d12ResourceDesc0001>() == 24);
const _: () = assert!(size_of::<IntcD3d12ResourceDesc0002>() == 32);
const _: () = assert!(
    std::mem::offset_of!(IntcD3d12ResourceDesc0001, emulated_typed_64bit_atomics) == 16
);
const _: () = assert!(
    std::mem::offset_of!(IntcD3d12ResourceDesc0002, resource_flag_cpu_visible_video_memory) == 24
);
const _: () = assert!(size_of::<IntcD3d12Feature>() == 4);

type FnGetSupportedVersions = unsafe extern "system" fn(
    device: *const c_void,
    versions: *mut IntcExtensionVersion,
    count: *mut u32,
) -> HRESULT;
type FnCreateContext1 = unsafe extern "system" fn(
    device: *const c_void,
    out_ctx: *mut *mut IntcExtensionContext,
    info: *mut IntcExtensionInfo,
    app_info: *const IntcExtensionAppInfo1,
) -> HRESULT;
type FnCreateContext2 = unsafe extern "system" fn(
    device: *const c_void,
    out_ctx: *mut *mut IntcExtensionContext,
    info: *mut IntcExtensionInfo1,
    app_info: *const IntcExtensionAppInfo1,
) -> HRESULT;
type FnDestroyContext = unsafe extern "system" fn(ctx: *mut *mut IntcExtensionContext) -> HRESULT;
type FnCreateCommittedResource1 = unsafe extern "system" fn(
    ctx: *mut IntcExtensionContext,
    heap_props: *const D3D12_HEAP_PROPERTIES,
    heap_flags: D3D12_HEAP_FLAGS,
    desc: *const IntcD3d12ResourceDesc0002,
    initial_state: D3D12_RESOURCE_STATES,
    optimized_clear: *const D3D12_CLEAR_VALUE,
    riid: *const GUID,
    out_resource: *mut *mut c_void,
) -> HRESULT;
type FnSetFeatureSupport = unsafe extern "system" fn(
    ctx: *mut IntcExtensionContext,
    feature: *const IntcD3d12Feature,
) -> HRESULT;

struct IntelExtensionsLib {
    _module: usize,
    path: PathBuf,
    get_supported_versions: FnGetSupportedVersions,
    create_context1: Option<FnCreateContext1>,
    create_context2: Option<FnCreateContext2>,
    destroy_context: FnDestroyContext,
    create_committed_resource1: Option<FnCreateCommittedResource1>,
    set_feature_support: Option<FnSetFeatureSupport>,
}

// SAFETY: `igdext64.dll` stays loaded for the process lifetime and exports are process-global.
unsafe impl Send for IntelExtensionsLib {}
unsafe impl Sync for IntelExtensionsLib {}

struct RawExtCtx(*mut IntcExtensionContext);

// SAFETY: `IntelExtContext::ctx` wraps `RawExtCtx` in a `Mutex`.
unsafe impl Send for RawExtCtx {}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn module_path(module: HMODULE) -> Option<PathBuf> {
    if module.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 1024];
    // SAFETY: valid buffer and module handle.
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

fn discover_igdext_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("LARP_IGDEXT_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                out.push(p);
            } else if p.is_dir() {
                let dll = p.join("igdext64.dll");
                if dll.is_file() {
                    out.push(dll);
                }
            }
        }
    }

    const KNOWN_UMDS: [&str; 7] = [
        "igd12umd64.dll",
        "igd12um64xel.dll",
        "igd12um64xe.dll",
        "igd12dxva64.dll",
        "igd10iumd64.dll",
        "igc-default64.dll",
        "igc64.dll",
    ];
    for name in KNOWN_UMDS {
        let w = wide_z(name);
        // SAFETY: null-terminated UTF-16 module name.
        let h = unsafe { GetModuleHandleW(w.as_ptr()) };
        if let Some(p) = module_path(h)
            && let Some(dir) = p.parent()
        {
            let candidate = dir.join("igdext64.dll");
            if candidate.is_file() && !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }

    let mut mods = vec![std::ptr::null_mut(); 512];
    let mut needed = 0u32;
    // SAFETY: `GetCurrentProcess()` + valid output slice.
    let ok = unsafe {
        EnumProcessModules(
            GetCurrentProcess(),
            mods.as_mut_ptr(),
            (mods.len() * size_of::<HMODULE>()) as u32,
            &mut needed,
        )
    };
    if ok != 0 {
        let count = (needed as usize / size_of::<HMODULE>()).min(mods.len());
        for &m in &mods[..count] {
            if let Some(p) = module_path(m)
                && let Some(fname) = p.file_name().and_then(|n| n.to_str())
            {
                let lower = fname.to_ascii_lowercase();
                if (lower.starts_with("igd12") || lower.starts_with("igc") || lower.starts_with("igdgmm"))
                    && let Some(dir) = p.parent()
                {
                    let candidate = dir.join("igdext64.dll");
                    if candidate.is_file() && !out.contains(&candidate) {
                        out.push(candidate);
                    }
                }
            }
        }
    }

    if let Ok(windir) = std::env::var("SystemRoot").or_else(|_| std::env::var("WINDIR")) {
        let repo = PathBuf::from(windir)
            .join("System32")
            .join("DriverStore")
            .join("FileRepository");
        if let Ok(entries) = std::fs::read_dir(&repo) {
            let mut found: Vec<(std::time::SystemTime, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                    if !name.starts_with("iigd") {
                        return None;
                    }
                    let dll = e.path().join("igdext64.dll");
                    let meta = std::fs::metadata(&dll).ok()?;
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    Some((mtime, dll))
                })
                .collect();
            found.sort_by_key(|b| std::cmp::Reverse(b.0));
            for (_, dll) in found {
                if !out.contains(&dll) {
                    out.push(dll);
                }
            }
        }
    }
    out
}

unsafe fn proc_addr<T>(module: HMODULE, symbol: &'static CStr) -> Option<T> {
    // SAFETY: `module` is live and `symbol` is a valid C string; `T` is a fn pointer.
    let raw = unsafe { GetProcAddress(module, symbol.as_ptr().cast()) }?;
    Some(unsafe { std::mem::transmute_copy::<_, T>(&raw) })
}

fn load_extensions_library(vendor_id: u32) -> Option<&'static IntelExtensionsLib> {
    if vendor_id != INTEL_VENDOR_ID {
        return None;
    }
    static LIB: OnceLock<Option<IntelExtensionsLib>> = OnceLock::new();
    LIB.get_or_init(|| {
        let mut handle: HMODULE = std::ptr::null_mut();
        let mut loaded_path = PathBuf::new();
        for path in discover_igdext_paths() {
            let w = wide_path(&path);
            // SAFETY: null-terminated path to installed Intel driver DLL.
            let h = unsafe {
                LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH)
            };
            if !h.is_null() {
                handle = h;
                loaded_path = path;
                break;
            }
        }
        if handle.is_null() {
            let w = wide_z("igdext64.dll");
            // SAFETY: standard DLL search fallback.
            let h = unsafe { LoadLibraryW(w.as_ptr()) };
            if !h.is_null() {
                handle = h;
                loaded_path = module_path(h).unwrap_or_else(|| PathBuf::from("igdext64.dll"));
            }
        }
        if handle.is_null() {
            // SAFETY: thread-local Win32 error code.
            let err = unsafe { GetLastError() };
            tracing::info!(win32_error = err, "igdext64.dll not loaded; using standard D3D12 paths");
            return None;
        }
        // SAFETY: `handle` is a valid loaded `igdext64.dll`.
        unsafe {
            let get_supported_versions =
                proc_addr::<FnGetSupportedVersions>(handle, c"_INTC_D3D12_GetSupportedVersions")?;
            let destroy_context =
                proc_addr::<FnDestroyContext>(handle, c"_INTC_DestroyDeviceExtensionContext")?;
            let create_context2 =
                proc_addr::<FnCreateContext2>(handle, c"_INTC_D3D12_CreateDeviceExtensionContext2");
            let create_context1 =
                proc_addr::<FnCreateContext1>(handle, c"_INTC_D3D12_CreateDeviceExtensionContext1");
            if create_context2.is_none() && create_context1.is_none() {
                tracing::warn!(
                    path = %loaded_path.display(),
                    "igdext64.dll missing CreateDeviceExtensionContext"
                );
                return None;
            }
            let create_committed_resource1 = proc_addr::<FnCreateCommittedResource1>(
                handle,
                c"_INTC_D3D12_CreateCommittedResource1",
            );
            let set_feature_support =
                proc_addr::<FnSetFeatureSupport>(handle, c"_INTC_D3D12_SetFeatureSupport");
            tracing::info!(
                path = %loaded_path.display(),
                has_ctx2 = create_context2.is_some(),
                has_set_feature_support = set_feature_support.is_some(),
                has_create_committed_resource1 = create_committed_resource1.is_some(),
                "loaded Intel igdext64.dll dynamically for typed atomic64 emulation"
            );
            Some(IntelExtensionsLib {
                _module: handle as usize,
                path: loaded_path,
                get_supported_versions,
                create_context1,
                create_context2,
                destroy_context,
                create_committed_resource1,
                set_feature_support,
            })
        }
    })
    .as_ref()
}

fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: NUL-terminated UTF-16 string from driver, capped at 512 chars.
    unsafe {
        while len < 512 && *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

/// `LARP_TYPED_ATOMIC64`: auto-ON unless `0`/`off`/`false`/`no`.
fn typed_atomic64_wanted(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// `LARP_TYPED_ATOMIC64_TEXTURES`: auto-ON unless `0`/`off`/`false`/`no`.
fn emulated_textures_wanted(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether `before_host_device` should probe this adapter for typed atomic64 emulation.
fn should_probe_emulation(wanted: bool, vendor_id: u32, wine: bool) -> bool {
    wanted && vendor_id == INTEL_VENDOR_ID && !wine
}

/// Whether to load `igdext64.dll` and request emulated typed 64-bit atomics:
/// only when `OPTIONS9::AtomicInt64OnTypedResourceSupported` is confirmed `false`
/// (Alchemist Xe-HPG). Returns `false` on B580 (`Some(true)`) and failed queries (`None`).
fn should_enable_emulation(native_typed_atomic64: Option<bool>) -> bool {
    native_typed_atomic64 == Some(false)
}

/// Whether emulated typed 64-bit atomics were enabled for the host device.
pub(crate) fn typed_atomic64_emulated() -> bool {
    TYPED_ATOMIC64_EMULATED.load(Ordering::Relaxed)
}

/// Clears the emulated flag if the host device ends up not being native Windows Intel.
pub(crate) fn clear_typed_atomic64_emulated() {
    TYPED_ATOMIC64_EMULATED.store(false, Ordering::Relaxed);
}

/// Auto-ON on native Windows Intel GPUs that lack native typed 64-bit atomics
/// (`D3D12_OPTIONS9::AtomicInt64OnTypedResourceSupported == false`, i.e., Arc
/// Alchemist / Xe-HPG). Battlemage (Xe2 / B580) reports `true`, so this logs once
/// and returns without loading `igdext64.dll`. Non-Intel GPUs and Wine return
/// immediately.
///
/// The emulation setting only reaches devices created after `SetFeatureSupport`
/// in the same process, so it is applied on a temporary device released before
/// the host device is created. Runtime-only (`Cache: NONE`).
pub(crate) fn before_host_device(adapter: &IDXGIAdapter1) {
    if !typed_atomic64_wanted(std::env::var("LARP_TYPED_ATOMIC64").ok().as_deref()) {
        tracing::info!("64-bit atomics on typed resources: emulation disabled (LARP_TYPED_ATOMIC64=0)");
        return;
    }
    // SAFETY: plain DXGI query.
    let Ok(desc) = (unsafe { adapter.GetDesc1() }) else { return };
    if !should_probe_emulation(true, desc.VendorId, crate::host::on_wine()) {
        return;
    }
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: temporary probe device; released at the end of this function.
    if unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
        return;
    }
    let Some(device) = device else { return };
    // Skip adapters without enhanced barriers (they will be rejected by `create_host_device`).
    let mut o12 = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
    // SAFETY: writes `o12` of the given size.
    let o12_ok = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS12,
            (&raw mut o12).cast(),
            size_of_val(&o12) as u32,
        )
    }
    .is_ok();
    if !o12_ok || !o12.EnhancedBarriersSupported.as_bool() {
        return;
    }
    let mut native = D3D12_FEATURE_DATA_D3D12_OPTIONS9::default();
    // SAFETY: writes `native` of the given size.
    let asked = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS9,
            (&raw mut native).cast(),
            size_of_val(&native) as u32,
        )
    };
    let native_support = asked.is_ok().then_some(native.AtomicInt64OnTypedResourceSupported.as_bool());
    if !should_enable_emulation(native_support) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| match native_support {
            Some(true) => tracing::info!(
                "64-bit atomics on typed resources: the card has its own (skipping igdext64.dll)"
            ),
            _ => tracing::debug!(
                "64-bit atomics on typed resources: OPTIONS9 query failed (skipping igdext64.dll)"
            ),
        });
        return;
    }
    let Some(context) = IntelExtContext::new(&device, desc.VendorId) else { return };
    let Some(set) = context.lib.set_feature_support else {
        tracing::warn!(
            "64-bit atomics on typed resources: this igdext64.dll has no SetFeatureSupport (LARP_TYPED_ATOMIC64)"
        );
        return;
    };
    let raw = context.ctx.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: live extension context and valid feature struct.
    let result = unsafe { set(raw.0, &IntcD3d12Feature { emulated_typed_64bit_atomics: 1 }) };
    drop(raw);
    tracing::info!(
        ?result,
        "64-bit atomics on typed resources: Intel's emulation asked for (LARP_TYPED_ATOMIC64)"
    );
    if result.is_ok()
        && emulated_textures_wanted(std::env::var("LARP_TYPED_ATOMIC64_TEXTURES").ok().as_deref())
    {
        TYPED_ATOMIC64_EMULATED.store(true, Ordering::Relaxed);
    }
}

fn needs_emulated_atomic64_when(emulated: bool, format: u32, flags: u32, samples: u32) -> bool {
    // R32G32_TYPELESS, R32G32_UINT, R32G32_SINT.
    const R32G32: [u32; 3] = [15, 17, 18];
    const UNORDERED: u32 = 0x4;
    emulated && flags & UNORDERED != 0 && samples <= 1 && R32G32.contains(&format)
}

/// Whether a title texture of DXGI `format` with resource `flags` must be created
/// through Intel's extension for emulated 64-bit typed atomics. Plain textures
/// lack the extension's internal layout, causing RGB/purple dots on glass/hair.
pub(crate) fn needs_emulated_atomic64(format: u32, flags: u32, samples: u32) -> bool {
    needs_emulated_atomic64_when(typed_atomic64_emulated(), format, flags, samples)
}

/// Legacy resource state for an enhanced barrier layout, for creation through
/// Intel's extension (which takes legacy `D3D12_RESOURCE_STATES`); `None` otherwise.
pub(crate) fn legacy_state_of_layout(layout: u32) -> Option<D3D12_RESOURCE_STATES> {
    Some(match layout {
        0 => D3D12_RESOURCE_STATE_COMMON,
        3 => D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        6 => D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
        7 => D3D12_RESOURCE_STATE_COPY_SOURCE,
        8 => D3D12_RESOURCE_STATE_COPY_DEST,
        _ => return None,
    })
}

pub(crate) struct IntelExtContext {
    device: ID3D12Device,
    lib: &'static IntelExtensionsLib,
    ctx: Mutex<RawExtCtx>,
}

impl Drop for IntelExtContext {
    fn drop(&mut self) {
        let raw = self.ctx.get_mut().unwrap_or_else(|e| e.into_inner());
        if !raw.0.is_null() {
            // SAFETY: exclusive `&mut self` on drop; valid context handle.
            let _ = unsafe { (self.lib.destroy_context)(&mut raw.0) };
            raw.0 = std::ptr::null_mut();
        }
    }
}

impl IntelExtContext {
    pub(crate) fn new(device: &ID3D12Device, vendor_id: u32) -> Option<Self> {
        let lib = load_extensions_library(vendor_id)?;
        let raw_dev = device.as_raw();

        let mut count = 0u32;
        // SAFETY: two-step count + fill query per `igdext.h`.
        let hr = unsafe { (lib.get_supported_versions)(raw_dev, std::ptr::null_mut(), &mut count) };
        if hr.is_err() || count == 0 {
            return None;
        }
        let mut versions = vec![IntcExtensionVersion::default(); count as usize];
        // SAFETY: `versions` has room for `count` elements.
        let hr = unsafe { (lib.get_supported_versions)(raw_dev, versions.as_mut_ptr(), &mut count) };
        if hr.is_err() || count == 0 {
            return None;
        }
        versions.truncate(count as usize);
        let chosen = versions
            .iter()
            .copied()
            .max_by_key(|v| (v.hw_feature_level, v.api_version, v.revision))?;

        let app_name = wide_z("larp");
        let engine_name = wide_z("larp-D3D12X");
        let app_info = IntcExtensionAppInfo1 {
            application_name: app_name.as_ptr(),
            application_version: IntcAppInfoVersion { major: 0, minor: 6, patch: 0, reserved: 0 },
            engine_name: engine_name.as_ptr(),
            engine_version: IntcAppInfoVersion { major: 1, minor: 0, patch: 0, reserved: 0 },
        };

        let mut ctx: *mut IntcExtensionContext = std::ptr::null_mut();
        let mut xe_cores = 0u32;
        let mut gmd_id = 0u32;
        let mut driver_build = 0u32;
        let mut driver_ver = String::new();
        let mut used_ctx2 = false;

        if let Some(create2) = lib.create_context2 {
            let mut info = IntcExtensionInfo1 {
                requested_extension_version: chosen,
                ..Default::default()
            };
            // SAFETY: valid device and sized `IntcExtensionInfo1`.
            let hr = unsafe { create2(raw_dev, &mut ctx, &mut info, &app_info) };
            if hr.is_ok() && !ctx.is_null() {
                used_ctx2 = true;
                xe_cores = info.intel_device_info.xe_cores_count;
                gmd_id = info.intel_device_info.gmd_id;
                driver_build = info.device_driver_build_number;
                driver_ver = wide_ptr_to_string(info.device_driver_version);
            } else {
                ctx = std::ptr::null_mut();
            }
        }
        if ctx.is_null()
            && let Some(create1) = lib.create_context1
        {
            let mut info = IntcExtensionInfo {
                requested_extension_version: chosen,
                ..Default::default()
            };
            // SAFETY: valid device and sized `IntcExtensionInfo`.
            let hr = unsafe { create1(raw_dev, &mut ctx, &mut info, &app_info) };
            if hr.is_ok() && !ctx.is_null() {
                driver_build = info.device_driver_build_number;
                driver_ver = wide_ptr_to_string(info.device_driver_version);
            } else {
                ctx = std::ptr::null_mut();
            }
        }
        if ctx.is_null() {
            return None;
        }

        tracing::info!(
            path = %lib.path.display(),
            ctx_api = if used_ctx2 { "Context2" } else { "Context1" },
            ext_version = format_args!("{}.{}.{}", chosen.hw_feature_level, chosen.api_version, chosen.revision),
            xe_cores,
            gmd_id = format_args!("{gmd_id:#x}"),
            driver = %driver_ver,
            driver_build,
            "Intel D3D12 extension context initialized for typed atomic64 emulation"
        );

        Some(Self {
            device: device.clone(),
            lib,
            ctx: Mutex::new(RawExtCtx(ctx)),
        })
    }

    /// Returns true once the underlying D3D12 device is removed/hung.
    /// `igdext64.dll` dereferences null pointers internally if queried after removal.
    fn device_removed(&self) -> bool {
        // SAFETY: read-only status query on a live D3D12 device reference.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    /// Creates a title texture for Intel's emulated 64-bit typed atomics
    /// ([`needs_emulated_atomic64`]) via `_INTC_D3D12_CreateCommittedResource1`.
    pub(crate) fn create_emulated_atomic64_texture(
        &self,
        desc: &D3D12_RESOURCE_DESC,
        state: D3D12_RESOURCE_STATES,
        clear: Option<*const D3D12_CLEAR_VALUE>,
    ) -> Option<ID3D12Resource> {
        if self.device_removed() {
            return None;
        }
        let create_fn = self.lib.create_committed_resource1?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let ext_desc = IntcD3d12ResourceDesc0002 {
            base: IntcD3d12ResourceDesc0001 {
                base: IntcD3d12ResourceDesc { d3d12_desc: desc, texture2d_array_mip_pack: 0 },
                emulated_typed_64bit_atomics: 1,
            },
            resource_flag_cpu_visible_video_memory: 0,
        };
        let guard = self.ctx.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0.is_null() {
            return None;
        }
        let mut raw_res: *mut c_void = std::ptr::null_mut();
        // SAFETY: context lock held; valid descriptor, clear value, and IID.
        let hr = unsafe {
            create_fn(
                guard.0,
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &ext_desc,
                state,
                clear.unwrap_or(std::ptr::null()),
                &ID3D12Resource::IID,
                &mut raw_res,
            )
        };
        drop(guard);
        if hr.is_err() || raw_res.is_null() {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(
                    ?hr,
                    ?desc,
                    "64-bit atomics on typed resources: Intel's extension refused a texture; made as before (said once)"
                );
            });
            return None;
        }
        let n = EMULATED_TEXTURES.fetch_add(1, Ordering::Relaxed);
        if n == 0 {
            tracing::info!(
                width = desc.Width,
                height = desc.Height,
                format = desc.Format.0,
                "64-bit atomics on typed resources: textures for them are made through Intel's extension (LARP_TYPED_ATOMIC64_TEXTURES=0: as before)"
            );
        }
        // SAFETY: owned COM `ID3D12Resource` from `CreateCommittedResource1`.
        Some(unsafe { ID3D12Resource::from_raw(raw_res) })
    }
}

#[cfg(test)]
mod atomic64_tests {
    use super::*;

    #[test]
    fn defaults_on_and_respects_kill_switches() {
        for v in [None, Some(""), Some("1"), Some(" 1 "), Some("on"), Some("ON"), Some("true")] {
            assert!(typed_atomic64_wanted(v), "{v:?}");
            assert!(emulated_textures_wanted(v), "{v:?}");
        }
        for v in [Some("0"), Some(" 0 "), Some("off"), Some("OFF"), Some("false"), Some("no")] {
            assert!(!typed_atomic64_wanted(v), "{v:?}");
            assert!(!emulated_textures_wanted(v), "{v:?}");
        }
    }

    #[test]
    fn skips_b580_non_intel_and_wine() {
        // Only native Windows Intel probes.
        assert!(should_probe_emulation(true, INTEL_VENDOR_ID, false));
        assert!(!should_probe_emulation(false, INTEL_VENDOR_ID, false));
        assert!(!should_probe_emulation(true, INTEL_VENDOR_ID, true));
        assert!(!should_probe_emulation(true, 0x10de, false));
        assert!(!should_probe_emulation(true, 0x1002, false));
        // B580 / Xe2 reports native support == true -> skip without loading igdext64.dll.
        assert!(!should_enable_emulation(Some(true)));
        assert!(!should_enable_emulation(None));
        // Alchemist / Xe-HPG reports native support == false -> enable emulation.
        assert!(should_enable_emulation(Some(false)));
    }

    #[test]
    fn only_unordered_r32g32_textures_take_the_emulation() {
        assert!(needs_emulated_atomic64_when(true, 15, 0x5, 1));
        assert!(needs_emulated_atomic64_when(true, 17, 0x4, 1));
        assert!(needs_emulated_atomic64_when(true, 18, 0x4, 1));
        assert!(!needs_emulated_atomic64_when(false, 17, 0x4, 1));
        assert!(!needs_emulated_atomic64_when(true, 17, 0x1, 1));
        assert!(!needs_emulated_atomic64_when(true, 16, 0x4, 1));
        assert!(!needs_emulated_atomic64_when(true, 17, 0x4, 4));
        assert!(!needs_emulated_atomic64_when(true, 41, 0x4, 1));
        assert_eq!(legacy_state_of_layout(0), Some(D3D12_RESOURCE_STATE_COMMON));
        assert_eq!(legacy_state_of_layout(3), Some(D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
        assert_eq!(legacy_state_of_layout(6), Some(D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE));
        assert_eq!(legacy_state_of_layout(7), Some(D3D12_RESOURCE_STATE_COPY_SOURCE));
        assert_eq!(legacy_state_of_layout(8), Some(D3D12_RESOURCE_STATE_COPY_DEST));
        assert_eq!(legacy_state_of_layout(2), None);
    }
}
