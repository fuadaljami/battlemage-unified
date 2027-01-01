//! System Doctor, DXGI hardware detection, Windows Developer Mode (D2),
//! NVIDIA shader heap helper, cache size walk, and closed-enum folder opener.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::paths::{ResolvedPaths, is_reparse_point};
use crate::runner::strip_ansi;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpuVendor {
    Intel,
    Nvidia,
    Amd,
    Unknown,
}

impl GpuVendor {
    pub fn from_pci_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x8086 => Self::Intel,
            0x10DE => Self::Nvidia,
            0x1002 => Self::Amd,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareInfo {
    pub gpu_name: Option<String>,
    pub vendor: GpuVendor,
    pub vendor_id: u32,
    pub device_id: u32,
    pub vram_mb: u64,
    #[serde(default)]
    pub is_uma: bool,
    #[serde(default)]
    pub local_budget_mb: u64,
    pub driver_version: String,
    pub rebar_status: String,
    pub logical_cores: usize,
    pub total_ram_mb: u64,
    pub commit_limit_mb: u64,
    pub os_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoctorSeverity {
    Ok,
    Warn,
    Problem,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorCheck {
    pub id: String,
    pub title: String,
    pub severity: DoctorSeverity,
    pub detail: String,
    pub action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub hardware: HardwareInfo,
    pub dev_mode_enabled: Option<bool>,
    pub power_plan_name: String,
    pub power_plan_guid: Option<String>,
    pub proxy_dlls_found: Vec<String>,
    pub checks: Vec<DoctorCheck>,
    #[serde(default)]
    pub legacy_settings_issues: Vec<crate::settings_io::LegacySettingIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevModeResult {
    pub enabled: bool,
    pub cancelled: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NvProfileResult {
    pub applied: bool,
    pub cancelled: bool,
    pub exit_code: Option<i32>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheDirStats {
    pub path: String,
    pub exists: bool,
    pub total_bytes: u64,
    pub file_count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaleCacheStats {
    pub stale_files: u64,
    pub stale_bytes: u64,
    pub stale_dirs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheInfo {
    pub cache: Option<CacheDirStats>,
    pub pipeline_cache: Option<CacheDirStats>,
    pub total_bytes: u64,
    #[serde(default)]
    pub stale_files: u64,
    #[serde(default)]
    pub stale_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanCacheResult {
    pub removed_files: u64,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OpenFolderKind {
    Cache,
    Data,
    Logs,
    Snapshots,
    Game,
    Saves,
    Xess,
    Fsr,
    Dlss,
}

pub fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Resolves the D3D12 Agility SDK directory (`<runner_dir>\D3D12`) containing `D3D12Core.dll`
/// strictly beside the selected runner (`larp_exe`). Never falls back to an unrelated nested
/// directory or the launcher executable's own directory.
pub fn resolve_agility_dir(larp_exe: Option<&Path>) -> Option<PathBuf> {
    let exe = larp_exe?;
    let parent = exe.parent()?;
    let dir = parent.join("D3D12");
    dir.join("D3D12Core.dll").is_file().then_some(dir)
}

/// Validates and encodes a runner-staged Agility SDK directory as a strict ASCII/ANSI `CString`
/// with a trailing path separator for `ID3D12SDKConfiguration1::CreateDeviceFactory` (`LPCSTR`).
/// Never uses `to_string_lossy()`; rejects non-UTF-8, `U+FFFD`, non-ASCII, empty, and NUL paths.
fn encode_agility_sdk_path(dir: &Path) -> Option<std::ffi::CString> {
    let raw = dir.to_str()?;
    if raw.is_empty() || raw.contains('\u{FFFD}') || !raw.is_ascii() || raw.contains('\0') {
        return None;
    }
    let mut normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        raw.to_owned()
    };
    if normalized.is_empty() {
        return None;
    }
    if !normalized.ends_with('\\') && !normalized.ends_with('/') {
        normalized.push('\\');
    }
    std::ffi::CString::new(normalized).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum D3d12ProbeRuntime {
    Agility,
    Inbox,
    None,
}

impl D3d12ProbeRuntime {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Agility => "agility",
            Self::Inbox => "inbox",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct D3d12CapsSample {
    arch_hr: i32,
    opt_hr: i32,
    uma: bool,
    gpu_upload_heap_supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct D3d12ProbeOutcome {
    rebar_status: String,
    is_uma: bool,
    options_runtime: D3d12ProbeRuntime,
    arch_runtime: D3d12ProbeRuntime,
    sdk_version: Option<u32>,
}

impl D3d12ProbeOutcome {
    fn unknown() -> Self {
        Self {
            rebar_status: "Unknown".to_owned(),
            is_uma: false,
            options_runtime: D3d12ProbeRuntime::None,
            arch_runtime: D3d12ProbeRuntime::None,
            sdk_version: None,
        }
    }
}

trait D3d12ProbeBackend {
    type SdkConfig;
    type Factory;
    type Device;

    fn get_sdk_configuration(&mut self) -> (i32, Option<Self::SdkConfig>);
    fn create_device_factory(
        &mut self,
        sdk_cfg: &Self::SdkConfig,
        sdk_version: u32,
        sdk_path: &std::ffi::CStr,
    ) -> (i32, Option<Self::Factory>);
    fn factory_create_device(
        &mut self,
        factory: &Self::Factory,
        adapter_luid: u64,
    ) -> (i32, Option<Self::Device>);
    fn inbox_create_device(&mut self, adapter_luid: u64) -> (i32, Option<Self::Device>);
    fn query_caps(&mut self, device: &Self::Device) -> D3d12CapsSample;
    fn release_device(&mut self, device: Self::Device);
    fn release_factory(&mut self, factory: Self::Factory);
    fn release_sdk_config(&mut self, sdk_cfg: Self::SdkConfig);
}

/// Probes runner-staged Agility SDK FIRST (strictly paired with the DLL's own parsed SDK version,
/// a valid ASCII/ANSI `LPCSTR` path, and the target adapter LUID), falling back to inbox
/// `D3D12CreateDevice` when staging is absent, invalid, unrepresentable, or fails. Every non-null
/// COM handle acquired from the backend is released in reverse order on every exit path.
fn probe_d3d12_caps_with_backend<B: D3d12ProbeBackend>(
    backend: &mut B,
    adapter_luid: u64,
    agility_dir: Option<&Path>,
) -> D3d12ProbeOutcome {
    let mut arch_hr = -1;
    let mut opt_hr = -1;
    let mut uma_flag = false;
    let mut gpu_upload_flag = false;
    let mut options_runtime = D3d12ProbeRuntime::None;
    let mut arch_runtime = D3d12ProbeRuntime::None;
    let mut used_sdk_version = None;

    if let Some(dir) = agility_dir
        && let Some(sdk_path_c) = encode_agility_sdk_path(dir)
        && let Ok(dll_bytes) = fs::read(dir.join("D3D12Core.dll"))
        && let Some(sdk_ver) = parse_d3d12_sdk_version(&dll_bytes)
    {
        let (cfg_hr, sdk_cfg_opt) = backend.get_sdk_configuration();
        if let Some(sdk_cfg) = sdk_cfg_opt {
            if cfg_hr >= 0 {
                let (fac_hr, factory_opt) =
                    backend.create_device_factory(&sdk_cfg, sdk_ver, &sdk_path_c);
                if let Some(factory) = factory_opt {
                    if fac_hr >= 0 {
                        let (dev_hr, dev_opt) =
                            backend.factory_create_device(&factory, adapter_luid);
                        if let Some(device) = dev_opt {
                            if dev_hr >= 0 {
                                let sample = backend.query_caps(&device);
                                if sample.opt_hr >= 0 {
                                    opt_hr = sample.opt_hr;
                                    gpu_upload_flag = sample.gpu_upload_heap_supported;
                                    options_runtime = D3d12ProbeRuntime::Agility;
                                    used_sdk_version = Some(sdk_ver);
                                }
                                if sample.arch_hr >= 0 {
                                    arch_hr = sample.arch_hr;
                                    uma_flag = sample.uma;
                                    arch_runtime = D3d12ProbeRuntime::Agility;
                                    used_sdk_version = Some(sdk_ver);
                                }
                            }
                            backend.release_device(device);
                        }
                    }
                    backend.release_factory(factory);
                }
            }
            backend.release_sdk_config(sdk_cfg);
        }
    }

    if opt_hr < 0 || arch_hr < 0 {
        let (inbox_hr, inbox_opt) = backend.inbox_create_device(adapter_luid);
        if let Some(device) = inbox_opt {
            if inbox_hr >= 0 {
                let sample = backend.query_caps(&device);
                if opt_hr < 0 && sample.opt_hr >= 0 {
                    opt_hr = sample.opt_hr;
                    gpu_upload_flag = sample.gpu_upload_heap_supported;
                    options_runtime = D3d12ProbeRuntime::Inbox;
                }
                if arch_hr < 0 && sample.arch_hr >= 0 {
                    arch_hr = sample.arch_hr;
                    uma_flag = sample.uma;
                    arch_runtime = D3d12ProbeRuntime::Inbox;
                }
            }
            backend.release_device(device);
        }
    }

    let rebar_status = if opt_hr < 0 {
        "Unknown".to_owned()
    } else if gpu_upload_flag {
        "Enabled".to_owned()
    } else {
        "Disabled".to_owned()
    };
    let is_uma = arch_hr >= 0 && uma_flag;
    D3d12ProbeOutcome {
        rebar_status,
        is_uma,
        options_runtime,
        arch_runtime,
        sdk_version: used_sdk_version,
    }
}

fn format_probe_runtime(outcome: &D3d12ProbeOutcome) -> String {
    let label = |rt: D3d12ProbeRuntime| match (rt, outcome.sdk_version) {
        (D3d12ProbeRuntime::Agility, Some(v)) => format!("agility SDK {v}"),
        _ => rt.as_str().to_owned(),
    };
    if outcome.options_runtime == outcome.arch_runtime {
        format!("runtime: {}", label(outcome.options_runtime))
    } else {
        format!(
            "runtime: {} (options), {} (architecture)",
            label(outcome.options_runtime),
            label(outcome.arch_runtime)
        )
    }
}

/// Parses the exported `D3D12SDKVersion` data symbol from a PE32+ `D3D12Core.dll`
/// (matching `apps/larp/src/agility.rs`), with a safe `VS_FIXEDFILEINFO` fallback.
pub fn parse_d3d12_sdk_version(dll: &[u8]) -> Option<u32> {
    exported_d3d12_sdk_version(dll)
        .filter(|v| (4..10_000).contains(v))
        .or_else(|| agility_file_sdk_version(dll))
}

fn agility_file_sdk_version(dll: &[u8]) -> Option<u32> {
    let signature = 0xFEEF_04BD_u32.to_le_bytes();
    let at = dll.windows(4).position(|w| w == signature)?;
    let most = u32::from_le_bytes(dll.get(at + 8..at + 12)?.try_into().ok()?);
    let (major, minor) = (most >> 16, most & 0xffff);
    (major == 1 && (600..10_000).contains(&minor)).then_some(minor)
}

fn exported_d3d12_sdk_version(dll: &[u8]) -> Option<u32> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(dll.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(dll.get(at..at + 4)?.try_into().ok()?));
    let pe = u32_at(0x3c)? as usize;
    (dll.get(pe..pe + 4)? == b"PE\0\0").then_some(())?;
    let sections = usize::from(u16_at(pe + 6)?);
    let optional = pe + 24;
    (u16_at(optional)? == 0x20b).then_some(())?;
    let header = usize::from(u16_at(pe + 20)?);
    let table = optional.checked_add(header)?;
    (header >= 120).then_some(())?;
    (u32_at(optional + 108)? >= 1).then_some(())?;
    let (exports_rva, exports_size) = (u32_at(optional + 112)?, u32_at(optional + 116)?);
    (exports_rva != 0 && exports_size != 0).then_some(())?;
    let offset = |rva: u32| -> Option<usize> {
        (0..sections).find_map(|i| {
            let s = table.checked_add(i.checked_mul(40)?)?;
            let (size, va, raw_size, raw) = (
                u32_at(s + 8)?,
                u32_at(s + 12)?,
                u32_at(s + 16)?,
                u32_at(s + 20)?,
            );
            let end = va.checked_add(size.max(raw_size))?;
            if va <= rva && rva < end {
                return (rva - va).checked_add(raw).map(|off| off as usize);
            }
            None
        })
    };
    let exports = offset(exports_rva)?;
    let functions = u32_at(exports + 20)? as usize;
    let count = u32_at(exports + 24)? as usize;
    let functions_at = offset(u32_at(exports + 28)?)?;
    let names_at = offset(u32_at(exports + 32)?)?;
    let ordinals_at = offset(u32_at(exports + 36)?)?;
    let forwarders = exports_rva.checked_add(exports_size)?;
    let forwarded = |rva: u32| (exports_rva..forwarders).contains(&rva);
    (0..count).find_map(|i| {
        let name = offset(u32_at(names_at.checked_add(4 * i)?)?)?;
        if dll.get(name..name + 16)? != b"D3D12SDKVersion\0" {
            return None;
        }
        let ordinal = usize::from(u16_at(ordinals_at.checked_add(2 * i)?)?);
        if ordinal >= functions {
            return None;
        }
        let target = u32_at(functions_at.checked_add(4 * ordinal)?)?;
        if forwarded(target) {
            return None;
        }
        u32_at(offset(target)?)
    })
}

#[cfg(windows)]
pub fn detect_hardware() -> HardwareInfo {
    detect_hardware_with_agility(None)
}

#[cfg(windows)]
pub fn detect_hardware_with_agility(agility_dir: Option<&Path>) -> HardwareInfo {
    detect_hardware_with_agility_and_runtime(agility_dir).0
}

#[cfg(windows)]
fn detect_hardware_with_agility_and_runtime(
    agility_dir: Option<&Path>,
) -> (HardwareInfo, D3d12ProbeOutcome) {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
        DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter1,
        IDXGIAdapter3, IDXGIFactory1, IDXGIFactory6,
    };
    use windows::Win32::System::SystemInformation::{
        GlobalMemoryStatusEx, MEMORYSTATUSEX, OSVERSIONINFOW,
    };
    use windows::core::Interface;

    let primary_adapter = unsafe {
        CreateDXGIFactory1::<IDXGIFactory1>().ok().and_then(|factory| {
            let preferred = factory.cast::<IDXGIFactory6>().ok();
            (0u32..)
                .map_while(|index| {
                    preferred
                        .as_ref()
                        .map_or_else(
                            || factory.EnumAdapters1(index),
                            |f6| {
                                f6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                                    index,
                                    DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                                )
                            },
                        )
                        .ok()
                })
                .filter_map(|adapter| adapter.GetDesc1().ok().map(|desc| (adapter, desc)))
                .find(|(_, desc)| (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0)
        })
    };

    let (gpu_name, vendor_id, device_id, vram_mb, shared_mb) = match &primary_adapter {
        Some((_, desc)) => {
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .trim()
                .to_owned();
            (
                (!name.is_empty()).then_some(name),
                desc.VendorId,
                desc.DeviceId,
                (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
                (desc.SharedSystemMemory as u64) / (1024 * 1024),
            )
        }
        None => (None, 0, 0, 0, 0),
    };

    let probe_outcome = primary_adapter.as_ref().map_or_else(
        D3d12ProbeOutcome::unknown,
        |(adapter, desc)| {
            let adapter_luid = (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
                | u64::from(desc.AdapterLuid.LowPart);
            probe_d3d12_adapter_caps(adapter, adapter_luid, agility_dir)
        },
    );
    let rebar_status = probe_outcome.rebar_status.clone();
    let is_uma = probe_outcome.is_uma;

    let local_budget_mb = primary_adapter
        .as_ref()
        .and_then(|(adapter, _)| {
            let adapter3 = adapter.cast::<IDXGIAdapter3>().ok()?;
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            // SAFETY: plain DXGI local memory budget query on live adapter.
            unsafe {
                adapter3
                    .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
                    .ok()?;
            }
            Some(info.Budget / (1024 * 1024))
        })
        .unwrap_or(if is_uma { shared_mb } else { 0 });

    let driver_version = query_gpu_driver_version(vendor_id, device_id)
        .unwrap_or_else(|| "unknown".to_owned());

    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let (total_ram_mb, commit_limit_mb) = if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
        (
            mem.ullTotalPhys / (1024 * 1024),
            mem.ullTotalPageFile / (1024 * 1024),
        )
    } else {
        (0, 0)
    };

    let mut ver = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let os_version = if unsafe { RtlGetVersion(&mut ver) }.is_ok() {
        let label = if ver.dwBuildNumber >= 22000 {
            "Windows 11"
        } else {
            "Windows 10"
        };
        format!(
            "{label} ({}.{}.{})",
            ver.dwMajorVersion, ver.dwMinorVersion, ver.dwBuildNumber
        )
    } else {
        "Windows".to_owned()
    };

    let hw = HardwareInfo {
        gpu_name,
        vendor: GpuVendor::from_pci_id(vendor_id),
        vendor_id,
        device_id,
        vram_mb,
        is_uma,
        local_budget_mb,
        driver_version,
        rebar_status,
        logical_cores: std::thread::available_parallelism().map_or(1, usize::from),
        total_ram_mb,
        commit_limit_mb,
        os_version,
    };
    (hw, probe_outcome)
}

/// Probes GPU Upload Heap support (`D3D12_FEATURE_D3D12_OPTIONS16::GPUUploadHeapSupported`) and UMA
/// (`D3D12_FEATURE_ARCHITECTURE1::UMA`) on the given DXGI adapter using raw COM vtable calls so no
/// extra `windows` crate features are required.
///
/// Tries the selected runner's staged Agility SDK (`D3D12\D3D12Core.dll`) FIRST via
/// `D3D12GetInterface(CLSID_D3D12SDKConfiguration)` -> `ID3D12SDKConfiguration1::CreateDeviceFactory`
/// -> `ID3D12DeviceFactory::CreateDevice`, and falls back to inbox `D3D12CreateDevice` when staging
/// is absent, corrupt, non-ASCII/unrepresentable as `LPCSTR`, missing the interface, or fails.
#[cfg(windows)]
fn probe_d3d12_adapter_caps(
    adapter: &windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
    adapter_luid: u64,
    agility_dir: Option<&Path>,
) -> D3d12ProbeOutcome {
    use std::ffi::{CStr, c_void};
    use windows::core::{GUID, Interface};

    const D3D_FEATURE_LEVEL_11_0: u32 = 0xb000;
    // Verified against Windows SDK `10.0.26100.0/um/d3d12.idl`:
    // `D3D12_FEATURE_ARCHITECTURE1 = 16`, `D3D12_FEATURE_D3D12_OPTIONS16 = 45`.
    const D3D12_FEATURE_ARCHITECTURE1: u32 = 16;
    const D3D12_FEATURE_D3D12_OPTIONS16: u32 = 45;
    const IID_ID3D12_DEVICE: GUID = GUID::from_values(
        0x1898_19f1,
        0x1db6,
        0x4b57,
        [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
    );
    const CLSID_D3D12_SDK_CONFIGURATION: GUID = GUID::from_values(
        0x7cda_6aca,
        0xa03e,
        0x49c8,
        [0x94, 0x58, 0x03, 0x34, 0xd2, 0x0e, 0x07, 0xce],
    );
    const IID_ID3D12_SDK_CONFIGURATION1: GUID = GUID::from_values(
        0x8aaf_9303,
        0xad25,
        0x48b9,
        [0x9a, 0x57, 0xd9, 0xc3, 0x7e, 0x00, 0x9d, 0x9f],
    );
    const IID_ID3D12_DEVICE_FACTORY: GUID = GUID::from_values(
        0x61f3_07d3,
        0xd34e,
        0x4e7c,
        [0x83, 0x74, 0x3b, 0xa4, 0xde, 0x23, 0xcc, 0xcb],
    );
    // IUnknown: 0 QueryInterface, 1 AddRef, 2 Release
    const VTABLE_RELEASE: usize = 2;
    // ID3D12Device: 13 CheckFeatureSupport
    const VTABLE_CHECK_FEATURE_SUPPORT: usize = 13;
    // ID3D12SDKConfiguration1: 3 SetSDKVersion, 4 CreateDeviceFactory
    const VTABLE_CREATE_DEVICE_FACTORY: usize = 4;
    // ID3D12DeviceFactory: 9 CreateDevice
    const VTABLE_FACTORY_CREATE_DEVICE: usize = 9;

    #[repr(C)]
    #[derive(Default)]
    struct D3D12FeatureDataArchitecture1 {
        node_index: u32,
        tile_based_renderer: i32,
        uma: i32,
        cache_coherent_uma: i32,
        isolated_mmu: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct D3D12FeatureDataOptions16 {
        dynamic_depth_bias_supported: i32,
        gpu_upload_heap_supported: i32,
    }

    #[link(name = "d3d12")]
    unsafe extern "system" {
        fn D3D12CreateDevice(
            p_adapter: *mut c_void,
            minimum_feature_level: u32,
            riid: *const GUID,
            pp_device: *mut *mut c_void,
        ) -> i32;
        fn D3D12GetInterface(
            rclsid: *const GUID,
            riid: *const GUID,
            ppv_debug: *mut *mut c_void,
        ) -> i32;
    }

    type ReleaseFn = unsafe extern "system" fn(this: *mut c_void) -> u32;
    type CheckFeatureSupportFn = unsafe extern "system" fn(
        this: *mut c_void,
        feature: u32,
        feature_support_data: *mut c_void,
        feature_support_data_size: u32,
    ) -> i32;
    type CreateDeviceFactoryFn = unsafe extern "system" fn(
        this: *mut c_void,
        sdk_version: u32,
        sdk_path: *const std::ffi::c_char,
        riid: *const GUID,
        ppv_factory: *mut *mut c_void,
    ) -> i32;
    type FactoryCreateDeviceFn = unsafe extern "system" fn(
        this: *mut c_void,
        adapter: *mut c_void,
        feature_level: u32,
        riid: *const GUID,
        ppv_device: *mut *mut c_void,
    ) -> i32;

    unsafe fn release_com(ptr: *mut c_void) {
        if !ptr.is_null() {
            unsafe {
                let vtable = *(ptr as *const *const *const c_void);
                let release_fn: ReleaseFn = std::mem::transmute(*vtable.add(VTABLE_RELEASE));
                release_fn(ptr);
            }
        }
    }

    struct WindowsD3d12ProbeBackend {
        adapter_raw: *mut c_void,
        adapter_luid: u64,
    }

    impl D3d12ProbeBackend for WindowsD3d12ProbeBackend {
        type SdkConfig = *mut c_void;
        type Factory = *mut c_void;
        type Device = *mut c_void;

        fn get_sdk_configuration(&mut self) -> (i32, Option<Self::SdkConfig>) {
            let mut sdk_cfg: *mut c_void = std::ptr::null_mut();
            // SAFETY: `CLSID_D3D12_SDK_CONFIGURATION` and `IID_ID3D12_SDK_CONFIGURATION1`
            // are verified against Windows SDK `d3d12.idl`; caller releases any non-null handle.
            let hr = unsafe {
                D3D12GetInterface(
                    &CLSID_D3D12_SDK_CONFIGURATION,
                    &IID_ID3D12_SDK_CONFIGURATION1,
                    &mut sdk_cfg,
                )
            };
            (hr, (!sdk_cfg.is_null()).then_some(sdk_cfg))
        }

        fn create_device_factory(
            &mut self,
            sdk_cfg: &Self::SdkConfig,
            sdk_version: u32,
            sdk_path: &CStr,
        ) -> (i32, Option<Self::Factory>) {
            let mut factory: *mut c_void = std::ptr::null_mut();
            // SAFETY: `sdk_cfg` is a live `ID3D12SDKConfiguration1` pointer, `sdk_path` is a
            // strict ASCII/ANSI NUL-terminated string, and caller releases any non-null handle.
            let hr = unsafe {
                let vtable = *(*sdk_cfg as *const *const *const c_void);
                let create_fac: CreateDeviceFactoryFn =
                    std::mem::transmute(*vtable.add(VTABLE_CREATE_DEVICE_FACTORY));
                create_fac(
                    *sdk_cfg,
                    sdk_version,
                    sdk_path.as_ptr(),
                    &IID_ID3D12_DEVICE_FACTORY,
                    &mut factory,
                )
            };
            (hr, (!factory.is_null()).then_some(factory))
        }

        fn factory_create_device(
            &mut self,
            factory: &Self::Factory,
            adapter_luid: u64,
        ) -> (i32, Option<Self::Device>) {
            debug_assert_eq!(adapter_luid, self.adapter_luid);
            let mut agility_device: *mut c_void = std::ptr::null_mut();
            // SAFETY: `factory` is a live `ID3D12DeviceFactory`, `self.adapter_raw` is the live
            // `IDXGIAdapter1` matching `adapter_luid`, and caller releases any non-null handle.
            let hr = unsafe {
                let vtable = *(*factory as *const *const *const c_void);
                let create_dev: FactoryCreateDeviceFn =
                    std::mem::transmute(*vtable.add(VTABLE_FACTORY_CREATE_DEVICE));
                create_dev(
                    *factory,
                    self.adapter_raw,
                    D3D_FEATURE_LEVEL_11_0,
                    &IID_ID3D12_DEVICE,
                    &mut agility_device,
                )
            };
            (hr, (!agility_device.is_null()).then_some(agility_device))
        }

        fn inbox_create_device(&mut self, adapter_luid: u64) -> (i32, Option<Self::Device>) {
            debug_assert_eq!(adapter_luid, self.adapter_luid);
            let mut device: *mut c_void = std::ptr::null_mut();
            // SAFETY: `self.adapter_raw` is the live `IDXGIAdapter1` matching `adapter_luid`,
            // `IID_ID3D12_DEVICE` points to a valid GUID, and caller releases any non-null handle.
            let hr = unsafe {
                D3D12CreateDevice(
                    self.adapter_raw,
                    D3D_FEATURE_LEVEL_11_0,
                    &IID_ID3D12_DEVICE,
                    &mut device,
                )
            };
            (hr, (!device.is_null()).then_some(device))
        }

        fn query_caps(&mut self, device: &Self::Device) -> D3d12CapsSample {
            let mut arch = D3D12FeatureDataArchitecture1::default();
            let mut options = D3D12FeatureDataOptions16::default();
            // SAFETY: `device` is a live `ID3D12Device` pointer owned by the caller, who releases
            // it immediately after this call.
            let (arch_hr, opt_hr) = unsafe {
                let vtable = *(*device as *const *const *const c_void);
                let check_fn: CheckFeatureSupportFn =
                    std::mem::transmute(*vtable.add(VTABLE_CHECK_FEATURE_SUPPORT));
                let a_res = check_fn(
                    *device,
                    D3D12_FEATURE_ARCHITECTURE1,
                    std::ptr::from_mut(&mut arch).cast::<c_void>(),
                    std::mem::size_of::<D3D12FeatureDataArchitecture1>() as u32,
                );
                let o_res = check_fn(
                    *device,
                    D3D12_FEATURE_D3D12_OPTIONS16,
                    std::ptr::from_mut(&mut options).cast::<c_void>(),
                    std::mem::size_of::<D3D12FeatureDataOptions16>() as u32,
                );
                (a_res, o_res)
            };
            D3d12CapsSample {
                arch_hr,
                opt_hr,
                uma: arch.uma != 0,
                gpu_upload_heap_supported: options.gpu_upload_heap_supported != 0,
            }
        }

        fn release_device(&mut self, device: Self::Device) {
            unsafe { release_com(device) };
        }

        fn release_factory(&mut self, factory: Self::Factory) {
            unsafe { release_com(factory) };
        }

        fn release_sdk_config(&mut self, sdk_cfg: Self::SdkConfig) {
            unsafe { release_com(sdk_cfg) };
        }
    }

    let mut backend = WindowsD3d12ProbeBackend {
        adapter_raw: adapter.as_raw(),
        adapter_luid,
    };
    probe_d3d12_caps_with_backend(&mut backend, adapter_luid, agility_dir)
}

#[cfg(not(windows))]
pub fn detect_hardware_with_agility(_agility_dir: Option<&Path>) -> HardwareInfo {
    detect_hardware()
}

#[cfg(not(windows))]
fn detect_hardware_with_agility_and_runtime(
    _agility_dir: Option<&Path>,
) -> (HardwareInfo, D3d12ProbeOutcome) {
    (detect_hardware(), D3d12ProbeOutcome::unknown())
}

#[cfg(not(windows))]
pub fn detect_hardware() -> HardwareInfo {
    HardwareInfo {
        gpu_name: None,
        vendor: GpuVendor::Unknown,
        vendor_id: 0,
        device_id: 0,
        vram_mb: 0,
        is_uma: false,
        local_budget_mb: 0,
        driver_version: "unknown".to_owned(),
        rebar_status: "Unknown".to_owned(),
        logical_cores: std::thread::available_parallelism().map_or(1, usize::from),
        total_ram_mb: 0,
        commit_limit_mb: 0,
        os_version: std::env::consts::OS.to_owned(),
    }
}

#[cfg(windows)]
fn query_gpu_driver_version(vendor_id: u32, device_id: u32) -> Option<String> {
    if vendor_id == 0 {
        return None;
    }
    let needle = format!("ven_{vendor_id:04x}&dev_{device_id:04x}");
    let base = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
    for idx in 0..16 {
        let subkey = format!(r"{base}\{idx:04}");
        let Some(match_id) = read_hklm_string(&subkey, "MatchingDeviceId") else {
            continue;
        };
        if match_id.to_ascii_lowercase().contains(&needle)
            && let Some(ver) = read_hklm_string(&subkey, "DriverVersion")
            && !ver.trim().is_empty()
        {
            return Some(ver.trim().to_owned());
        }
    }
    None
}

#[cfg(windows)]
fn read_hklm_string(subkey: &str, value_name: &str) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    let sub_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let val_w: Vec<u16> = OsStr::new(value_name).encode_wide().chain(Some(0)).collect();
    let mut hkey = HKEY::default();
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if open.is_err() {
        return None;
    }
    let mut ty = REG_VALUE_TYPE::default();
    let mut size: u32 = 0;
    let probe = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut size),
        )
    };
    if probe.is_err() || ty != REG_SZ || size < 2 || size > 4096 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let read = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if read.is_err() {
        return None;
    }
    let words: Vec<u16> = buf
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = String::from_utf16_lossy(&words)
        .trim_end_matches('\0')
        .to_owned();
    Some(s)
}

#[cfg(windows)]
pub fn read_windows_dev_mode() -> Option<bool> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    let subkey: Vec<u16> =
        OsStr::new(r"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock")
            .encode_wide()
            .chain(Some(0))
            .collect();
    let val_name: Vec<u16> = OsStr::new("AllowDevelopmentWithoutDevLicense")
        .encode_wide()
        .chain(Some(0))
        .collect();

    let mut hkey = HKEY::default();
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if open.is_err() {
        return Some(false);
    }
    let mut ty = REG_VALUE_TYPE::default();
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let res = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if res.is_err() {
        return Some(false);
    }
    Some(ty == REG_DWORD && data != 0)
}

#[cfg(not(windows))]
pub fn read_windows_dev_mode() -> Option<bool> {
    None
}

/// Elevates `reg.exe` via `ShellExecuteExW` (`runas`) with fixed arguments — NO PowerShell interpolation.
#[cfg(windows)]
pub fn enable_dev_mode() -> DevModeResult {
    const FIXED_ARGS: &str = r"add HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock /v AllowDevelopmentWithoutDevLicense /t REG_DWORD /d 1 /f";
    match run_elevated_exe("reg.exe", FIXED_ARGS, None) {
        ElevatedOutcome::Completed(code) => {
            let enabled = read_windows_dev_mode().unwrap_or(false);
            if enabled {
                DevModeResult {
                    enabled: true,
                    cancelled: false,
                    message: "Windows Developer Mode enabled. Restart the game to disable driver background shader work.".to_owned(),
                }
            } else {
                DevModeResult {
                    enabled: false,
                    cancelled: false,
                    message: format!(
                        "reg.exe finished (code {code}) but Developer Mode still reads off."
                    ),
                }
            }
        }
        ElevatedOutcome::Cancelled => DevModeResult {
            enabled: read_windows_dev_mode().unwrap_or(false),
            cancelled: true,
            message: "Administrator prompt was declined (ERROR_CANCELLED 1223). Developer Mode was left unchanged.".to_owned(),
        },
        ElevatedOutcome::Failed(err) => DevModeResult {
            enabled: read_windows_dev_mode().unwrap_or(false),
            cancelled: false,
            message: format!("Failed to elevate reg.exe: {err}"),
        },
    }
}

#[cfg(not(windows))]
pub fn enable_dev_mode() -> DevModeResult {
    DevModeResult {
        enabled: false,
        cancelled: false,
        message: "Windows Developer Mode is only supported on Windows.".to_owned(),
    }
}

/// Extracts the `.exe` basename from a resolved game executable path (if any).
fn game_exe_basename(game_exe: Option<&Path>) -> Option<String> {
    let raw = game_exe?.to_string_lossy();
    let name = raw
        .rsplit(['\\', '/'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if name.to_ascii_lowercase().ends_with(".exe") {
        Some(name.to_owned())
    } else {
        None
    }
}

/// Builds argv for `larp.exe nv-profile --mb <mb> [--exe <basename>]`.
pub fn build_nv_profile_args(mb: u32, game_exe: Option<&Path>) -> Vec<String> {
    let mut args = vec!["nv-profile".to_owned(), "--mb".to_owned(), mb.to_string()];
    if let Some(basename) = game_exe_basename(game_exe) {
        args.push("--exe".to_owned());
        args.push(basename);
    }
    args
}

/// Formats `lpParameters` for elevated `ShellExecuteExW("runas")` invocation,
/// quoting `--exe "<basename>"` safely to match `crates/larp-hle/src/settings/extra.rs`.
pub fn build_nv_profile_elevated_params(mb: u32, game_exe: Option<&Path>) -> String {
    let mut params = format!("nv-profile --mb {mb}");
    if let Some(basename) = game_exe_basename(game_exe) {
        let escaped = basename.replace('"', "\\\"");
        params.push_str(&format!(" --exe \"{escaped}\""));
    }
    params
}

/// Returns `true` when `larp nv-profile` failed due to insufficient privileges and should
/// be retried elevated via UAC (`runas`).
pub fn nv_profile_needs_elevation(exit_code: Option<i32>, stderr: &str) -> bool {
    if exit_code == Some(0) {
        return false;
    }
    if exit_code == Some(2) {
        return true;
    }
    let lower = strip_ansi(stderr).to_ascii_lowercase();
    lower.contains("-137")
        || lower.contains("invalid_user_privilege")
        || lower.contains("administrator")
        || lower.contains("privilege")
}

/// Extracts the last non-empty, ANSI-stripped stderr line for concise error reporting.
fn relevant_stderr_line(stderr: &str) -> Option<String> {
    let cleaned = strip_ansi(stderr);
    cleaned
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .next_back()
        .map(str::to_owned)
}

/// Runs `larp.exe nv-profile --mb <1024|2048> [--exe <basename>]` (exact hyphenated subcommand),
/// elevating via UAC if needed.
pub fn fix_nv_profile(larp_exe: &Path, mb: u32, game_exe: Option<&Path>) -> NvProfileResult {
    if mb != 1024 && mb != 2048 {
        return NvProfileResult {
            applied: false,
            cancelled: false,
            exit_code: None,
            message: "Shader heap size must be 1024 or 2048 MiB.".to_owned(),
        };
    }
    if !larp_exe.is_file() {
        return NvProfileResult {
            applied: false,
            cancelled: false,
            exit_code: None,
            message: format!("larp.exe not found at {}", larp_exe.display()),
        };
    }

    let args = build_nv_profile_args(mb, game_exe);
    let output = hidden_command(larp_exe).args(&args).output();

    match output {
        Ok(out) if out.status.success() => NvProfileResult {
            applied: true,
            cancelled: false,
            exit_code: out.status.code(),
            message: format!("NVIDIA shader heap set to {mb} MiB."),
        },
        Ok(out) => {
            let code = out.status.code();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if nv_profile_needs_elevation(code, &stderr) {
                #[cfg(windows)]
                {
                    let params = build_nv_profile_elevated_params(mb, game_exe);
                    let exe_str = larp_exe.to_string_lossy().into_owned();
                    let cwd = larp_exe.parent().map(|p| p.to_string_lossy().into_owned());
                    match run_elevated_exe(&exe_str, &params, cwd.as_deref()) {
                        ElevatedOutcome::Completed(0) => NvProfileResult {
                            applied: true,
                            cancelled: false,
                            exit_code: Some(0),
                            message: format!("NVIDIA shader heap set to {mb} MiB (elevated)."),
                        },
                        ElevatedOutcome::Completed(elev_code) => NvProfileResult {
                            applied: false,
                            cancelled: false,
                            exit_code: Some(elev_code as i32),
                            message: format!("larp nv-profile exited with code {elev_code}."),
                        },
                        ElevatedOutcome::Cancelled => NvProfileResult {
                            applied: false,
                            cancelled: true,
                            exit_code: Some(1223),
                            message: "Administrator prompt was declined (ERROR_CANCELLED 1223)."
                                .to_owned(),
                        },
                        ElevatedOutcome::Failed(err) => NvProfileResult {
                            applied: false,
                            cancelled: false,
                            exit_code: None,
                            message: format!("Failed to elevate larp nv-profile: {err}"),
                        },
                    }
                }
                #[cfg(not(windows))]
                {
                    NvProfileResult {
                        applied: false,
                        cancelled: false,
                        exit_code: code,
                        message: "Administrator rights required to update NVIDIA profile."
                            .to_owned(),
                    }
                }
            } else {
                let message = match relevant_stderr_line(&stderr) {
                    Some(detail) => format!(
                        "larp nv-profile failed (exit {}): {detail}",
                        code.map_or_else(|| "?".to_owned(), |c| c.to_string())
                    ),
                    None => format!("larp nv-profile failed with exit code {code:?}."),
                };
                NvProfileResult {
                    applied: false,
                    cancelled: false,
                    exit_code: code,
                    message,
                }
            }
        }
        Err(e) => NvProfileResult {
            applied: false,
            cancelled: false,
            exit_code: None,
            message: format!("Failed to run larp nv-profile: {e}"),
        },
    }
}

#[cfg(windows)]
enum ElevatedOutcome {
    Completed(u32),
    Cancelled,
    Failed(String),
}

#[cfg(windows)]
fn run_elevated_exe(file: &str, params: &str, dir: Option<&str>) -> ElevatedOutcome {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::PCWSTR;

    let verb_w: Vec<u16> = OsStr::new("runas").encode_wide().chain(Some(0)).collect();
    let file_w: Vec<u16> = OsStr::new(file).encode_wide().chain(Some(0)).collect();
    let params_w: Vec<u16> = OsStr::new(params).encode_wide().chain(Some(0)).collect();
    let dir_w: Option<Vec<u16>> =
        dir.map(|d| OsStr::new(d).encode_wide().chain(Some(0)).collect());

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

    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if let Err(err) = ok {
        let last = unsafe { GetLastError() };
        if last == ERROR_CANCELLED || (err.code().0 as u32 & 0xFFFF) == ERROR_CANCELLED.0 {
            return ElevatedOutcome::Cancelled;
        }
        return ElevatedOutcome::Failed(format!("{err}"));
    }

    let mut exit_code: u32 = 0;
    if !sei.hProcess.is_invalid() {
        unsafe {
            let _ = WaitForSingleObject(sei.hProcess, 60_000);
            let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
            let _ = CloseHandle(sei.hProcess);
        }
    }
    ElevatedOutcome::Completed(exit_code)
}

/// Maps well-known Windows power scheme GUIDs to canonical English fallback names
/// when `PowerReadFriendlyName` is unavailable or returns empty.
pub fn canonical_power_plan_name(guid: &str) -> Option<&'static str> {
    match guid.trim().to_ascii_lowercase().as_str() {
        "381b4222-f694-41f0-9685-ff5bb260df2e" => Some("Balanced"),
        "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c" => Some("High Performance"),
        "a1841308-3541-4fab-bc81-f71556f20b4a" => Some("Power Saver"),
        "e9a42b02-d5df-448d-aa00-03f14749eb61" => Some("Ultimate Performance"),
        _ => None,
    }
}

/// Decodes a NUL-terminated UTF-16LE byte slice (as returned by `PowerReadFriendlyName`).
pub fn decode_utf16le_z(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units).trim().to_owned()
}

/// Resolves the display name for a power scheme from an optional UTF-16LE friendly name
/// and its canonical GUID string.
pub fn resolve_power_plan_name(friendly_utf16: Option<&[u8]>, guid: Option<&str>) -> String {
    if let Some(raw) = friendly_utf16 {
        let decoded = decode_utf16le_z(raw);
        if !decoded.is_empty() {
            return decoded;
        }
    }
    if let Some(g) = guid {
        if let Some(canonical) = canonical_power_plan_name(g) {
            return canonical.to_owned();
        }
        return "Custom Power Plan".to_owned();
    }
    "Unknown".to_owned()
}

#[cfg(windows)]
fn format_win32_guid_lower(g: &windows::core::GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

/// Queries the active Windows power plan via Win32 `PowerGetActiveScheme` + `PowerReadFriendlyName`
/// (`powrprof.dll`), decoding UTF-16LE directly (no `powercfg` subprocess or OEM codepage mojibake)
/// with canonical GUID fallback.
#[cfg(windows)]
pub fn query_power_plan() -> (String, Option<String>) {
    use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS, HLOCAL, LocalFree};
    use windows::Win32::System::Power::{PowerGetActiveScheme, PowerReadFriendlyName};
    use windows::core::GUID;

    let mut scheme_ptr: *mut GUID = std::ptr::null_mut();
    let err = unsafe { PowerGetActiveScheme(None, &mut scheme_ptr) };
    if err != ERROR_SUCCESS || scheme_ptr.is_null() {
        return ("Unknown".to_owned(), None);
    }
    let guid = unsafe { *scheme_ptr };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(scheme_ptr.cast())));
    }

    let guid_str = format_win32_guid_lower(&guid);
    let mut size: u32 = 0;
    let probe = unsafe { PowerReadFriendlyName(None, Some(&guid), None, None, None, &mut size) };
    let friendly_bytes = if (probe == ERROR_SUCCESS || probe == ERROR_MORE_DATA)
        && size >= 2
        && size <= 4096
    {
        let mut buf = vec![0u8; size as usize];
        let mut out_size = size;
        let read_err = unsafe {
            PowerReadFriendlyName(
                None,
                Some(&guid),
                None,
                None,
                Some(buf.as_mut_ptr()),
                &mut out_size,
            )
        };
        if read_err == ERROR_SUCCESS {
            buf.truncate((out_size as usize).min(buf.len()));
            Some(buf)
        } else {
            None
        }
    } else {
        None
    };

    let name = resolve_power_plan_name(friendly_bytes.as_deref(), Some(&guid_str));
    (name, Some(guid_str))
}

#[cfg(not(windows))]
pub fn query_power_plan() -> (String, Option<String>) {
    ("Unknown".to_owned(), None)
}

/// Strictly advisory commit-limit and pagefile check. Warns clearly when commit limit is
/// `< 32 GB` or configured pagefile (`commit_limit - total_ram`) is `< 16 GB` to prevent
/// `#20560` OOM crashes. NEVER mutates Windows registry (`action: None`).
pub fn commit_limit_pagefile_check(total_ram_mb: u64, commit_limit_mb: u64) -> DoctorCheck {
    const MIN_COMMIT_MB: u64 = 32 * 1024;
    const MIN_PAGEFILE_MB: u64 = 16 * 1024;
    const INSTRUCTIONS: &str = "Open Windows System Properties -> Advanced -> Performance Settings -> Advanced -> Virtual memory -> Change, and set a system-managed or at least 16 GB pagefile (32 GB+ total commit limit).";

    let commit_gb = commit_limit_mb / 1024;
    let ram_gb = total_ram_mb / 1024;
    let pagefile_mb = commit_limit_mb.saturating_sub(total_ram_mb);
    let pagefile_gb = pagefile_mb / 1024;

    let (severity, detail) = if commit_limit_mb == 0 {
        (
            DoctorSeverity::Warn,
            "Could not query Windows virtual memory commit limit.".to_owned(),
        )
    } else if commit_limit_mb < MIN_COMMIT_MB {
        (
            DoctorSeverity::Problem,
            format!(
                "Total commit limit is {commit_gb} GB (< 32 GB recommended; RAM {ram_gb} GB, pagefile ~{pagefile_gb} GB). Low virtual memory causes out-of-memory crashes. {INSTRUCTIONS}"
            ),
        )
    } else if total_ram_mb > 0 && pagefile_mb < MIN_PAGEFILE_MB {
        (
            DoctorSeverity::Warn,
            format!(
                "Windows pagefile is ~{pagefile_gb} GB (< 16 GB recommended; RAM {ram_gb} GB, commit limit {commit_gb} GB). Increase pagefile size to prevent out-of-memory crashes during shader/streaming spikes. {INSTRUCTIONS}"
            ),
        )
    } else {
        (
            DoctorSeverity::Ok,
            format!("RAM: {ram_gb} GB, Pagefile: ~{pagefile_gb} GB, Commit limit: {commit_gb} GB."),
        )
    };

    DoctorCheck {
        id: "commit_limit".to_owned(),
        title: "System Memory & Pagefile".to_owned(),
        severity,
        detail,
        action: None,
    }
}

pub fn parse_powercfg_output(output: &str) -> (String, Option<String>) {
    // Example: "Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced)"
    let guid = output.split_whitespace().find(|tok| {
        tok.len() == 36
            && tok.chars().enumerate().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => c == '-',
                _ => c.is_ascii_hexdigit(),
            })
    });
    let name = output
        .rfind('(')
        .and_then(|start| output[start + 1..].find(')').map(|end| &output[start + 1..start + 1 + end]))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown");
    (name.to_owned(), guid.map(|g| g.to_ascii_lowercase()))
}

#[cfg(windows)]
fn free_disk_gb(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;

    let probe = existing_ancestor(path)?;
    let wide: Vec<u16> = probe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail: u64 = 0;
    let ok = unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut avail), None, None) };
    ok.ok().map(|_| avail / (1024 * 1024 * 1024))
}

#[cfg(not(windows))]
fn free_disk_gb(_path: &Path) -> Option<u64> {
    None
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    for anc in path.ancestors() {
        if anc.exists() {
            return Some(anc.to_path_buf());
        }
    }
    None
}

fn detect_proxy_dlls(larp_exe: Option<&str>) -> Vec<String> {
    let Some(exe) = larp_exe else {
        return Vec::new();
    };
    let Some(dir) = Path::new(exe).parent() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for dll in ["winmm.dll", "dxgi.dll"] {
        if dir.join(dll).is_file() {
            found.push(dll.to_owned());
        }
    }
    found
}

pub fn rebar_check(rebar_status: &str, vendor: GpuVendor) -> DoctorCheck {
    let (severity, detail) = match (rebar_status, vendor) {
        ("Enabled", _) => (
            DoctorSeverity::Ok,
            "D3D12 reports GPU Upload Heap support.".to_owned(),
        ),
        ("Disabled", GpuVendor::Intel) => (
            DoctorSeverity::Warn,
            "Intel Arc: D3D12 did not report GPU Upload Heap support. Check driver and BIOS settings.".to_owned(),
        ),
        ("Disabled", _) => (
            DoctorSeverity::Ok,
            "D3D12 did not report GPU Upload Heap support. This does not establish BIOS ReBAR status.".to_owned(),
        ),
        _ => (
            DoctorSeverity::Warn,
            "Could not determine GPU Upload Heap support via D3D12. On Windows 10, inbox D3D12 needs bin\\D3D12\\D3D12Core.dll (Agility SDK) to query GPU Upload Heap — BIOS ReBAR may still be enabled.".to_owned(),
        ),
    };
    DoctorCheck {
        id: "rebar".to_owned(),
        title: "D3D12 GPU Upload Heap".to_owned(),
        severity,
        detail,
        action: None,
    }
}

fn rebar_check_with_runtime(
    rebar_status: &str,
    vendor: GpuVendor,
    outcome: &D3d12ProbeOutcome,
) -> DoctorCheck {
    let mut check = rebar_check(rebar_status, vendor);
    let runtime = format_probe_runtime(outcome);
    if rebar_status == "Unknown" && outcome.options_runtime != D3d12ProbeRuntime::Agility {
        check.detail = format!(
            "{} [{runtime}; an inbox-only limitation does not disqualify a runner-staged Agility run]",
            check.detail
        );
    } else {
        check.detail = format!("{} [{runtime}]", check.detail);
    }
    check
}

pub fn d3d12_agility_check(larp_exe: Option<&str>) -> DoctorCheck {
    let Some(exe) = larp_exe.filter(|s| !s.trim().is_empty()) else {
        return DoctorCheck {
            id: "d3d12_agility".to_owned(),
            title: "D3D12 Agility SDK".to_owned(),
            severity: DoctorSeverity::Problem,
            detail: "larp.exe path is not configured; cannot verify D3D12\\D3D12Core.dll beside larp.exe. Missing Agility SDK DLLs can cause 0x887E0003 on Windows 10 and disable the D3D12 Debug Layer.".to_owned(),
            action: None,
        };
    };
    let larp_dir = Path::new(exe).parent().unwrap_or_else(|| Path::new(""));
    let core_dll = larp_dir.join("D3D12").join("D3D12Core.dll");
    if core_dll.is_file() {
        let has_layers = larp_dir.join("D3D12").join("d3d12SDKLayers.dll").is_file();
        let detail = if has_layers {
            format!(
                "Found D3D12\\D3D12Core.dll and d3d12SDKLayers.dll beside larp.exe ({}).",
                core_dll.display()
            )
        } else {
            format!(
                "Found D3D12\\D3D12Core.dll beside larp.exe ({}). Add d3d12SDKLayers.dll alongside it if you need the D3D12 Debug Layer.",
                core_dll.display()
            )
        };
        DoctorCheck {
            id: "d3d12_agility".to_owned(),
            title: "D3D12 Agility SDK".to_owned(),
            severity: DoctorSeverity::Ok,
            detail,
            action: None,
        }
    } else {
        DoctorCheck {
            id: "d3d12_agility".to_owned(),
            title: "D3D12 Agility SDK".to_owned(),
            severity: DoctorSeverity::Problem,
            detail: format!(
                "Missing {} beside larp.exe. Copy the D3D12\\ folder (D3D12Core.dll + d3d12SDKLayers.dll) next to larp.exe — required to prevent 0x887E0003 on Windows 10 and enable the D3D12 Debug Layer.",
                core_dll.display()
            ),
            action: None,
        }
    }
}

pub fn run_doctor(resolved: &ResolvedPaths) -> DoctorReport {
    let agility_dir = resolve_agility_dir(resolved.larp_exe.as_deref().map(Path::new));
    let (hw, probe_outcome) = detect_hardware_with_agility_and_runtime(agility_dir.as_deref());
    let dev_mode = read_windows_dev_mode();
    let (power_plan_name, power_plan_guid) = query_power_plan();
    let proxy_dlls = detect_proxy_dlls(resolved.larp_exe.as_deref());

    let mut checks = Vec::new();

    // 1. GPU check
    let gpu_detail = match &hw.gpu_name {
        Some(name) if hw.is_uma && hw.local_budget_mb > 0 => format!(
            "{name} ({} MB dedicated / {} MB UMA budget, driver {}, PCI {:04X}:{:04X})",
            hw.vram_mb, hw.local_budget_mb, hw.driver_version, hw.vendor_id, hw.device_id
        ),
        Some(name) => format!(
            "{name} ({} MB VRAM, driver {}, PCI {:04X}:{:04X})",
            hw.vram_mb, hw.driver_version, hw.vendor_id, hw.device_id
        ),
        None => "No hardware DXGI adapter detected.".to_owned(),
    };
    checks.push(DoctorCheck {
        id: "gpu".to_owned(),
        title: "Graphics Adapter".to_owned(),
        severity: if hw.gpu_name.is_some() {
            DoctorSeverity::Ok
        } else {
            DoctorSeverity::Problem
        },
        detail: gpu_detail,
        action: None,
    });

    // 2. Resizable BAR check (with runtime attribution: agility vs inbox)
    checks.push(rebar_check_with_runtime(
        &hw.rebar_status,
        hw.vendor,
        &probe_outcome,
    ));

    // 2b. D3D12 Agility SDK beside larp.exe
    checks.push(d3d12_agility_check(resolved.larp_exe.as_deref()));

    // 3. Power plan check
    let is_power_saver = power_plan_guid
        .as_deref()
        .is_some_and(|g| g.starts_with("a1841308-"));
    checks.push(DoctorCheck {
        id: "power_plan".to_owned(),
        title: "Windows Power Plan".to_owned(),
        severity: if is_power_saver {
            DoctorSeverity::Problem
        } else {
            DoctorSeverity::Ok
        },
        detail: if is_power_saver {
            format!("Active scheme is Power Saver ({power_plan_name}); switch to Balanced or High Performance.")
        } else {
            format!("Active scheme: {power_plan_name}.")
        },
        action: None,
    });

    // 3. Windows Developer Mode
    let (dev_sev, dev_detail, dev_action) = match dev_mode {
        Some(true) => (
            DoctorSeverity::Ok,
            "Windows Developer Mode is enabled (driver background shader compiling can be disabled).".to_owned(),
            None,
        ),
        Some(false) => (
            if hw.vendor == GpuVendor::Intel {
                DoctorSeverity::Problem
            } else {
                DoctorSeverity::Warn
            },
            "Windows Developer Mode is off. Enabling it lets larp disable driver background shader work.".to_owned(),
            Some("enable_dev_mode".to_owned()),
        ),
        None => (
            DoctorSeverity::Warn,
            "Could not read Windows Developer Mode registry key.".to_owned(),
            None,
        ),
    };
    checks.push(DoctorCheck {
        id: "dev_mode".to_owned(),
        title: "Windows Developer Mode".to_owned(),
        severity: dev_sev,
        detail: dev_detail,
        action: dev_action,
    });

    // 4. Commit limit / Pagefile (strictly advisory — NEVER mutate Windows registry)
    checks.push(commit_limit_pagefile_check(
        hw.total_ram_mb,
        hw.commit_limit_mb,
    ));

    // 5. NVIDIA shader heap check
    if hw.vendor == GpuVendor::Nvidia {
        checks.push(DoctorCheck {
            id: "nv_shader_heap".to_owned(),
            title: "NVIDIA Shader Heap".to_owned(),
            severity: DoctorSeverity::Warn,
            detail: "NVIDIA default 512 MiB shader heap can cause 0x887A0005 device removal. Apply 1024 or 2048 MiB via larp nv-profile.".to_owned(),
            action: Some("fix_nv_profile".to_owned()),
        });
    }

    // 6. Free disk space on cache/data drives
    for (id, label, opt_dir) in [
        ("disk_cache", "Cache Drive Free Space", resolved.cache_dir.as_deref()),
        ("disk_data", "Data Drive Free Space", resolved.data_dir.as_deref()),
    ] {
        if let Some(dir) = opt_dir
            && let Some(free_gb) = free_disk_gb(Path::new(dir))
        {
            checks.push(DoctorCheck {
                id: id.to_owned(),
                title: label.to_owned(),
                severity: if free_gb < 20 {
                    DoctorSeverity::Warn
                } else {
                    DoctorSeverity::Ok
                },
                detail: format!("{free_gb} GB free on {dir}."),
                action: None,
            });
        }
    }

    // 7. Proxy DLL warning
    if !proxy_dlls.is_empty() {
        checks.push(DoctorCheck {
            id: "proxy_dlls".to_owned(),
            title: "Proxy DLLs Beside larp.exe".to_owned(),
            severity: DoctorSeverity::Warn,
            detail: format!(
                "Found proxy DLL(s) beside larp.exe: {}. Third-party injectors/proxies can destabilize D3D12.",
                proxy_dlls.join(", ")
            ),
            action: None,
        });
    }

    // 8. Game executable check when game_dir is configured
    if resolved.game_dir.is_some()
        && !resolved
            .game_exe
            .as_deref()
            .is_some_and(|p| Path::new(p).is_file())
    {
        checks.push(DoctorCheck {
            id: "game_exe".to_owned(),
            title: "Game Executable".to_owned(),
            severity: DoctorSeverity::Problem,
            detail: "Game executable not found. Select the ...\\Game\\ subfolder containing MicrosoftGame.config and the game executable, not the outer parent folder.".to_owned(),
            action: None,
        });
    }

    // 9. Legacy / polluted settings hygiene check for non-preset upgraders
    let legacy_settings_issues = crate::settings_io::load_all_settings(
        resolved.settings_ini.as_deref().map(Path::new),
        resolved.menu_style_ini.as_deref().map(Path::new),
        None,
    )
    .ok()
    .map(|snap| crate::settings_io::detect_legacy_settings_issues(&snap.settings, &snap.menu, &hw))
    .unwrap_or_default();

    if !legacy_settings_issues.is_empty() {
        let keys: Vec<String> = legacy_settings_issues
            .iter()
            .map(|i| format!("{}={}", i.key, i.current))
            .collect();
        checks.push(DoctorCheck {
            id: "settings_hygiene".to_owned(),
            title: "Legacy / Polluted Settings".to_owned(),
            severity: DoctorSeverity::Warn,
            detail: format!(
                "Found {} hazardous legacy setting(s): {}. Clean them to restore safe defaults without changing resolution, language, HDR, controls, or upscaler/FG choices.",
                legacy_settings_issues.len(),
                keys.join(", ")
            ),
            action: Some("clean_legacy_settings".to_owned()),
        });
    }

    DoctorReport {
        hardware: hw,
        dev_mode_enabled: dev_mode,
        power_plan_name,
        power_plan_guid,
        proxy_dlls_found: proxy_dlls,
        checks,
        legacy_settings_issues,
    }
}

/// Reparse-point-skipping directory size walk.
pub fn walk_dir_stats(root: &Path) -> CacheDirStats {
    let mut total_bytes: u64 = 0;
    let mut file_count: u64 = 0;
    let exists = fs::symlink_metadata(root).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m));
    if exists {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if is_reparse_point(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(path);
                } else if meta.is_file() {
                    total_bytes = total_bytes.saturating_add(meta.len());
                    file_count = file_count.saturating_add(1);
                }
            }
        }
    }
    CacheDirStats {
        path: root.to_string_lossy().into_owned(),
        exists,
        total_bytes,
        file_count,
    }
}

fn is_same_or_nested_dir(parent: &Path, child: &Path) -> bool {
    if let (Ok(canon_parent), Ok(canon_child)) = (fs::canonicalize(parent), fs::canonicalize(child))
    {
        return canon_child.starts_with(&canon_parent);
    }
    #[cfg(windows)]
    {
        let norm = |p: &Path| {
            p.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_ascii_lowercase()
        };
        let p_str = norm(parent);
        let c_str = norm(child);
        if p_str.is_empty() {
            return false;
        }
        c_str == p_str
            || (c_str.len() > p_str.len()
                && c_str.starts_with(&p_str)
                && c_str.as_bytes()[p_str.len()] == b'\\')
    }
    #[cfg(not(windows))]
    {
        child.starts_with(parent)
    }
}

fn unquote_pipeline_value(value: &str) -> &str {
    value.trim().trim_matches('"').trim()
}

/// Resolves the exact absolute pipelines directory that a child `larp.exe`
/// process will use, mirroring `larp_core::config::pipelines_override`:
/// 1. Never reads inherited `std::env::var("LARP_PIPELINE_CACHE_DIR")`
///    (stripped by `runner::scrub_larp_env`).
/// 2. Checks `LARP_PIPELINE_CACHE_DIR` in `filter_valid_custom_env(custom_env)` first.
/// 3. Else checks `pipeline_cache_dir` in `settings.ini` (when `settings_ini` is
///    `None` and `data_dir` is provided, mirrors `apps/larp/src/warm.rs::find_settings`
///    by inspecting the single 8-ascii-hex-digit subdirectory under `data_dir`).
///    Only empty or ASCII-case-insensitive `"default"` counts as unset — never strips
///    `"auto"`/`"off"`/`"none"`. Fails closed (`Err`) if `data_dir` or `settings.ini`
///    exists on disk as a reparse point / non-regular entry or cannot be read/parsed.
/// 4. Resolves relative override paths against `larp_root` (the child's CWD),
///    failing closed (`Err`) when `larp_root` is missing or not absolute.
/// 5. Falls back to `<cache_dir>/pipelines` when no override is configured.
pub fn resolve_child_pipelines_dir(
    cache_dir: Option<&Path>,
    larp_root: Option<&Path>,
    data_dir: Option<&Path>,
    settings_ini: Option<&Path>,
    custom_env: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>, String> {
    let custom_override = crate::state::filter_valid_custom_env(custom_env)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("LARP_PIPELINE_CACHE_DIR"))
        .and_then(|(_, v)| {
            let cleaned = unquote_pipeline_value(&v);
            (!cleaned.is_empty()).then(|| PathBuf::from(cleaned))
        });

    let discovered_ini = if custom_override.is_none() && settings_ini.is_none() {
        match data_dir {
            Some(dir) => discover_single_title_settings_ini(dir)?,
            None => None,
        }
    } else {
        None
    };
    let effective_ini = settings_ini.or(discovered_ini.as_deref());

    let override_path = if let Some(dir) = custom_override {
        Some(dir)
    } else if let Some(ini_path) = effective_ini {
        match fs::symlink_metadata(ini_path) {
            Ok(meta) => {
                if !meta.is_file() || is_reparse_point(&meta) {
                    return Err(format!(
                        "{} is not a regular file; cannot safely resolve pipeline_cache_dir",
                        ini_path.display()
                    ));
                }
                let snap = crate::settings_io::load_all_settings(Some(ini_path), None, None)
                    .map_err(|e| {
                        format!(
                            "Failed to read {} to resolve pipeline_cache_dir: {e}",
                            ini_path.display()
                        )
                    })?;
                snap.layer
                    .get("pipeline_cache_dir")
                    .map(|v| unquote_pipeline_value(v))
                    .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("default"))
                    .map(PathBuf::from)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(format!(
                    "Failed to inspect {} to resolve pipeline_cache_dir: {e}",
                    ini_path.display()
                ));
            }
        }
    } else {
        None
    };

    if let Some(dir) = override_path {
        let joined = if dir.is_absolute() {
            dir
        } else {
            let root = larp_root.ok_or_else(|| {
                format!(
                    "Relative pipeline_cache_dir '{}' cannot be resolved without a configured LARP root folder.",
                    dir.display()
                )
            })?;
            if !root.is_absolute() {
                return Err(format!(
                    "LARP root folder '{}' must be absolute to resolve relative pipeline_cache_dir '{}'.",
                    root.display(),
                    dir.display()
                ));
            }
            root.join(dir)
        };
        let abs = std::path::absolute(&joined).map_err(|e| {
            format!(
                "Failed to resolve pipeline cache path {}: {e}",
                joined.display()
            )
        })?;
        return Ok(Some(abs));
    }

    match cache_dir {
        Some(c) => {
            let joined = if c.is_absolute() {
                c.join("pipelines")
            } else if let Some(root) = larp_root.filter(|r| r.is_absolute()) {
                root.join(c).join("pipelines")
            } else {
                c.join("pipelines")
            };
            let abs = std::path::absolute(&joined).unwrap_or(joined);
            Ok(Some(abs))
        }
        None => Ok(None),
    }
}

/// Mirrors `apps/larp/src/warm.rs::find_settings`: when `game_dir` is unset
/// (`settings_ini == None`), checks whether `data_dir` has exactly one
/// 8-ASCII-hex-digit subdirectory and returns `<dir>/<8hex>/settings.ini`.
/// Fails closed if `data_dir` or a matching 8-hex entry is a reparse point or
/// cannot be inspected.
fn discover_single_title_settings_ini(data_dir: &Path) -> Result<Option<PathBuf>, String> {
    match fs::symlink_metadata(data_dir) {
        Ok(meta) => {
            if !meta.is_dir() || is_reparse_point(&meta) {
                return Err(format!(
                    "{} is not a regular directory; cannot safely discover title settings.ini",
                    data_dir.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "Failed to inspect {} to discover title settings.ini: {e}",
                data_dir.display()
            ));
        }
    }

    let entries = fs::read_dir(data_dir).map_err(|e| {
        format!(
            "Failed to read {} to discover title settings.ini: {e}",
            data_dir.display()
        )
    })?;

    let mut titles = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            format!(
                "Failed to enumerate {} to discover title settings.ini: {e}",
                data_dir.display()
            )
        })?;
        let name = entry.file_name();
        let is_8hex = name
            .to_str()
            .is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        if !is_8hex {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| {
            format!(
                "Failed to inspect {} to discover title settings.ini: {e}",
                path.display()
            )
        })?;
        if is_reparse_point(&meta) {
            return Err(format!(
                "{} is a reparse point; cannot safely discover title settings.ini",
                path.display()
            ));
        }
        if meta.is_dir() {
            titles.push(path);
        }
    }

    if titles.len() == 1 {
        Ok(Some(titles.pop().unwrap().join("settings.ini")))
    } else {
        Ok(None)
    }
}

/// Collects cache size and stale-cache statistics using an already-resolved
/// pipelines directory (never reads inherited `LARP_PIPELINE_CACHE_DIR`).
pub fn collect_cache_info_at(
    cache_dir: Option<&Path>,
    resolved_pipelines_dir: Option<&Path>,
) -> CacheInfo {
    let default_pipe = cache_dir.map(|c| c.join("pipelines"));
    let is_default_pipe = match (default_pipe.as_deref(), resolved_pipelines_dir) {
        (Some(def), Some(res)) => is_same_or_nested_dir(def, res) && is_same_or_nested_dir(res, def),
        _ => false,
    };

    let effective_pipe = resolved_pipelines_dir.and_then(|p| {
        if is_default_pipe {
            fs::symlink_metadata(p)
                .is_ok_and(|m| m.is_dir() && !is_reparse_point(&m))
                .then(|| p.to_path_buf())
        } else {
            Some(p.to_path_buf())
        }
    });

    let cache = cache_dir.map(walk_dir_stats);
    let pipeline_cache = effective_pipe.as_deref().map(walk_dir_stats);

    let pipe_inside_cache = match (cache_dir, effective_pipe.as_deref()) {
        (Some(c), Some(p)) => {
            let pipe_exists = pipeline_cache.as_ref().is_some_and(|s| s.exists);
            let cache_exists = cache.as_ref().is_some_and(|s| s.exists);
            cache_exists && pipe_exists && is_same_or_nested_dir(c, p)
        }
        _ => false,
    };

    let cache_bytes = cache.as_ref().map_or(0, |c| c.total_bytes);
    let pipe_bytes = pipeline_cache.as_ref().map_or(0, |p| p.total_bytes);
    let total_bytes = if pipe_inside_cache {
        cache_bytes
    } else {
        cache_bytes.saturating_add(pipe_bytes)
    };

    let stale = scan_stale_cache_in(effective_pipe.as_deref());

    CacheInfo {
        cache,
        pipeline_cache,
        total_bytes,
        stale_files: stale.stale_files,
        stale_bytes: stale.stale_bytes,
    }
}

pub fn collect_cache_info(
    cache_dir: Option<&Path>,
    pipeline_cache_dir: Option<&Path>,
) -> CacheInfo {
    let resolved = pipeline_cache_dir
        .map(Path::to_path_buf)
        .or_else(|| cache_dir.map(|c| c.join("pipelines")));
    collect_cache_info_at(cache_dir, resolved.as_deref())
}

fn remove_dir_contents_safe(dir: &Path) -> Result<(u64, u64), String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(format!("Failed to inspect {}: {e}", dir.display())),
    };
    if is_reparse_point(&meta) || !meta.is_dir() {
        return Ok((0, 0));
    }

    let mut removed_files = 0u64;
    let mut freed_bytes = 0u64;
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read entry in {}: {e}", dir.display()))?;
        let path = entry.path();
        let entry_meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if is_reparse_point(&entry_meta) {
            continue;
        }
        if entry_meta.is_dir() {
            let (rf, fb) = remove_dir_contents_safe(&path)?;
            removed_files = removed_files.saturating_add(rf);
            freed_bytes = freed_bytes.saturating_add(fb);
            let _ = fs::remove_dir(&path);
        } else if entry_meta.is_file() {
            let len = entry_meta.len();
            fs::remove_file(&path)
                .map_err(|e| format!("Failed to remove {}: {e}", path.display()))?;
            removed_files = removed_files.saturating_add(1);
            freed_bytes = freed_bytes.saturating_add(len);
        }
    }
    Ok((removed_files, freed_bytes))
}

fn remove_dir_tree_safe(dir: &Path) -> Result<(u64, u64), String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(format!("Failed to inspect {}: {e}", dir.display())),
    };
    if is_reparse_point(&meta) || !meta.is_dir() {
        return Ok((0, 0));
    }
    let stats = remove_dir_contents_safe(dir)?;
    let _ = fs::remove_dir(dir);
    Ok(stats)
}

const WARM_MANIFEST_FILE: &str = "warm-manifest-v1.bin";
const WARM_MANIFEST_MAGIC: &[u8; 8] = b"VICMAN01";
const WARM_MANIFEST_HEADER: usize = 8 + 32;
const WARM_MANIFEST_RECORD: usize = 32;
const MIN_MANIFEST_FOR_IN_DIR_PRUNE: usize = 100;

fn format_hex_lower_16(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Safely parses a `warm-manifest-v1.bin` file:
/// verifies the 8-byte magic `VICMAN01`, skips the 32-byte identity, reads complete
/// 32-byte records (`[title_key: 16B][blob_name: 16B]`, ignoring any torn trailing bytes)
/// into a `title_key -> blob_name` map so later records overwrite earlier ones (matching
/// `crates/larp-gpu/src/pipeline/manifest.rs`), and returns the unique set of lowercase
/// 32-char hex blob names.
/// Returns `None` if missing, reparse point, unreadable, invalid magic, or empty (fail-closed).
fn parse_warm_manifest_file(path: &Path) -> Option<HashSet<String>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if is_reparse_point(&meta) || !meta.is_file() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.len() < WARM_MANIFEST_HEADER || &bytes[..8] != WARM_MANIFEST_MAGIC {
        return None;
    }
    let mut entries: HashMap<[u8; 16], [u8; 16]> = HashMap::new();
    for rec in bytes[WARM_MANIFEST_HEADER..].chunks_exact(WARM_MANIFEST_RECORD) {
        let (key_slice, name_slice) = rec.split_at(16);
        let (Ok(key), Ok(name)) = (key_slice.try_into(), name_slice.try_into()) else {
            continue;
        };
        entries.insert(key, name);
    }
    let set: HashSet<String> = entries
        .into_values()
        .map(|name| format_hex_lower_16(&name))
        .collect();
    (!set.is_empty()).then_some(set)
}

/// Safely parses `warm-manifest-v1.bin` inside `dir`:
/// returns `None` if missing, reparse point, unreadable, invalid magic, or empty (fail-closed).
pub fn parse_warm_manifest_blobs(dir: &Path) -> Option<HashSet<String>> {
    parse_warm_manifest_file(&dir.join(WARM_MANIFEST_FILE))
}

fn is_pix_blobs_dir(dir: &Path) -> bool {
    let lower = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    lower.ends_with("-pix") || lower == "blobs-pix"
}

fn is_warm_manifest_filename(lower: &str) -> bool {
    lower.starts_with("warm-manifest") && lower.ends_with(".bin")
}

/// Checks whether `dir` positively contains at least one recognized LARP pipeline
/// cache artifact (`warm-manifest*.bin`, `warm-bad.txt`, or `<2hex>/<30hex>` shard).
fn has_cache_scope_evidence(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_reparse_point(&meta) {
            continue;
        }
        let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if meta.is_file() {
            if lower == "warm-bad.txt" || is_warm_manifest_filename(&lower) {
                return true;
            }
        } else if meta.is_dir() && is_hex_str(&lower, 2) {
            let Ok(shards) = fs::read_dir(&path) else {
                continue;
            };
            for shard_entry in shards.flatten() {
                let sp = shard_entry.path();
                let Ok(sm) = fs::symlink_metadata(&sp) else {
                    continue;
                };
                if is_reparse_point(&sm) || !sm.is_file() {
                    continue;
                }
                let rest = shard_entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if is_hex_str(&rest, 30) {
                    return true;
                }
            }
        }
    }
    false
}

fn normalize_path_for_compare(p: &Path) -> String {
    let raw = p.to_string_lossy().replace('/', "\\");
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or(raw);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

/// Resolves the deepest existing ancestor via `fs::canonicalize` and re-appends
/// any not-yet-created suffix so lexical aliases and junctions compare cleanly.
fn resolve_canonical_prefix(abs: &Path) -> Result<PathBuf, String> {
    let mut existing = abs.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match fs::canonicalize(&existing) {
            Ok(mut canon) => {
                for part in tail.into_iter().rev() {
                    canon.push(part);
                }
                return Ok(canon);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name().map(|n| n.to_os_string()) else {
                    return Ok(abs.to_path_buf());
                };
                tail.push(name);
                if !existing.pop() {
                    return Ok(abs.to_path_buf());
                }
            }
            Err(e) => {
                return Err(format!(
                    "Failed to canonicalize cache path {}: {e}",
                    existing.display()
                ));
            }
        }
    }
}

/// Rejects any existing symlink/reparse point or non-directory ancestor along `abs`.
fn reject_reparse_ancestors(abs: &Path) -> Result<(), String> {
    use std::path::Component;

    let mut cur = PathBuf::new();
    for comp in abs.components() {
        cur.push(comp.as_os_str());
        if !matches!(comp, Component::Normal(_)) {
            continue;
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_reparse_point(&meta) || !meta.is_dir() {
                    return Err(format!(
                        "Refusing to clean cache folder {}: path component {} is a symlink/reparse point or not a directory",
                        abs.display(),
                        cur.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "Failed to inspect cache path component {}: {e}",
                    cur.display()
                ));
            }
        }
    }
    Ok(())
}

/// Validates that a cache or custom pipelines directory is safe to clean or prune (#1531):
/// rejects filesystem roots (`C:\`, `/`), Windows system folders (`Windows`, `System32`,
/// `Program Files`, `Program Files (x86)`, `ProgramData`, `Users` root), any symlink or
/// reparse point along the path or its ancestors, and directories equal to or containing
/// `game_dir` (comparing both absolute and canonicalized paths, L2).
pub fn validate_safe_cache_dir(dir: &Path, game_dir: Option<&Path>) -> Result<(), String> {
    use std::path::Component;

    let abs = std::path::absolute(dir)
        .map_err(|e| format!("Failed to resolve cache folder {}: {e}", dir.display()))?;

    let normal_parts: Vec<String> = abs
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();

    if normal_parts.is_empty() {
        return Err(format!(
            "Refusing to clean filesystem root directory: {}",
            abs.display()
        ));
    }

    let first = normal_parts[0].as_str();
    let is_windows_system = matches!(
        first,
        "windows" | "program files" | "program files (x86)" | "programdata" | "$recycle.bin"
            | "system volume information"
    ) || (first == "users" && normal_parts.len() <= 2);
    if is_windows_system {
        return Err(format!(
            "Refusing to clean protected system or user-root folder: {}",
            abs.display()
        ));
    }

    reject_reparse_ancestors(&abs)?;
    let canon_abs = resolve_canonical_prefix(&abs)?;

    if let Some(game) = game_dir {
        let game_abs = std::path::absolute(game).unwrap_or_else(|_| game.to_path_buf());
        let canon_game = resolve_canonical_prefix(&game_abs).unwrap_or_else(|_| game_abs.clone());
        for (cand, target) in [(&abs, &game_abs), (&canon_abs, &canon_game)] {
            let a = normalize_path_for_compare(cand);
            let g = normalize_path_for_compare(target);
            if a == g || g.starts_with(&format!("{a}\\")) {
                return Err(format!(
                    "Refusing to clean cache folder {} because it matches or contains the game directory {}",
                    abs.display(),
                    game_abs.display()
                ));
            }
        }
    }

    Ok(())
}

/// Returns true only when `resolved_pipelines_dir` is the usual `<cache_dir>/pipelines`
/// folder (as opposed to a user-chosen custom pipeline cache directory where generic
/// `blobs` / `blobs-pix` folders might belong to unrelated data, #1531).
fn is_usual_pipelines_dir(cache_dir: Option<&Path>, resolved_pipelines_dir: &Path) -> bool {
    let Some(c) = cache_dir else {
        return false;
    };
    let expected = c.join("pipelines");
    match (std::path::absolute(&expected), std::path::absolute(resolved_pipelines_dir)) {
        (Ok(a), Ok(b)) => a
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => expected == resolved_pipelines_dir,
    }
}

/// Strict pipeline blob scope directory validator matching
/// `crates/larp-gpu/src/pipeline/blobs.rs:178-183`:
/// - `"blobs"` or `"blobs-pix"`
/// - Native Windows: `"blobs-windows-v1-<64hex>-<16hex>-(plain|pix)"`
/// - Wine/vkd3d-proton: `"blobs-<nonempty>"` (no path traversal, not malformed
///   `blobs-windows-v1-*`) ONLY when it positively contains cache artifacts
///   (`warm-manifest*.bin`, `warm-bad.txt`, or `<2hex>/<30hex>` blobs).
fn is_valid_blob_scope_dir(dir: &Path) -> bool {
    let Some(name) = dir.file_name() else {
        return false;
    };
    let lower = name.to_string_lossy().to_ascii_lowercase();
    if lower == "blobs" || lower == "blobs-pix" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("blobs-windows-v1-") {
        let mut parts = rest.split('-');
        let Some(adapter) = parts.next() else {
            return false;
        };
        let Some(driver) = parts.next() else {
            return false;
        };
        let Some(mode) = parts.next() else {
            return false;
        };
        return parts.next().is_none()
            && is_hex_str(adapter, 64)
            && is_hex_str(driver, 16)
            && matches!(mode, "plain" | "pix");
    }
    if let Some(suffix) = lower.strip_prefix("blobs-") {
        if suffix.is_empty()
            || suffix.contains('/')
            || suffix.contains('\\')
            || suffix.contains("..")
        {
            return false;
        }
        return has_cache_scope_evidence(dir);
    }
    false
}

/// Counts strictly recognized cache files (`<2hex>/<30hex>` blobs, `warm-manifest*.bin`,
/// `warm-bad.txt`) inside a validated blob scope directory without counting unknown user files.
fn count_blob_scope_cache_files(dir: &Path) -> (u64, u64) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return (0, 0);
    };
    if is_reparse_point(&meta) || !meta.is_dir() {
        return (0, 0);
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut files = 0u64;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(em) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_reparse_point(&em) {
            continue;
        }
        let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if em.is_file() {
            if lower == "warm-bad.txt" || is_warm_manifest_filename(&lower) {
                files = files.saturating_add(1);
                bytes = bytes.saturating_add(em.len());
            }
        } else if em.is_dir() && is_hex_str(&lower, 2) {
            let Ok(shards) = fs::read_dir(&path) else {
                continue;
            };
            for shard_entry in shards.flatten() {
                let sp = shard_entry.path();
                let Ok(sm) = fs::symlink_metadata(&sp) else {
                    continue;
                };
                if is_reparse_point(&sm) || !sm.is_file() {
                    continue;
                }
                let rest = shard_entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if is_hex_str(&rest, 30) {
                    files = files.saturating_add(1);
                    bytes = bytes.saturating_add(sm.len());
                }
            }
        }
    }
    (files, bytes)
}

/// Strict cache-file-only cleaner for a single validated pipeline blob scope directory:
/// deletes ONLY `<2hex>/<30hex>` blob files, `warm-manifest*.bin`, `warm-bad.txt`,
/// and empty `<2hex>` / scope directories via `fs::remove_dir`.
/// Strictly preserves any unknown user files, non-shard subdirectories, and non-empty parent dirs.
fn clean_blob_scope_safe(dir: &Path) -> Result<(u64, u64), String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(format!("Failed to inspect {}: {e}", dir.display())),
    };
    if is_reparse_point(&meta) || !meta.is_dir() {
        return Ok((0, 0));
    }

    let mut removed_files = 0u64;
    let mut freed_bytes = 0u64;
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read entry in {}: {e}", dir.display()))?;
        let path = entry.path();
        let entry_meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if is_reparse_point(&entry_meta) {
            continue;
        }
        let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if entry_meta.is_file() {
            if lower == "warm-bad.txt" || is_warm_manifest_filename(&lower) {
                let len = entry_meta.len();
                fs::remove_file(&path)
                    .map_err(|e| format!("Failed to remove {}: {e}", path.display()))?;
                removed_files = removed_files.saturating_add(1);
                freed_bytes = freed_bytes.saturating_add(len);
            }
        } else if entry_meta.is_dir() && is_hex_str(&lower, 2) {
            let shards = fs::read_dir(&path)
                .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
            for shard_entry in shards {
                let shard_entry = shard_entry
                    .map_err(|e| format!("Failed to read entry in {}: {e}", path.display()))?;
                let shard_path = shard_entry.path();
                let shard_meta = match fs::symlink_metadata(&shard_path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if is_reparse_point(&shard_meta) || !shard_meta.is_file() {
                    continue;
                }
                let rest = shard_entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if is_hex_str(&rest, 30) {
                    let len = shard_meta.len();
                    fs::remove_file(&shard_path)
                        .map_err(|e| format!("Failed to remove {}: {e}", shard_path.display()))?;
                    removed_files = removed_files.saturating_add(1);
                    freed_bytes = freed_bytes.saturating_add(len);
                }
            }
            let _ = fs::remove_dir(&path);
        }
    }
    let _ = fs::remove_dir(dir);
    Ok((removed_files, freed_bytes))
}

fn list_blobs_dirs(pipelines_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(pipelines_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_reparse_point(&meta) || !meta.is_dir() {
            continue;
        }
        if is_valid_blob_scope_dir(&path) {
            out.push(path);
        }
    }
    out
}

struct ResolvedActiveBlobs {
    active_dir: PathBuf,
    other_dirs: Vec<PathBuf>,
    manifest: HashSet<String>,
}

/// Resolves the active `blobs*` directory, stale sibling `blobs*` directories, and its
/// parsed manifest.
///
/// Primary path (current `larp.exe` layout): checks each `blobs*` dir for its own regular
/// non-reparse `warm-manifest-v1.bin`. When one or more contain a valid manifest with >= 1
/// existing `<2hex>/<30hex>` blob on disk:
/// - Prefers non-`-pix` dirs over `-pix` dirs.
/// - Picks the unique newest manifest by `modified()` timestamp (tie-break: strictly larger
///   entry count when mtime is equal; still tied or missing mtime -> fail-closed `None`).
///
/// Legacy fallback: ONLY if NO `blobs*` dir contains its own regular non-reparse
/// `warm-manifest-v1.bin`, falls back to `pipelines_dir/warm-manifest-v1.bin` with
/// ground-truth blob matching.
fn resolve_active_blobs(pipelines_dir: &Path, full_scan: bool) -> Option<ResolvedActiveBlobs> {
    let blobs_dirs = list_blobs_dirs(pipelines_dir);
    if blobs_dirs.is_empty() {
        return None;
    }

    struct Candidate {
        dir: PathBuf,
        manifest: HashSet<String>,
        is_pix: bool,
        mtime: Option<std::time::SystemTime>,
    }

    let mut any_in_dir_manifest = false;
    let mut candidates = Vec::new();
    for dir in &blobs_dirs {
        let manifest_path = dir.join(WARM_MANIFEST_FILE);
        let Ok(meta) = fs::symlink_metadata(&manifest_path) else {
            continue;
        };
        if is_reparse_point(&meta) || !meta.is_file() {
            continue;
        }
        any_in_dir_manifest = true;
        let Some(manifest) = parse_warm_manifest_file(&manifest_path) else {
            continue;
        };
        if !manifest.iter().any(|name| manifest_blob_exists(dir, name)) {
            continue;
        }
        candidates.push(Candidate {
            dir: dir.clone(),
            manifest,
            is_pix: is_pix_blobs_dir(dir),
            mtime: meta.modified().ok(),
        });
    }

    if !candidates.is_empty() {
        let has_plain = candidates.iter().any(|c| !c.is_pix);
        let mut preferred: Vec<Candidate> = candidates
            .into_iter()
            .filter(|c| if has_plain { !c.is_pix } else { true })
            .collect();

        let winner = if preferred.len() == 1 {
            preferred.pop()?
        } else {
            // Multiple preferred candidates: require valid mtimes for deterministic ordering.
            if preferred.iter().any(|c| c.mtime.is_none()) {
                return None;
            }
            let max_mtime = preferred.iter().filter_map(|c| c.mtime).max()?;
            let mut newest: Vec<Candidate> = preferred
                .into_iter()
                .filter(|c| c.mtime == Some(max_mtime))
                .collect();
            if newest.len() == 1 {
                newest.pop()?
            } else {
                let max_entries = newest.iter().map(|c| c.manifest.len()).max()?;
                let mut largest: Vec<Candidate> = newest
                    .into_iter()
                    .filter(|c| c.manifest.len() == max_entries)
                    .collect();
                if largest.len() != 1 {
                    return None;
                }
                largest.pop()?
            }
        };

        let other_dirs = blobs_dirs
            .into_iter()
            .filter(|d| d != &winner.dir)
            .collect();
        return Some(ResolvedActiveBlobs {
            active_dir: winner.dir,
            other_dirs,
            manifest: winner.manifest,
        });
    }

    if any_in_dir_manifest {
        return None;
    }

    // Legacy fallback: manifest at pipelines_dir root.
    let manifest = parse_warm_manifest_blobs(pipelines_dir)?;
    let (active_dir, other_dirs) = find_active_blobs_dir(pipelines_dir, &manifest, full_scan)?;
    Some(ResolvedActiveBlobs {
        active_dir,
        other_dirs,
        manifest,
    })
}

fn is_hex_str(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn manifest_blob_exists(blobs_dir: &Path, hex_name: &str) -> bool {
    if hex_name.len() != 32 {
        return false;
    }
    let candidate = blobs_dir.join(&hex_name[..2]).join(&hex_name[2..]);
    fs::symlink_metadata(&candidate).is_ok_and(|m| m.is_file() && !is_reparse_point(&m))
}

/// Finds the single active `blobs*` directory inside `pipelines_dir` by ground-truth
/// matching against `manifest` blob files (`<dir>/<aa>/<rest>`).
/// Returns `None` (fail-closed) if no `blobs*` directory matches at least 1 manifest
/// entry or if multiple directories tie for the highest match count.
fn find_active_blobs_dir(
    pipelines_dir: &Path,
    manifest: &HashSet<String>,
    full_scan: bool,
) -> Option<(PathBuf, Vec<PathBuf>)> {
    if manifest.is_empty() {
        return None;
    }
    let mut blobs_dirs = list_blobs_dirs(pipelines_dir);
    if blobs_dirs.is_empty() {
        return None;
    }

    // Fast path for a single candidate during read-only scans: stop at first match.
    if blobs_dirs.len() == 1 && !full_scan {
        let dir = blobs_dirs.pop()?;
        return manifest
            .iter()
            .any(|name| manifest_blob_exists(&dir, name))
            .then_some((dir, Vec::new()));
    }

    let names: Vec<&str> = if full_scan || manifest.len() <= 2048 {
        manifest.iter().map(String::as_str).collect()
    } else {
        let mut sorted: Vec<&str> = manifest.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        let step = (sorted.len() / 2048).max(1);
        sorted.into_iter().step_by(step).take(2048).collect()
    };

    let count_matches = |dir: &Path, probe_names: &[&str]| -> usize {
        probe_names
            .iter()
            .filter(|name| manifest_blob_exists(dir, name))
            .count()
    };

    let mut scores: Vec<(PathBuf, usize)> = blobs_dirs
        .iter()
        .map(|d| (d.clone(), count_matches(d, &names)))
        .collect();

    // If a sampled read-only scan found zero matches everywhere, verify with full manifest.
    if !full_scan && names.len() < manifest.len() && scores.iter().all(|(_, c)| *c == 0) {
        let all_names: Vec<&str> = manifest.iter().map(String::as_str).collect();
        for (dir, score) in &mut scores {
            *score = count_matches(dir, &all_names);
        }
    }

    let best = scores.iter().map(|(_, c)| *c).max().unwrap_or(0);
    if best == 0 {
        return None;
    }
    let winners = scores.iter().filter(|(_, c)| *c == best).count();
    if winners != 1 {
        return None;
    }

    let mut active = None;
    let mut others = Vec::new();
    for (dir, score) in scores {
        if score == best {
            active = Some(dir);
        } else {
            others.push(dir);
        }
    }
    active.map(|a| (a, others))
}

pub(crate) fn warm_bad_files(pipelines_dir: &Path) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    let legacy = pipelines_dir.join("warm-bad.txt");
    if let Ok(meta) = fs::symlink_metadata(&legacy)
        && !is_reparse_point(&meta)
        && meta.is_file()
    {
        out.push((legacy, meta.len()));
    }
    for dir in list_blobs_dirs(pipelines_dir) {
        let path = dir.join("warm-bad.txt");
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !is_reparse_point(&meta)
            && meta.is_file()
        {
            out.push((path, meta.len()));
        }
    }
    out
}

/// Safely deletes regular non-reparse `warm-bad.txt` files at both legacy
/// `<pipelines_dir>/warm-bad.txt` and validated scoped `<pipelines_dir>/<blobs-scope>/warm-bad.txt`.
/// Operates strictly on `resolved_pipelines_dir` (never reads inherited env or falls back when `None`).
pub fn clear_warm_bad_at(resolved_pipelines_dir: Option<&Path>) -> bool {
    let Some(pipelines_dir) = resolved_pipelines_dir else {
        return false;
    };
    let Ok(pipe_meta) = fs::symlink_metadata(pipelines_dir) else {
        return false;
    };
    if is_reparse_point(&pipe_meta) || !pipe_meta.is_dir() {
        return false;
    }
    let mut removed = false;
    for (path, _) in warm_bad_files(pipelines_dir) {
        if fs::remove_file(&path).is_ok() {
            removed = true;
        }
    }
    removed
}

pub fn clear_warm_bad(cache_dir: Option<&Path>, pipeline_cache_dir: Option<&Path>) -> bool {
    if pipeline_cache_dir.is_none()
        && let Some(root) = cache_dir
    {
        let Ok(root_meta) = fs::symlink_metadata(root) else {
            return false;
        };
        if is_reparse_point(&root_meta) || !root_meta.is_dir() {
            return false;
        }
    }
    let resolved = pipeline_cache_dir
        .map(Path::to_path_buf)
        .or_else(|| cache_dir.map(|c| c.join("pipelines")));
    clear_warm_bad_at(resolved.as_deref())
}

/// Scans `cache_dir/pipelines/` for safely prunable stale driver/blob cache files and
/// quarantined `warm-bad.txt` entries (both legacy root and scoped `blobs*/warm-bad.txt`).
/// Fail-closed for blobs: returns zero blob counts whenever the active `blobs*` directory
/// cannot be confirmed from `warm-manifest-v1.bin`, while still reporting every
/// regular non-reparse `warm-bad.txt`.
pub fn scan_stale_cache(cache_dir: Option<&Path>) -> StaleCacheStats {
    let pipes = cache_dir.map(|root| root.join("pipelines"));
    scan_stale_cache_in(pipes.as_deref())
}

fn scan_stale_cache_in(pipelines_dir: Option<&Path>) -> StaleCacheStats {
    let Some(pipelines_dir) = pipelines_dir else {
        return StaleCacheStats::default();
    };
    if !fs::symlink_metadata(pipelines_dir).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m)) {
        return StaleCacheStats::default();
    }

    let mut out = StaleCacheStats::default();
    let resolved = resolve_active_blobs(pipelines_dir, false);
    let other_dirs = resolved
        .as_ref()
        .map(|r| r.other_dirs.as_slice())
        .unwrap_or(&[]);

    // Count warm-bad.txt files that won't already be counted inside `other_dirs`.
    for (wb_path, len) in warm_bad_files(pipelines_dir) {
        if other_dirs
            .iter()
            .any(|d| wb_path.parent() == Some(d.as_path()))
        {
            continue;
        }
        out.stale_files = out.stale_files.saturating_add(1);
        out.stale_bytes = out.stale_bytes.saturating_add(len);
    }

    let Some(ResolvedActiveBlobs {
        active_dir,
        other_dirs,
        manifest,
    }) = resolved
    else {
        return out;
    };

    for other in other_dirs {
        let (files, bytes) = count_blob_scope_cache_files(&other);
        out.stale_files = out.stale_files.saturating_add(files);
        out.stale_bytes = out.stale_bytes.saturating_add(bytes);
        out.stale_dirs = out.stale_dirs.saturating_add(1);
    }

    if manifest.len() >= MIN_MANIFEST_FOR_IN_DIR_PRUNE
        && let Ok(shards) = fs::read_dir(&active_dir)
    {
        for shard_entry in shards.flatten() {
            let shard_path = shard_entry.path();
            let Ok(shard_meta) = fs::symlink_metadata(&shard_path) else {
                continue;
            };
            if is_reparse_point(&shard_meta) || !shard_meta.is_dir() {
                continue;
            }
            let shard_name = shard_entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !is_hex_str(&shard_name, 2) {
                continue;
            }
            let Ok(files) = fs::read_dir(&shard_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let file_path = file_entry.path();
                let Ok(file_meta) = fs::symlink_metadata(&file_path) else {
                    continue;
                };
                if is_reparse_point(&file_meta) || !file_meta.is_file() {
                    continue;
                }
                let rest = file_entry.file_name().to_string_lossy().to_ascii_lowercase();
                if !is_hex_str(&rest, 30) {
                    continue;
                }
                let key = format!("{shard_name}{rest}");
                if !manifest.contains(&key) {
                    out.stale_files = out.stale_files.saturating_add(1);
                    out.stale_bytes = out.stale_bytes.saturating_add(file_meta.len());
                }
            }
        }
    }

    out
}

/// Safely prunes stale driver/blob cache entries inside `cache_dir/pipelines/` without
/// requiring a re-warm:
/// - Removes `cache_dir/pipelines/warm-bad.txt` (regular non-reparse file) so previously
///   quarantined shaders are retried even if no other stale blobs exist.
/// - Removes any OTHER `blobs*` directory (e.g. old GPU driver `blobs-windows-v1-*` dirs).
/// - Inside the active `blobs*` dir (ONLY when `warm-manifest-v1.bin` has >= 100 unique
///   valid blob entries), removes sharded `<2hex>/<30hex>` files not present in the manifest
///   and cleans up empty 2-hex subdirs left behind.
///
/// Fail-closed for blobs: if `warm-manifest-v1.bin` is missing/invalid/empty or no unique
/// active `blobs*` dir matches at least 1 manifest entry, prunes NO blobs.
/// Strictly preserves active blobs, `warm-manifest-v1.bin`, `created-shaders.bin`,
/// `created-pipelines.bin`, `drawn-pipelines.txt`, `shaders/`, and `data/`.
pub fn prune_old_cache_at(
    resolved_pipelines_dir: Option<&Path>,
    game_dir: Option<&Path>,
    clear_quarantine: bool,
) -> Result<CleanCacheResult, String> {
    let Some(pipelines_dir) = resolved_pipelines_dir else {
        return Ok(CleanCacheResult {
            removed_files: 0,
            freed_bytes: 0,
        });
    };
    validate_safe_cache_dir(pipelines_dir, game_dir)?;

    let pipe_meta = match fs::symlink_metadata(pipelines_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CleanCacheResult {
                removed_files: 0,
                freed_bytes: 0,
            });
        }
        Err(e) => return Err(format!("Failed to inspect {}: {e}", pipelines_dir.display())),
    };
    if is_reparse_point(&pipe_meta) || !pipe_meta.is_dir() {
        return Ok(CleanCacheResult {
            removed_files: 0,
            freed_bytes: 0,
        });
    }

    let mut removed_files = 0u64;
    let mut freed_bytes = 0u64;

    if clear_quarantine {
        for (warm_bad_path, len) in warm_bad_files(pipelines_dir) {
            match fs::remove_file(&warm_bad_path) {
                Ok(()) => {
                    removed_files = removed_files.saturating_add(1);
                    freed_bytes = freed_bytes.saturating_add(len);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Failed to remove {}: {e}", warm_bad_path.display())),
            }
        }
    }

    let Some(ResolvedActiveBlobs {
        active_dir,
        other_dirs,
        manifest,
    }) = resolve_active_blobs(pipelines_dir, true)
    else {
        return Ok(CleanCacheResult {
            removed_files,
            freed_bytes,
        });
    };

    for other in other_dirs {
        let (rf, fb) = clean_blob_scope_safe(&other)?;
        removed_files = removed_files.saturating_add(rf);
        freed_bytes = freed_bytes.saturating_add(fb);
    }

    if manifest.len() >= MIN_MANIFEST_FOR_IN_DIR_PRUNE {
        let shards = fs::read_dir(&active_dir)
            .map_err(|e| format!("Failed to read {}: {e}", active_dir.display()))?;
        for shard_entry in shards {
            let shard_entry = shard_entry
                .map_err(|e| format!("Failed to read entry in {}: {e}", active_dir.display()))?;
            let shard_path = shard_entry.path();
            let shard_meta = match fs::symlink_metadata(&shard_path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if is_reparse_point(&shard_meta) || !shard_meta.is_dir() {
                continue;
            }
            let shard_name = shard_entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !is_hex_str(&shard_name, 2) {
                continue;
            }
            let files = fs::read_dir(&shard_path)
                .map_err(|e| format!("Failed to read {}: {e}", shard_path.display()))?;
            for file_entry in files {
                let file_entry = file_entry.map_err(|e| {
                    format!("Failed to read entry in {}: {e}", shard_path.display())
                })?;
                let file_path = file_entry.path();
                let file_meta = match fs::symlink_metadata(&file_path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if is_reparse_point(&file_meta) || !file_meta.is_file() {
                    continue;
                }
                let rest = file_entry.file_name().to_string_lossy().to_ascii_lowercase();
                if !is_hex_str(&rest, 30) {
                    continue;
                }
                let key = format!("{shard_name}{rest}");
                if !manifest.contains(&key) {
                    let len = file_meta.len();
                    fs::remove_file(&file_path)
                        .map_err(|e| format!("Failed to remove {}: {e}", file_path.display()))?;
                    removed_files = removed_files.saturating_add(1);
                    freed_bytes = freed_bytes.saturating_add(len);
                }
            }
            if fs::read_dir(&shard_path).is_ok_and(|mut it| it.next().is_none()) {
                let _ = fs::remove_dir(&shard_path);
            }
        }
    }

    Ok(CleanCacheResult {
        removed_files,
        freed_bytes,
    })
}

pub fn prune_old_cache(
    cache_dir: Option<&Path>,
    pipeline_cache_dir: Option<&Path>,
) -> Result<CleanCacheResult, String> {
    prune_old_cache_inner(cache_dir, pipeline_cache_dir, true)
}

/// Post-warm variant of `prune_old_cache` that preserves a freshly-written `warm-bad.txt`
/// from the `larp warm` run that just finished (stale entries were already cleared beforehand).
pub(crate) fn prune_old_cache_keep_quarantine(
    cache_dir: Option<&Path>,
    pipeline_cache_dir: Option<&Path>,
) -> Result<CleanCacheResult, String> {
    prune_old_cache_inner(cache_dir, pipeline_cache_dir, false)
}

fn prune_old_cache_inner(
    cache_dir: Option<&Path>,
    pipeline_cache_dir: Option<&Path>,
    clear_quarantine: bool,
) -> Result<CleanCacheResult, String> {
    if pipeline_cache_dir.is_none()
        && let Some(root) = cache_dir
    {
        let root_meta = match fs::symlink_metadata(root) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CleanCacheResult {
                    removed_files: 0,
                    freed_bytes: 0,
                });
            }
            Err(e) => return Err(format!("Failed to inspect cache folder {}: {e}", root.display())),
        };
        if is_reparse_point(&root_meta) || !root_meta.is_dir() {
            return Err(format!(
                "Cache folder is not a regular directory: {}",
                root.display()
            ));
        }
    }
    let resolved = pipeline_cache_dir
        .map(Path::to_path_buf)
        .or_else(|| cache_dir.map(|c| c.join("pipelines")));
    prune_old_cache_at(resolved.as_deref(), None, clear_quarantine)
}

/// Removes ONLY compiled shader/pipeline cache artifacts inside `cache_dir`
/// and the already-resolved `resolved_pipelines_dir`:
/// - `cache_dir/shaders/`
/// - validated `<pipelines_dir>/<blob-scope>/` cache files only (`<2hex>/<30hex>`,
///   `warm-manifest*.bin`, `warm-bad.txt`, and empty dirs)
/// - `<pipelines_dir>/warm-manifest*.bin`
/// - `<pipelines_dir>/warm-bad.txt`
///
/// Strictly preserves discovery lists (`created-shaders.bin`, `created-pipelines.bin`,
/// `drawn-pipelines.txt`), unrelated folders (e.g. `blobs-photos/`), unknown files inside
/// blob scopes, non-empty parent dirs, and never touches `data_dir` or saves.
pub fn clean_compiled_cache_at(
    cache_dir: Option<&Path>,
    resolved_pipelines_dir: Option<&Path>,
    game_dir: Option<&Path>,
) -> Result<CleanCacheResult, String> {
    let mut removed_files = 0u64;
    let mut freed_bytes = 0u64;

    if let Some(root) = cache_dir {
        validate_safe_cache_dir(root, game_dir)?;
        match fs::symlink_metadata(root) {
            Ok(root_meta) => {
                if is_reparse_point(&root_meta) || !root_meta.is_dir() {
                    return Err(format!(
                        "Cache folder is not a regular directory: {}",
                        root.display()
                    ));
                }
                let (rf, fb) = remove_dir_tree_safe(&root.join("shaders"))?;
                removed_files = removed_files.saturating_add(rf);
                freed_bytes = freed_bytes.saturating_add(fb);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Failed to inspect cache folder {}: {e}", root.display())),
        }
    }

    if let Some(pipelines_dir) = resolved_pipelines_dir {
        validate_safe_cache_dir(pipelines_dir, game_dir)?;
        let usual_pipelines = is_usual_pipelines_dir(cache_dir, pipelines_dir);
        if let Ok(pipe_meta) = fs::symlink_metadata(pipelines_dir)
            && pipe_meta.is_dir()
            && !is_reparse_point(&pipe_meta)
        {
            let entries = fs::read_dir(pipelines_dir)
                .map_err(|e| format!("Failed to read {}: {e}", pipelines_dir.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| {
                    format!("Failed to read entry in {}: {e}", pipelines_dir.display())
                })?;
                let path = entry.path();
                let entry_meta = match fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if is_reparse_point(&entry_meta) {
                    continue;
                }
                let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
                // In a custom user pipelines folder (#1531), never touch generic `blobs`
                // or `blobs-pix` folders that could belong to unrelated software.
                let allowed_scope = if usual_pipelines {
                    is_valid_blob_scope_dir(&path)
                } else {
                    lower != "blobs" && lower != "blobs-pix" && is_valid_blob_scope_dir(&path)
                };
                if entry_meta.is_dir() && allowed_scope {
                    let (rf, fb) = clean_blob_scope_safe(&path)?;
                    removed_files = removed_files.saturating_add(rf);
                    freed_bytes = freed_bytes.saturating_add(fb);
                } else if entry_meta.is_file()
                    && (is_warm_manifest_filename(&lower) || lower == "warm-bad.txt")
                {
                    let len = entry_meta.len();
                    fs::remove_file(&path)
                        .map_err(|e| format!("Failed to remove {}: {e}", path.display()))?;
                    removed_files = removed_files.saturating_add(1);
                    freed_bytes = freed_bytes.saturating_add(len);
                }
            }
        }
    }

    Ok(CleanCacheResult {
        removed_files,
        freed_bytes,
    })
}

pub fn clean_compiled_cache(
    cache_dir: Option<&Path>,
    pipeline_cache_dir: Option<&Path>,
) -> Result<CleanCacheResult, String> {
    let resolved = pipeline_cache_dir
        .map(Path::to_path_buf)
        .or_else(|| cache_dir.map(|c| c.join("pipelines")));
    clean_compiled_cache_at(cache_dir, resolved.as_deref(), None)
}

/// Opens a backend-validated folder using `explorer.exe` with an argument array.
pub fn open_folder(
    kind: OpenFolderKind,
    resolved: &ResolvedPaths,
    snapshots_dir: &Path,
) -> Result<String, String> {
    let exe_dir = resolved
        .larp_exe
        .as_deref()
        .and_then(|p| Path::new(p).parent().map(Path::to_path_buf));

    let target: PathBuf = match kind {
        OpenFolderKind::Cache => resolved
            .cache_dir
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "Cache directory is not configured.".to_owned())?,
        OpenFolderKind::Data => resolved
            .data_dir
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "Data directory is not configured.".to_owned())?,
        OpenFolderKind::Logs => resolved
            .logs_dir
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "Logs directory is not configured.".to_owned())?,
        OpenFolderKind::Snapshots => snapshots_dir.to_path_buf(),
        OpenFolderKind::Game => resolved
            .game_dir
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "Game directory is not configured.".to_owned())?,
        OpenFolderKind::Saves => resolved
            .saves_dir
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "Saves directory is not resolved (check Game and Data paths).".to_owned())?,
        OpenFolderKind::Xess => exe_dir
            .map(|d| d.join("xess"))
            .ok_or_else(|| "larp.exe path is not configured.".to_owned())?,
        OpenFolderKind::Fsr => exe_dir
            .map(|d| d.join("fsr"))
            .ok_or_else(|| "larp.exe path is not configured.".to_owned())?,
        OpenFolderKind::Dlss => exe_dir
            .map(|d| d.join("dlss"))
            .ok_or_else(|| "larp.exe path is not configured.".to_owned())?,
    };

    if matches!(
        kind,
        OpenFolderKind::Logs
            | OpenFolderKind::Snapshots
            | OpenFolderKind::Xess
            | OpenFolderKind::Fsr
            | OpenFolderKind::Dlss
    ) && !target.exists()
    {
        fs::create_dir_all(&target)
            .map_err(|e| format!("Failed to create {}: {e}", target.display()))?;
    }

    if !target.is_dir() {
        return Err(format!("Folder does not exist: {}", target.display()));
    }

    #[cfg(windows)]
    {
        Command::new("explorer.exe")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("Failed to open Explorer for {}: {e}", target.display()))?;
    }
    Ok(target.to_string_lossy().into_owned())
}


pub struct TesterReportInput<'a> {
    pub app_version: &'a str,
    pub larp_exe: Option<&'a Path>,
    pub doctor: &'a DoctorReport,
    pub settings: &'a crate::settings_io::AllSettingsSnapshot,
    pub launch: &'a crate::state::LaunchPrefs,
    pub telemetry: &'a crate::state::SessionTelemetry,
    pub cache: &'a CacheInfo,
    pub xess_sr_installed: bool,
    pub xess_fg_installed: bool,
}

/// Scrubs Windows user profile paths, Windows SIDs, usernames, and sensitive
/// key/value pairs so personal info does not leak into shared reports or logs.
pub fn sanitize_privacy(input: &str) -> String {
    let username = std::env::var("USERNAME").ok();
    let userprofile = std::env::var("USERPROFILE").ok();
    sanitize_privacy_with_env(input, username.as_deref(), userprofile.as_deref())
}

fn sanitize_privacy_with_env(
    input: &str,
    username: Option<&str>,
    userprofile: Option<&str>,
) -> String {
    let mut out = redact_users_paths(input);
    out = redact_windows_sids(&out);

    if let Some(profile) = userprofile.filter(|v| !v.is_empty()) {
        out = replace_ascii_case_insensitive(&out, profile, "<REDACTED>");
        let forward = profile.replace('\\', "/");
        if forward != profile {
            out = replace_ascii_case_insensitive(&out, &forward, "<REDACTED>");
        }
        let json_escaped = profile.replace('\\', "\\\\");
        if json_escaped != profile {
            out = replace_ascii_case_insensitive(&out, &json_escaped, "<REDACTED>");
        }
    }

    if let Some(user) = username.filter(|v| v.len() >= 3) {
        out = replace_ascii_case_insensitive_bounded(&out, user, "<REDACTED>");
    }

    // Redact `key=value` only for explicit env dumps or sensitive/PII keys.
    out.split_inclusive('\n')
        .map(|line| {
            let nl = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            for (i, _) in line.match_indices('=') {
                let prefix = &line[..i];
                let name = prefix
                    .trim_end()
                    .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("");
                if !name.is_empty() && (is_env_dump_prefix(prefix) || is_sensitive_eq_key(name)) {
                    return format!("{prefix}=<REDACTED>{nl}");
                }
            }
            line.to_owned()
        })
        .collect()
}

fn is_env_dump_prefix(prefix: &str) -> bool {
    let low = prefix.to_ascii_lowercase();
    let trimmed = low.trim_start();
    trimmed.starts_with("env:")
        || trimmed.starts_with("env ")
        || low.contains(" env:")
        || low.contains(" env ")
        || low.contains("\tenv:")
        || low.contains("\tenv ")
}

fn is_sensitive_eq_key(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    matches!(
        low.as_str(),
        "token"
            | "password"
            | "passwd"
            | "secret"
            | "api_key"
            | "apikey"
            | "authorization"
            | "cookie"
            | "bearer"
            | "session"
            | "credential"
            | "username"
            | "userprofile"
            | "homepath"
            | "appdata"
            | "localappdata"
            | "computername"
            | "userdomain"
            | "onedrive"
            | "temp"
            | "tmp"
    ) || [
        "_token",
        "_password",
        "_passwd",
        "_secret",
        "_api_key",
        "_apikey",
        "_credential",
    ]
    .iter()
    .any(|suffix| low.ends_with(suffix))
}

fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    let h_lower = haystack.to_ascii_lowercase();
    let n_lower = needle.to_ascii_lowercase();
    let mut result = String::with_capacity(haystack.len());
    let mut cursor = 0usize;
    while let Some(rel) = h_lower[cursor..].find(&n_lower) {
        let start = cursor + rel;
        result.push_str(&haystack[cursor..start]);
        result.push_str(replacement);
        cursor = start + needle.len();
    }
    result.push_str(&haystack[cursor..]);
    result
}

fn replace_ascii_case_insensitive_bounded(
    haystack: &str,
    needle: &str,
    replacement: &str,
) -> String {
    if needle.len() < 3 {
        return haystack.to_owned();
    }
    let h_lower = haystack.to_ascii_lowercase();
    let n_lower = needle.to_ascii_lowercase();
    let bytes = haystack.as_bytes();
    let mut result = String::with_capacity(haystack.len());
    let mut emitted = 0usize;
    let mut search = 0usize;
    while let Some(rel) = h_lower[search..].find(&n_lower) {
        let start = search + rel;
        let end = start + n_lower.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        let inside_tag =
            start > 0 && bytes[start - 1] == b'<' && end < bytes.len() && bytes[end] == b'>';
        if left_ok && right_ok && !inside_tag {
            result.push_str(&haystack[emitted..start]);
            result.push_str(replacement);
            emitted = end;
            search = end;
        } else {
            let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
            search = start + step;
        }
    }
    result.push_str(&haystack[emitted..]);
    result
}

fn redact_windows_sids(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if left_ok
            && i + 6 <= bytes.len()
            && bytes[i..i + 6].eq_ignore_ascii_case(b"S-1-5-")
        {
            let mut p = i + 6;
            let d0 = p;
            while p < bytes.len() && bytes[p].is_ascii_digit() {
                p += 1;
            }
            if p > d0 {
                let mut groups = 0usize;
                while p + 1 < bytes.len()
                    && bytes[p] == b'-'
                    && bytes[p + 1].is_ascii_digit()
                {
                    p += 1;
                    while p < bytes.len() && bytes[p].is_ascii_digit() {
                        p += 1;
                    }
                    groups += 1;
                }
                let right_ok = p == bytes.len() || !bytes[p].is_ascii_alphabetic();
                if groups >= 1 && right_ok {
                    out.push_str("<SID>");
                    i = p;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_users_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let matched = if i + 3 <= bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
        {
            let sep1 = if i + 4 <= bytes.len() && bytes[i + 2] == b'\\' && bytes[i + 3] == b'\\' {
                2
            } else if bytes[i + 2] == b'\\' || bytes[i + 2] == b'/' {
                1
            } else {
                0
            };
            let users_pos = i + 2 + sep1;
            if sep1 > 0
                && users_pos + 6 <= bytes.len()
                && &lbytes[users_pos..users_pos + 5] == b"users"
            {
                let after_users = users_pos + 5;
                let sep2 = if after_users + 2 <= bytes.len()
                    && bytes[after_users] == b'\\'
                    && bytes[after_users + 1] == b'\\'
                {
                    2
                } else if bytes[after_users] == b'\\' || bytes[after_users] == b'/' {
                    1
                } else {
                    0
                };
                if sep2 > 0 {
                    Some(after_users + sep2)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(user_start) = matched {
            let mut end_no_space = user_start;
            while end_no_space < bytes.len()
                && !matches!(
                    bytes[end_no_space],
                    b'\\'
                        | b'/'
                        | b' '
                        | b'\t'
                        | b'\r'
                        | b'\n'
                        | b'"'
                        | b'\''
                        | b'`'
                        | b')'
                        | b']'
                        | b','
                        | b';'
                )
            {
                end_no_space += 1;
            }
            let mut end = end_no_space;
            if end_no_space < bytes.len() && bytes[end_no_space] == b' ' {
                let mut scan = end_no_space;
                while scan < bytes.len()
                    && !matches!(
                        bytes[scan],
                        b'\\'
                            | b'/'
                            | b'\t'
                            | b'\r'
                            | b'\n'
                            | b'"'
                            | b'\''
                            | b'`'
                            | b')'
                            | b']'
                            | b','
                            | b';'
                            | b':'
                            | b'<'
                            | b'>'
                            | b'|'
                            | b'?'
                            | b'*'
                    )
                {
                    scan += 1;
                }
                if scan < bytes.len() && (bytes[scan] == b'\\' || bytes[scan] == b'/') {
                    end = scan;
                }
            }
            if end > user_start {
                out.push_str(&input[i..user_start]);
                out.push_str("<REDACTED>");
                i = end;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn format_utc_timestamp(epoch_secs: u64) -> String {
    let secs_of_day = epoch_secs % 86_400;
    let days = (epoch_secs / 86_400) as i64;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (UTC proleptic Gregorian).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} UTC")
}

fn fmt_mib_to_gib(mib: u64) -> String {
    if mib == 0 {
        "Unknown".to_owned()
    } else {
        format!("{:.1} GiB ({mib} MiB)", mib as f64 / 1024.0)
    }
}

fn fmt_size_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn detect_active_preset_label(
    settings: &crate::settings_io::AllSettingsSnapshot,
    hw: &HardwareInfo,
    xess_sr_installed: bool,
    xess_fg_installed: bool,
) -> &'static str {
    use crate::settings_io::{PresetId, preset_preview};
    for (id, label) in [
        (PresetId::B580Smooth, "B580 12 GB Smooth"),
        (PresetId::Recommended, "Recommended (This PC)"),
        (PresetId::SeriesS, "Series S"),
        (PresetId::SeriesX, "Series X / PS5"),
        (PresetId::Ps5Pro, "PS5 Pro"),
        (PresetId::Low, "Low"),
        (PresetId::Medium, "Medium"),
        (PresetId::High, "High"),
        (PresetId::Ultra, "Ultra"),
    ] {
        let rows = preset_preview(id, settings, hw, xess_sr_installed, xess_fg_installed);
        if !rows.is_empty() && rows.iter().all(|r| r.current == r.target) {
            return label;
        }
    }
    "Custom"
}

/// Builds a clean, privacy-safe GitHub/Discord-ready Markdown tester report.
/// Never emits personal paths or Windows usernames.
pub fn build_tester_report(input: &TesterReportInput<'_>) -> String {
    use std::fmt::Write as _;

    let hw = &input.doctor.hardware;
    let vendor_label = match hw.vendor {
        GpuVendor::Intel => "Intel",
        GpuVendor::Nvidia => "NVIDIA",
        GpuVendor::Amd => "AMD",
        GpuVendor::Unknown => "Unknown",
    };

    let larp_meta = match input.larp_exe.and_then(|p| fs::metadata(p).ok()) {
        Some(m) => {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| format_utc_timestamp(d.as_secs()))
                .unwrap_or_else(|| "Unknown".to_owned());
            format!("{} ({} bytes), modified {modified}", fmt_size_bytes(m.len()), m.len())
        }
        None => "Not configured / not found".to_owned(),
    };

    let preset_label = detect_active_preset_label(
        input.settings,
        hw,
        input.xess_sr_installed,
        input.xess_fg_installed,
    );

    let console_val = input
        .launch
        .console_override
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!("{s} (launch override)"))
        .or_else(|| input.settings.menu.get("console").cloned())
        .unwrap_or_else(|| "series-x (default)".to_owned());

    let display_mode = input
        .settings
        .menu
        .get("display_mode")
        .cloned()
        .unwrap_or_else(|| "windowed (default)".to_owned());

    let resolution = input
        .settings
        .settings
        .get("resolution")
        .cloned()
        .unwrap_or_else(|| "default".to_owned());

    let upscaler = input
        .settings
        .settings
        .get("upscaler")
        .cloned()
        .unwrap_or_else(|| "default".to_owned());

    let upscaler_mode = input
        .settings
        .settings
        .get("upscaler_mode")
        .cloned()
        .unwrap_or_else(|| "default".to_owned());

    let frame_generator = input
        .settings
        .settings
        .get("frame_generator")
        .cloned()
        .unwrap_or_else(|| "default".to_owned());

    let frame_generation = input
        .settings
        .settings
        .get("frame_generation")
        .cloned()
        .unwrap_or_else(|| "default".to_owned());

    let texture_detail = input
        .settings
        .settings
        .get("texture_detail")
        .cloned()
        .unwrap_or_else(|| "full (default)".to_owned());

    let stream_budget = if let Some(mb) = input.launch.stream_budget_override {
        format!("{mb} MB (launch override)")
    } else if let Some(v) = input
        .settings
        .menu
        .get("stream_budget")
        .filter(|s| !s.trim().is_empty())
    {
        format!("{v} MB")
    } else {
        "Auto (default)".to_owned()
    };

    let perf_overlay = input
        .settings
        .menu
        .get("perf_overlay")
        .cloned()
        .unwrap_or_else(|| "default".to_owned());

    let skip_to_iis = if input.launch.skip_to_iis { "on" } else { "off" };

    let mut md = String::with_capacity(2048);
    let _ = writeln!(md, "## Battlemage Unified Tester Report\n");
    let _ = writeln!(md, "### Build");
    let _ = writeln!(
        md,
        "- **Launcher:** Battlemage Unified (`v{}`)",
        input.app_version
    );
    let _ = writeln!(md, "- **larp.exe:** {larp_meta}\n");

    let _ = writeln!(md, "### Hardware");
    let _ = writeln!(
        md,
        "- **GPU:** {} ({vendor_label} `0x{:04X}:0x{:04X}`)",
        hw.gpu_name.as_deref().unwrap_or("Unknown"),
        hw.vendor_id,
        hw.device_id
    );
    let _ = writeln!(md, "- **VRAM:** {}", fmt_mib_to_gib(hw.vram_mb));
    let _ = writeln!(
        md,
        "- **Driver:** {}",
        if hw.driver_version.is_empty() {
            "Unknown"
        } else {
            &hw.driver_version
        }
    );
    let _ = writeln!(md, "- **D3D12 GPU Upload Heap:** {}", hw.rebar_status);
    let _ = writeln!(md, "- **CPU Logical Cores:** {}", hw.logical_cores);
    let _ = writeln!(md, "- **System RAM:** {}", fmt_mib_to_gib(hw.total_ram_mb));
    let _ = writeln!(
        md,
        "- **Commit Limit:** {}",
        fmt_mib_to_gib(hw.commit_limit_mb)
    );
    let _ = writeln!(
        md,
        "- **OS:** {}",
        if hw.os_version.is_empty() {
            "Unknown"
        } else {
            &hw.os_version
        }
    );
    let _ = writeln!(md, "- **Power Plan:** {}\n", input.doctor.power_plan_name);

    let _ = writeln!(md, "### Active Preset & Key Config");
    let _ = writeln!(md, "- **Preset:** {preset_label}");
    let _ = writeln!(md, "- **console:** `{console_val}`");
    let _ = writeln!(md, "- **display_mode:** `{display_mode}`");
    let _ = writeln!(md, "- **resolution:** `{resolution}`");
    let _ = writeln!(md, "- **upscaler:** `{upscaler}` (`{upscaler_mode}`)");
    let _ = writeln!(
        md,
        "- **frame_generator / frame_generation:** `{frame_generator}` / `{frame_generation}`"
    );
    let _ = writeln!(md, "- **texture_detail:** `{texture_detail}`");
    let _ = writeln!(md, "- **stream_budget:** `{stream_budget}`");
    let _ = writeln!(md, "- **perf_overlay:** `{perf_overlay}`");
    let _ = writeln!(md, "- **skip_to_iis:** `{skip_to_iis}`\n");

    let _ = writeln!(md, "### Cache & Session Telemetry");
    let cache_line = match &input.cache.cache {
        Some(c) if c.exists => format!("{} ({} files)", fmt_size_bytes(c.total_bytes), c.file_count),
        _ => "Not present".to_owned(),
    };
    let pipe_line = match &input.cache.pipeline_cache {
        Some(p) if p.exists => format!("{} ({} files)", fmt_size_bytes(p.total_bytes), p.file_count),
        _ => "Not present".to_owned(),
    };
    let _ = writeln!(
        md,
        "- **Cache Total:** {} (Shader/Cache: {cache_line} | Pipeline Cache: {pipe_line})",
        fmt_size_bytes(input.cache.total_bytes)
    );
    if input.telemetry.launches > 0
        || input.telemetry.last_session_fps.is_some()
        || input.telemetry.total_play_secs > 0
    {
        let avg_fps = input
            .telemetry
            .last_session_fps
            .map(|f| format!("{f:.1} FPS"))
            .unwrap_or_else(|| "N/A".to_owned());
        let mins = input.telemetry.total_play_secs / 60;
        let secs = input.telemetry.total_play_secs % 60;
        let exit_str = input
            .telemetry
            .last_exit_code
            .map(|c| format!(" (last exit code `{c}`)"))
            .unwrap_or_default();
        let _ = writeln!(
            md,
            "- **Last Session Telemetry:** Avg FPS: `{avg_fps}` | 1% Low: `N/A` | Total Duration: `{mins}m {secs}s` across `{}` launch(es){exit_str}\n",
            input.telemetry.launches
        );
    } else {
        let _ = writeln!(md, "- **Last Session Telemetry:** None recorded yet\n");
    }

    let _ = writeln!(md, "### System Doctor Checks");
    if input.doctor.checks.is_empty() {
        let _ = writeln!(md, "- None");
    } else {
        for c in &input.doctor.checks {
            let status = match c.severity {
                DoctorSeverity::Ok => "Pass",
                DoctorSeverity::Warn => "Warn",
                DoctorSeverity::Problem => "Fail",
            };
            let _ = writeln!(md, "- **[{status}] {}:** {}", c.title, c.detail);
        }
    }

    sanitize_privacy(&md)
}

pub fn read_file_or_tail(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = fs::File::open(path)
        .map_err(|e| format!("Failed opening {}: {e}", path.display()))?;
    let len = f
        .metadata()
        .map_err(|e| format!("Failed reading metadata for {}: {e}", path.display()))?
        .len();
    if len <= max_bytes {
        let mut buf = Vec::with_capacity(len as usize);
        f.read_to_end(&mut buf)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        return Ok(buf);
    }

    let mut bom = [0u8; 2];
    let has_utf16le_bom = f.read_exact(&mut bom).is_ok() && bom == [0xFF, 0xFE];

    let mut offset = len - max_bytes;
    let mut out = Vec::with_capacity(max_bytes as usize);
    if has_utf16le_bom {
        // Keep UTF-16 LE code-unit alignment and preserve BOM.
        if offset % 2 != 0 {
            offset += 1;
        }
        out.extend_from_slice(&[0xFF, 0xFE]);
        let tail_offset = offset.saturating_add(2).min(len);
        f.seek(SeekFrom::Start(tail_offset))
            .map_err(|e| format!("Failed seeking {}: {e}", path.display()))?;
    } else {
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("Failed seeking {}: {e}", path.display()))?;
    }
    f.read_to_end(&mut out)
        .map_err(|e| format!("Failed reading tail of {}: {e}", path.display()))?;
    Ok(out)
}

pub fn read_file_head(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;

    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    let f = fs::File::open(path)
        .map_err(|e| format!("Failed opening {}: {e}", path.display()))?;
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024) as usize);
    f.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed reading head of {}: {e}", path.display()))?;
    if buf.starts_with(&[0xFF, 0xFE]) || buf.starts_with(&[0xFE, 0xFF]) {
        let even = buf.len() & !1;
        buf.truncate(even);
    }
    Ok(buf)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrashDiagnosis {
    pub kind: String,
    pub title: String,
    pub cause: String,
    pub fix: String,
    pub exit_code: Option<i32>,
    pub evidence_line: Option<String>,
    pub dred_enabled: bool,
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hanging_shader: Option<String>,
}

const MAX_DIAG_PLAY_LOG_HEAD_BYTES: u64 = 4 * 1024;
const MAX_DIAG_PLAY_LOG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DIAG_CRASHES_LOG_BYTES: u64 = 16 * 1024;

#[derive(Debug, Default, Clone)]
struct CrashFacts {
    build_commit: Option<String>,
    vram_summary: Option<String>,
    vram_pct: Option<u32>,
    in_flight_summary: Option<String>,
    hanging_shader: Option<String>,
}

fn parse_first_f64_after(text: &str, needle: &str) -> Option<f64> {
    let tail = find_after_ascii_ci(text, needle)?;
    let num: String = tail
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .filter(|c| *c != ',')
        .collect();
    if num.is_empty() {
        return None;
    }
    num.parse::<f64>().ok()
}

fn parse_first_u64_after(text: &str, needle: &str) -> Option<u64> {
    let tail = find_after_ascii_ci(text, needle)?;
    let num: String = tail
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| *c != ',')
        .collect();
    if num.is_empty() {
        return None;
    }
    num.parse::<u64>().ok()
}

fn parse_build_commit(line: &str) -> Option<String> {
    let low = line.to_ascii_lowercase();
    let idx = low.find(", commit ")?;
    let tail = line[idx + ", commit ".len()..].trim();
    let tok = tail
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']'))
        .next()?
        .trim();
    if tok.len() >= 4
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(tok.to_owned())
    } else {
        None
    }
}

fn parse_vram_summary(line: &str) -> Option<(String, Option<u32>)> {
    let low = line.to_ascii_lowercase();
    if low.contains("no upload buffer") {
        return None;
    }
    // Real larp log_video_memory format:
    // "video memory as the system counts it, ...: the card's own: budget 10956 MB, in use 9318 MB, ..."
    if low.contains("the card's own:") && low.contains("budget ") && low.contains("in use ") {
        let budget_mb = parse_first_f64_after(line, "budget ")?;
        let used_mb = parse_first_f64_after(line, "in use ")?;
        if budget_mb > 0.0 {
            let pct = ((used_mb * 100.0) / budget_mb).round().clamp(0.0, 999.0) as u32;
            return Some((
                format!("{:.1} / {:.1} GB", used_mb / 1024.0, budget_mb / 1024.0),
                Some(pct),
            ));
        }
    }
    // Generic "VRAM: 9.1 / 10.7 GB" or "card memory: 9318 / 10956 MB"
    if (low.contains("vram") || low.contains("video memory") || low.contains("card memory"))
        && low.contains('/')
    {
        let slash = line.find('/')?;
        let left_tok = line[..slash]
            .split(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | '(' | '['))
            .rev()
            .find(|s| !s.is_empty())?;
        let right_part = line[slash + 1..].trim();
        let mut right_it = right_part.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']'));
        let right_tok = right_it.next()?;
        let unit = right_it.next().unwrap_or("").to_ascii_lowercase();
        let clean = |s: &str| -> Option<f64> {
            let stripped: String = s
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
                .filter(|c| *c != ',')
                .collect();
            if stripped.is_empty() {
                None
            } else {
                stripped.parse::<f64>().ok()
            }
        };
        let used = clean(left_tok)?;
        let budget = clean(right_tok)?;
        let is_mb = unit.starts_with("mb")
            || unit.starts_with("mib")
            || right_tok.to_ascii_lowercase().ends_with("mb")
            || right_tok.to_ascii_lowercase().ends_with("mib");
        let is_gb = unit.starts_with("gb")
            || unit.starts_with("gib")
            || right_tok.to_ascii_lowercase().ends_with("gb")
            || right_tok.to_ascii_lowercase().ends_with("gib");
        if budget > 0.0 && (is_mb || is_gb) {
            let (u_gb, b_gb) = if is_mb {
                (used / 1024.0, budget / 1024.0)
            } else {
                (used, budget)
            };
            let pct = ((u_gb * 100.0) / b_gb).round().clamp(0.0, 999.0) as u32;
            return Some((format!("{u_gb:.1} / {b_gb:.1} GB"), Some(pct)));
        }
    }
    None
}

fn parse_in_flight_parts(line: &str) -> (Option<u64>, Option<usize>) {
    let low = line.to_ascii_lowercase();
    if low.contains("no upload buffer") {
        return (None, None);
    }
    let submits = parse_first_u64_after(line, "host gpu device removed after ")
        .or_else(|| {
            let marker = "submissions started ";
            let start = parse_first_u64_after(line, marker)?;
            let after_idx = low.find(marker)? + marker.len();
            let fin = parse_first_u64_after(&line[after_idx..], "finished ")?;
            Some(start.saturating_sub(fin))
        })
        .or_else(|| {
            let idx = low.find(" submissions started and not finished")?;
            let tok = line[..idx]
                .split(|c: char| c.is_whitespace() || matches!(c, '(' | ',' | ';' | ':'))
                .rev()
                .find(|s| !s.is_empty())?;
            tok.replace(',', "").parse::<u64>().ok()
        });

    let psos = if let Some(after_pipe) = find_after_ascii_ci(line, "pipelines: ") {
        let seg = after_pipe.split(';').next().unwrap_or(after_pipe).trim();
        let seg_low = seg.to_ascii_lowercase();
        if seg_low.starts_with("no creation running") || seg_low == "none" {
            Some(0)
        } else if !seg.is_empty() {
            Some(seg.split(',').filter(|s| !s.trim().is_empty()).count())
        } else {
            None
        }
    } else {
        None
    };

    (submits, psos)
}

fn extract_crash_facts(lines: &[&str], head_lines: &[&str]) -> CrashFacts {
    let build_commit = head_lines
        .iter()
        .chain(lines.iter())
        .find_map(|l| parse_build_commit(l));
    let (vram_summary, vram_pct) = lines
        .iter()
        .rev()
        .find_map(|l| parse_vram_summary(l))
        .map(|(s, p)| (Some(s), p))
        .unwrap_or((None, None));
    let mut submits = None;
    let mut psos = None;
    for l in lines.iter().rev() {
        let (s, p) = parse_in_flight_parts(l);
        if submits.is_none() {
            submits = s;
        }
        if psos.is_none() {
            psos = p;
        }
        if submits.is_some() && psos.is_some() {
            break;
        }
    }
    let in_flight_summary = match (submits, psos) {
        (Some(s), Some(p)) => Some(format!(
            "{s} submit{}, {p} PSO{}",
            if s == 1 { "" } else { "s" },
            if p == 1 { "" } else { "s" }
        )),
        (Some(s), None) => Some(format!("{s} submit{}", if s == 1 { "" } else { "s" })),
        (None, Some(p)) => Some(format!("{p} PSO{}", if p == 1 { "" } else { "s" })),
        (None, None) => None,
    };
    let hanging_shader = extract_dred_hanging_shader(lines);
    CrashFacts {
        build_commit,
        vram_summary,
        vram_pct,
        in_flight_summary,
        hanging_shader,
    }
}

fn attach_facts(mut diag: CrashDiagnosis, facts: &CrashFacts) -> CrashDiagnosis {
    if diag.build_commit.is_none() {
        diag.build_commit = facts.build_commit.clone();
    }
    if diag.vram_summary.is_none() {
        diag.vram_summary = facts.vram_summary.clone();
    }
    if diag.in_flight_summary.is_none() {
        diag.in_flight_summary = facts.in_flight_summary.clone();
    }
    if diag.hanging_shader.is_none() {
        diag.hanging_shader = facts.hanging_shader.clone();
    }
    diag
}

/// Decodes log bytes handling UTF-16 LE / BE BOMs cleanly (e.g. PowerShell-redirected `play.log`).
pub fn decode_log_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let mut units = Vec::with_capacity((bytes.len() - 2) / 2);
        for chunk in bytes[2..].chunks_exact(2) {
            units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let mut units = Vec::with_capacity((bytes.len() - 2) / 2);
        for chunk in bytes[2..].chunks_exact(2) {
            units.push(u16::from_be_bytes([chunk[0], chunk[1]]));
        }
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn find_after_ascii_ci<'a>(line: &'a str, needle: &str) -> Option<&'a str> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find(&needle.to_ascii_lowercase())?;
    let after = idx + needle.len();
    Some(line[after..].trim())
}

fn parse_stream_refusals(line: &str) -> Option<u64> {
    let lower = line.to_ascii_lowercase();
    if !lower.contains("streamed memory:") || !lower.contains("refused") {
        return None;
    }
    // Support forms like "refused 2470000", "refused=2470000", or "2,470,000 refused".
    let clean_num = |tok: &str| -> Option<u64> {
        let digits: String = tok.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            None
        } else {
            digits.parse::<u64>().ok()
        }
    };
    let tokens: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || matches!(c, '=' | ':' | ';' | '(' | ')' | '[' | ']'))
        .filter(|t| !t.is_empty())
        .collect();
    for (i, tok) in tokens.iter().enumerate() {
        if *tok == "refused" || *tok == "refusals" {
            if let Some(prev) = i.checked_sub(1).and_then(|j| clean_num(tokens[j])) {
                return Some(prev);
            }
            if let Some(next) = tokens.get(i + 1).and_then(|s| clean_num(s)) {
                return Some(next);
            }
        }
    }
    None
}

fn is_fatal_log_line(line: &str, exit_code: Option<i32>) -> bool {
    let lower = line.to_ascii_lowercase();
    let allow_soft_fatal = exit_code != Some(0);
    (allow_soft_fatal && (lower.contains("panicked at") || lower.contains("fatal error")))
        || lower.contains("known cause:")
        || lower.contains("unhandled exception")
        || lower.contains("host gpu failure")
        || lower.contains("0x8007000e")
        || lower.contains("e_outofmemory")
        || lower.contains("0x887a0005")
        || lower.contains("0x887a0006")
        || lower.contains("0x887a0007")
        || lower.contains("dxgi_error_device_hung")
        || lower.contains("dxgi_error_device_reset")
        || lower.contains("dxgi_error_device_removed")
        || lower.contains("no upload buffer")
        || lower.contains("moved memory of the layer's off the card")
        || lower.contains("out of video memory")
        || lower.contains("xessd3d12execute failed")
        || lower.contains("refused pso")
        || lower.contains("0xc0000005")
        || lower.contains("-1073741819")
        || lower.contains("0x80070057")
}

fn final_crash_block<'a, 'b>(crash_lines: &'b [&'a str]) -> &'b [&'a str] {
    if let Some(start) = crash_lines
        .iter()
        .rposition(|l| l.to_ascii_lowercase().starts_with("unix time "))
    {
        &crash_lines[start..]
    } else {
        crash_lines
    }
}

/// Parses `unix time <ts>, process <pid>` (or `unix time <ts>`) from the first line of a
/// `crashes.log` block.
fn parse_crash_block_header(block: &[&str]) -> (Option<u64>, Option<u32>) {
    let Some(first) = block.first() else {
        return (None, None);
    };
    let lower = first.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("unix time ") else {
        return (None, None);
    };
    let ts = rest
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u64>().ok());
    let pid = rest
        .split_once("process ")
        .and_then(|(_, after)| {
            after
                .trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<u32>().ok())
        });
    (ts, pid)
}

/// Returns `true` if `block` from append-only `crashes.log` could belong to the run described by
/// `(started_epoch, pid)`. Rejects blocks whose `unix time` precedes `started_epoch - 5` or whose
/// `process <pid>` disagrees with the finished run's `pid`.
fn crash_block_matches_run(block: &[&str], started_epoch: Option<u64>, pid: Option<u32>) -> bool {
    if block.is_empty() {
        return false;
    }
    let (block_ts, block_pid) = parse_crash_block_header(block);
    if let (Some(ts), Some(started)) = (block_ts, started_epoch)
        && ts < started.saturating_sub(5)
    {
        return false;
    }
    if let (Some(bpid), Some(rpid)) = (block_pid, pid)
        && bpid != rpid
    {
        return false;
    }
    true
}

/// Windows `STATUS_APPLICATION_HANG` (`0xCFFFFFFF`, signed `-805306369`), returned when Windows
/// closes an unresponsive application window.
const EXIT_STATUS_APPLICATION_HANG: i32 = -805_306_369;

fn extract_dred_hanging_shader(lines: &[&str]) -> Option<String> {
    let extract_tag = |text: &str| -> Option<String> {
        let low = text.to_ascii_lowercase();
        for prefix in ["indirect [", "dispatch [", "draw [", "mesh ["] {
            if let Some(start) = low.find(prefix) {
                let tail = &text[start..];
                if let Some(end) = tail.find(']') {
                    return Some(tail[..=end].trim().to_owned());
                }
            }
        }
        for prefix in ["[compute ", "[graphics ", "[mesh ", "[draw ", "[dispatch "] {
            if let Some(start) = low.find(prefix) {
                let tail = &text[start..];
                if let Some(end) = tail.find(']') {
                    return Some(tail[..=end].trim().to_owned());
                }
            }
        }
        None
    };

    // Pass 1: exact DRED `in_flight()` marker on `the first not finished`.
    for line in lines.iter().rev() {
        for seg in line.split(';').rev() {
            let seg = seg.trim();
            let low = seg.to_ascii_lowercase();
            if !low.contains("the first not finished") {
                continue;
            }
            if let Some(idx) = seg.find("): ") {
                let marker = seg[idx + 3..].trim();
                if !marker.is_empty() && !marker.to_ascii_lowercase().starts_with("no marker") {
                    return Some(extract_tag(marker).unwrap_or_else(|| marker.to_owned()));
                }
            }
            if let Some(tag) = extract_tag(seg) {
                return Some(tag);
            }
        }
    }

    // Pass 2: shader/pass tag on any DRED/breadcrumb/hang line.
    for line in lines.iter().rev() {
        let low = line.to_ascii_lowercase();
        if low.contains("dred")
            || low.contains("breadcrumb")
            || low.contains("list stopped")
            || low.contains("command ")
            || low.contains("0x887a000")
            || low.contains("dxgi_error_device_")
        {
            if let Some(tag) = extract_tag(line) {
                return Some(tag);
            }
        }
    }

    None
}

fn has_dred_markers(lines: &[&str]) -> bool {
    lines.iter().any(|l| {
        let low = l.to_ascii_lowercase();
        if low.contains("device-removed data is off") || low.contains("no breadcrumbs") {
            return false;
        }
        low.contains("dred: on")
            || low.contains("dred breadcrumbs")
            || low.contains("dred page fault")
            || low.contains("the first not finished")
            || low.contains("a list stopped at command")
            || (low.contains("larp_d3d12_dred=1") && !low.contains("off"))
    })
}

fn classify_crash_lines(
    lines: &[&str],
    head_lines: &[&str],
    exit_code: Option<i32>,
    dred_enabled: bool,
) -> Option<CrashDiagnosis> {
    let facts = extract_crash_facts(lines, head_lines);
    // 1. Explicit `known cause:` (+ optional `what helps:`) emitted by larp.exe.
    if let Some((idx, line)) = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(_, l)| find_after_ascii_ci(l, "known cause:").is_some())
    {
        let cause = find_after_ascii_ci(line, "known cause:")
            .unwrap_or(line)
            .to_owned();
        let help = lines[idx + 1..]
            .iter()
            .take(4)
            .find_map(|l| find_after_ascii_ci(l, "what helps:"))
            .map(str::to_owned)
            .unwrap_or_else(|| "Save the diagnostic ZIP and review the exact line above.".to_owned());
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "known_cause".to_owned(),
                title: "Known Issue Detected".to_owned(),
                cause,
                fix: help,
                exit_code,
                evidence_line: Some((*line).to_owned()),
                dred_enabled,
                actions: vec!["save_zip".to_owned(), "open_doctor".to_owned()],
                reason_code: None,
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 2a. Explicit Windows virtual-memory commit-limit exhaustion (ERROR_COMMITMENT_LIMIT / 1455).
    if let Some(line) = lines.iter().rev().find(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("error_commitment_limit")
            || low.contains("0x000005af")
            || low.contains("paging file is too small")
            || low.contains("os error 1455")
            || (low.contains("commit pressure:") && low.contains("to critical"))
    }) {
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "commit_limit_exhausted".to_owned(),
                title: "Windows Commit Limit Exhausted (Pagefile Too Small)".to_owned(),
                cause: "Windows ran out of virtual memory commit charge (ERROR_COMMITMENT_LIMIT / 1455).".to_owned(),
                fix: "Set a system-managed or at least 16 GB Windows pagefile (32 GB+ total commit limit) in System Properties -> Advanced -> Performance -> Virtual memory, and close background browsers/apps before relaunching.".to_owned(),
                exit_code,
                evidence_line: Some((*line).to_owned()),
                dred_enabled,
                actions: vec!["open_doctor".to_owned(), "save_zip".to_owned()],
                reason_code: Some("ERROR_COMMITMENT_LIMIT".to_owned()),
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // E_OUTOFMEMORY alone cannot distinguish system commit pressure from GPU allocation failure.
    if let Some(line) = lines.iter().rev().find(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("0x8007000e") || low.contains("e_outofmemory")
    }) {
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "out_of_memory".to_owned(),
                title: "Memory allocation failed".to_owned(),
                cause: "A memory allocation failed (0x8007000E)".to_owned(),
                fix: "Check GPU memory and Windows virtual memory commit limit (ensure a system-managed or >= 16 GB pagefile and >= 32 GB total commit limit, and close background apps).".to_owned(),
                exit_code,
                evidence_line: Some((*line).to_owned()),
                dred_enabled,
                actions: vec!["open_doctor".to_owned(), "save_zip".to_owned()],
                reason_code: Some("0x8007000E".to_owned()),
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 3. DXGI device hang / reset / removed — check specific root codes BEFORE generic 0x887A0005
    // (larp logs both 0x887A0005 and 0x887A0006 on the same line, so 0006 must win).
    let dxgi_match = lines
        .iter()
        .rev()
        .find(|l| {
            let low = l.to_ascii_lowercase();
            low.contains("0x887a0006") || low.contains("dxgi_error_device_hung")
        })
        .map(|l| ("0x887A0006", "GPU Hang (0x887A0006)", *l))
        .or_else(|| {
            lines
                .iter()
                .rev()
                .find(|l| {
                    let low = l.to_ascii_lowercase();
                    low.contains("0x887a0007") || low.contains("dxgi_error_device_reset")
                })
                .map(|l| ("0x887A0007", "GPU Reset (0x887A0007)", *l))
        })
        .or_else(|| {
            lines
                .iter()
                .rev()
                .find(|l| {
                    let low = l.to_ascii_lowercase();
                    low.contains("0x887a0005") || low.contains("dxgi_error_device_removed")
                })
                .map(|l| ("0x887A0005", "Device Removed (0x887A0005)", *l))
        });

    if let Some((code, title, line)) = dxgi_match {
        let dred_enabled = dred_enabled || facts.hanging_shader.is_some();
        let dred_note = if dred_enabled {
            "DRED breadcrumbs were enabled in this run."
        } else {
            "DRED was off — relaunch with DRED (Fast) to capture the exact GPU op/shader at playable FPS."
        };
        let cause = match facts.hanging_shader.as_deref() {
            Some(shader) => format!(
                "The GPU driver reset or stopped responding ({code}) at {shader}. {dred_note}"
            ),
            None => format!("The GPU driver reset or stopped responding ({code}). {dred_note}"),
        };
        let high_vram = facts.vram_pct.is_some_and(|p| p >= 95);
        let fix = if let Some(shader) = facts.hanging_shader.as_deref() {
            format!("Share the Crash ZIP with the DRED shader/op ({shader}) so the fault can be targeted.")
        } else if high_vram && !dred_enabled {
            "VRAM was near budget (>= 95%) — try lowering Texture Detail, Hair memory budget, or resolution, and relaunch with DRED (Fast) if it recurs.".to_owned()
        } else if high_vram {
            "VRAM was near budget (>= 95%) — try lowering Texture Detail, Hair memory budget, or resolution, and share the Crash ZIP.".to_owned()
        } else if !dred_enabled {
            "Relaunch with DRED (Fast) to capture the exact hung GPU op/shader at playable FPS, then share the Crash ZIP.".to_owned()
        } else {
            "DRED was on but did not name a shader. Check for a GPU driver update and share the Crash ZIP.".to_owned()
        };
        let actions = if dred_enabled {
            vec!["save_zip".to_owned(), "launch_dred".to_owned()]
        } else {
            vec![
                "launch_dred_only".to_owned(),
                "launch_dred".to_owned(),
                "save_zip".to_owned(),
            ]
        };
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "device_removed".to_owned(),
                title: title.to_owned(),
                cause,
                fix,
                exit_code,
                evidence_line: Some(line.to_owned()),
                dred_enabled,
                actions,
                reason_code: Some(code.to_owned()),
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 4. High streaming refusals (>= 100,000).
    if let Some((refusals, line)) = lines
        .iter()
        .rev()
        .find_map(|l| parse_stream_refusals(l).filter(|&n| n >= 100_000).map(|n| (n, *l)))
    {
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "stream_budget".to_owned(),
                title: "Streaming Budget Too Low".to_owned(),
                cause: format!("Texture streaming hit {refusals} refusals because the configured budget starved the pool."),
                fix: "Reduce texture detail. Keep the 2560 MiB stability budget on UMA systems with 18 GB RAM or less.".to_owned(),
                exit_code,
                evidence_line: Some(line.to_owned()),
                dred_enabled,
                actions: vec!["open_graphics_stream".to_owned(), "save_zip".to_owned()],
                reason_code: None,
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 5. VRAM Exhaustion (video memory / upload buffer allocation failure).
    if let Some(line) = lines.iter().rev().find(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("no upload buffer")
            || low.contains("moved memory of the layer's off the card")
            || low.contains("out of video memory")
    }) {
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "vram_exhausted".to_owned(),
                title: "GPU Ran Out of Video Memory (VRAM)".to_owned(),
                cause: "The game ran out of GPU video memory (VRAM) and could not allocate or keep buffers on the card.".to_owned(),
                fix: "Switch to Series S profile, lower Texture Detail, or reduce Frame Generation to 2x / Off.".to_owned(),
                exit_code,
                evidence_line: Some((*line).to_owned()),
                dred_enabled,
                actions: vec!["open_graphics_stream".to_owned(), "save_zip".to_owned()],
                reason_code: None,
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 6. Upscaler / Frame Generation Error (XeSS / XeFG / Streamline).
    if let Some(line) = lines.iter().rev().find(|l| {
        let low = l.to_ascii_lowercase();
        if low.contains("live multiplier refused") {
            return false;
        }
        if low.contains("xessd3d12execute failed") {
            return true;
        }
        let names_upscaler =
            low.contains("xefg") || low.contains("libxess") || low.contains("sl.interposer");
        let has_err = low.contains("error")
            || low.contains("fail")
            || low.contains("fatal")
            || low.contains("panic")
            || low.contains("crash")
            || low.contains("exception")
            || low.contains("fault")
            || low.contains("abort")
            || low.contains("status -")
            || low.contains("0x8");
        names_upscaler && has_err
    }) {
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "upscaler_error".to_owned(),
                title: "Upscaler / Frame Generation Error".to_owned(),
                cause: "The upscaler or frame generation runtime (XeSS / XeFG / Streamline) hit an error.".to_owned(),
                fix: "Update your GPU driver, verify bin\\xess\\ DLLs are intact, or test with Frame Generation Off.".to_owned(),
                exit_code,
                evidence_line: Some((*line).to_owned()),
                dred_enabled,
                actions: vec!["open_doctor".to_owned(), "save_zip".to_owned()],
                reason_code: None,
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 7. Missing Runtime Files (shader-replace or missing DLL / failed load at startup).
    if let Some(line) = lines.iter().rev().find(|l| {
        let low = l.to_ascii_lowercase();
        let missing_word = low.contains("missing")
            || low.contains("not found")
            || low.contains("cannot find")
            || low.contains("could not find")
            || low.contains("does not exist")
            || low.contains("failed to load")
            || low.contains("could not load");
        if low.contains("shader-replace") && (missing_word || low.contains("failed")) {
            return true;
        }
        let optional_probe = low.contains("nvngx_")
            || low.contains("sl.interposer")
            || low.contains("libxess")
            || low.contains("amd_fidelityfx")
            || low.contains("sdl3.dll");
        if optional_probe {
            return false;
        }
        let err_context =
            low.contains("error") || low.contains("fatal") || low.contains("panic");
        (low.contains(".dll") && missing_word && err_context)
            || (low.contains("failed to load") && err_context)
            || (low.contains("not found")
                && (err_context
                    || low.contains("missing")
                    || low.contains("cannot find")
                    || low.contains("could not find")))
    }) {
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "missing_runtime_files".to_owned(),
                title: "Missing Runtime Files".to_owned(),
                cause: "A required runtime file, shader replacement, or DLL could not be loaded during startup.".to_owned(),
                fix: "Re-extract the full release ZIP (including bin\\shader-replace\\ and bin\\D3D12\\), not just larp.exe.".to_owned(),
                exit_code,
                evidence_line: Some((*line).to_owned()),
                dred_enabled,
                actions: vec!["open_doctor".to_owned(), "save_zip".to_owned()],
                reason_code: None,
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 8. Access Violation / Invalid Argument / Refused PSO.
    let av_line = lines.iter().rev().find(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("0xc0000005")
            || low.contains("-1073741819")
            || low.contains("0x80070057")
            || low.contains("refused pso")
    });
    if av_line.is_some() || exit_code == Some(-1073741819) {
        let evidence = av_line.copied();
        let low = evidence.unwrap_or("").to_ascii_lowercase();
        let (reason_code, cause) = if low.contains("refused pso") {
            (
                None,
                "The GPU driver rejected a compiled graphics pipeline (Refused PSO), often caused by a stale shader cache or unsupported setting.",
            )
        } else if low.contains("0x80070057") {
            (
                Some("0x80070057".to_owned()),
                "Windows or the GPU driver rejected an invalid parameter (0x80070057 / E_INVALIDARG).",
            )
        } else {
            (
                Some("0xC0000005".to_owned()),
                "The process hit a memory access violation (0xC0000005 / -1073741819) — it tried to read or write invalid memory.",
            )
        };
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "access_violation_or_pso".to_owned(),
                title: "Access Violation / Refused PSO".to_owned(),
                cause: cause.to_owned(),
                fix: "Test with the Stock Series S profile, or clear stale shader/pipeline cache files and relaunch.".to_owned(),
                exit_code,
                evidence_line: evidence.map(str::to_owned),
                dred_enabled,
                actions: vec!["open_doctor".to_owned(), "save_zip".to_owned()],
                reason_code,
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    None
}

/// Pure parser that inspects tails of `play.log` and `crashes.log` and classifies the most recent
/// crash. Returns `None` on a clean run (exit code 0 or None with no fatal crash lines).
pub fn diagnose_crash_logs(
    play_log_tail: &str,
    crashes_log_tail: &str,
    exit_code: Option<i32>,
) -> Option<CrashDiagnosis> {
    diagnose_crash_logs_for_run("", play_log_tail, crashes_log_tail, exit_code, None, None)
}

fn diagnose_crash_logs_with_head(
    play_log_head: &str,
    play_log_tail: &str,
    crashes_log_tail: &str,
    exit_code: Option<i32>,
) -> Option<CrashDiagnosis> {
    diagnose_crash_logs_for_run(
        play_log_head,
        play_log_tail,
        crashes_log_tail,
        exit_code,
        None,
        None,
    )
}

/// Pure parser like [`diagnose_crash_logs`] that additionally guards append-only `crashes.log`
/// against stale blocks from earlier runs when `started_epoch` and/or `pid` are known.
pub fn diagnose_crash_logs_for_run(
    play_log_head: &str,
    play_log_tail: &str,
    crashes_log_tail: &str,
    exit_code: Option<i32>,
    started_epoch: Option<u64>,
    pid: Option<u32>,
) -> Option<CrashDiagnosis> {
    let non_zero_exit = exit_code.is_some_and(|c| c != 0);
    let head_lines: Vec<&str> = play_log_head.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let play_lines: Vec<&str> = play_log_tail.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let crash_lines: Vec<&str> = crashes_log_tail.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let has_fatal_play_line = play_lines.iter().any(|l| is_fatal_log_line(l, exit_code));
    if !non_zero_exit && !has_fatal_play_line {
        return None;
    }

    // Always diagnose the current run's `play.log` before append-only `crashes.log`, so stale
    // entries from earlier sessions cannot shadow a newer crash. When `started_epoch` or `pid`
    // is known, ignore `crashes.log`'s final block if its `unix time` / `process` disagrees.
    let play_dred = has_dred_markers(&play_lines);
    let raw_crash_block = final_crash_block(&crash_lines);
    let last_crash_block: &[&str] = if crash_block_matches_run(raw_crash_block, started_epoch, pid) {
        raw_crash_block
    } else {
        &[]
    };
    let fallback_dred = play_dred || has_dred_markers(last_crash_block);
    if let Some(diag) = classify_crash_lines(&play_lines, &head_lines, exit_code, play_dred) {
        let only_no_upload_buffer = diag.kind == "vram_exhausted"
            && diag
                .evidence_line
                .as_deref()
                .is_some_and(|l| l.to_ascii_lowercase().contains("no upload buffer"))
            && !play_lines.iter().any(|l| {
                let low = l.to_ascii_lowercase();
                low.contains("moved memory of the layer's off the card")
                    || low.contains("out of video memory")
            });
        if only_no_upload_buffer {
            if let Some(crash_diag) =
                classify_crash_lines(last_crash_block, &head_lines, exit_code, fallback_dred)
            {
                if matches!(
                    crash_diag.kind.as_str(),
                    "device_removed" | "known_cause" | "out_of_memory"
                ) {
                    let play_facts = extract_crash_facts(&play_lines, &head_lines);
                    return Some(attach_facts(crash_diag, &play_facts));
                }
            }
        }
        return Some(diag);
    }

    // Fall back only to a fresh final `unix time` block of `crashes.log`.
    if let Some(diag) = classify_crash_lines(last_crash_block, &head_lines, exit_code, fallback_dred) {
        return Some(diag);
    }

    // 4b. Windows STATUS_APPLICATION_HANG (0xCFFFFFFF / -805306369): window closed while hung.
    if exit_code == Some(EXIT_STATUS_APPLICATION_HANG) {
        let facts = extract_crash_facts(&play_lines, &head_lines);
        return Some(attach_facts(
            CrashDiagnosis {
                kind: "app_hang".to_owned(),
                title: "Window Not Responding (Closed)".to_owned(),
                cause: "The game window stopped responding and was closed by Windows (0xCFFFFFFF / STATUS_APPLICATION_HANG).".to_owned(),
                fix: "If this happened during heavy shader or world loading, wait longer or run Warm Shaders first; otherwise save the Crash & Log ZIP and attach it to your bug report.".to_owned(),
                exit_code,
                evidence_line: None,
                dred_enabled: fallback_dred,
                actions: vec!["save_zip".to_owned(), "open_doctor".to_owned()],
                reason_code: Some("0xCFFFFFFF".to_owned()),
                build_commit: None,
                vram_summary: None,
                in_flight_summary: None,
                hanging_shader: None,
            },
            &facts,
        ));
    }

    // 5. Generic non-zero crash fallback (`play.log` first, then final `crashes.log` block).
    let allow_soft_fatal = exit_code != Some(0);
    let is_generic_fatal = |l: &&&str| {
        let low = l.to_ascii_lowercase();
        low.contains("unhandled exception")
            || low.contains("host gpu failure")
            || (allow_soft_fatal && (low.contains("panicked at") || low.contains("fatal error")))
    };
    let fatal_line = play_lines
        .iter()
        .rev()
        .find(is_generic_fatal)
        .or_else(|| last_crash_block.iter().rev().find(is_generic_fatal))
        .copied();
    let code_label = exit_code
        .map(|c| format!("exit code {c}"))
        .unwrap_or_else(|| "a fatal error".to_owned());
    let cause = fatal_line
        .map(str::to_owned)
        .unwrap_or_else(|| format!("The game exited unexpectedly with {code_label}."));
    let facts = extract_crash_facts(&play_lines, &head_lines);
    Some(attach_facts(
        CrashDiagnosis {
            kind: "generic_crash".to_owned(),
            title: "Last Run Ended Unexpectedly".to_owned(),
            cause,
            fix: "Save the Crash & Log ZIP and attach it to your bug report.".to_owned(),
            exit_code,
            evidence_line: fatal_line.map(str::to_owned),
            dred_enabled: fallback_dred,
            actions: vec!["save_zip".to_owned()],
            reason_code: None,
            build_commit: None,
            vram_summary: None,
            in_flight_summary: None,
            hanging_shader: None,
        },
        &facts,
    ))
}

/// Reads the last ~2 MiB of `play.log` and ~16 KiB of `crashes.log` (`data\<title_id>\` first)
/// and returns a structured diagnosis when the last run crashed or exited non-zero.
pub fn diagnose_last_crash(
    resolved: &ResolvedPaths,
    logs_dir: &Path,
    exit_code: Option<i32>,
    started_epoch: Option<u64>,
    pid: Option<u32>,
) -> Option<CrashDiagnosis> {
    let larp_root = resolved.larp_root.as_deref().map(Path::new);
    let settings_parent = resolved
        .settings_ini
        .as_deref()
        .and_then(|p| Path::new(p).parent());

    let play_path = [
        Some(logs_dir.join("play.log")),
        larp_root.map(|r| r.join("play.log")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file());

    let crashes_path = [
        settings_parent.map(|d| d.join("crashes.log")),
        Some(logs_dir.join("crashes.log")),
        larp_root.map(|r| r.join("crashes.log")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file());

    let play_head = play_path
        .as_deref()
        .and_then(|p| read_file_head(p, MAX_DIAG_PLAY_LOG_HEAD_BYTES).ok())
        .map(|b| decode_log_bytes(&b))
        .unwrap_or_default();
    let play_tail = play_path
        .and_then(|p| read_file_or_tail(&p, MAX_DIAG_PLAY_LOG_BYTES).ok())
        .map(|b| decode_log_bytes(&b))
        .unwrap_or_default();
    let crashes_tail = crashes_path
        .and_then(|p| read_file_or_tail(&p, MAX_DIAG_CRASHES_LOG_BYTES).ok())
        .map(|b| decode_log_bytes(&b))
        .unwrap_or_default();

    diagnose_crash_logs_for_run(
        &play_head,
        &play_tail,
        &crashes_tail,
        exit_code,
        started_epoch,
        pid,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powercfg_parser_detects_power_saver_and_balanced() {
        let (name, guid) = parse_powercfg_output(
            "Power Scheme GUID: a1841308-3541-4fab-bc81-f71556f20b4a  (Power saver)\r\n",
        );
        assert_eq!(name, "Power saver");
        assert_eq!(
            guid.as_deref(),
            Some("a1841308-3541-4fab-bc81-f71556f20b4a")
        );

        let (name2, guid2) = parse_powercfg_output(
            "Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced)",
        );
        assert_eq!(name2, "Balanced");
        assert_eq!(
            guid2.as_deref(),
            Some("381b4222-f694-41f0-9685-ff5bb260df2e")
        );
    }

    fn mock_win_scope(adapter_fill: char, driver_hex: &str, mode: &str) -> String {
        let adapter: String = std::iter::repeat_n(adapter_fill, 64).collect();
        format!("blobs-windows-v1-{adapter}-{driver_hex}-{mode}")
    }

    #[test]
    fn clean_compiled_cache_removes_only_compiled_artifacts_and_preserves_discovery_lists() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-clean-cache-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let shaders_dir = cache_dir.join("shaders");
        let shaders_sub = shaders_dir.join("nested");
        let pipes_dir = cache_dir.join("pipelines");
        let blobs_win = pipes_dir.join(mock_win_scope('a', "0000000000000001", "plain"));
        let blobs_wine = pipes_dir.join("blobs-vkd3d-host");
        let unrelated_sibling = pipes_dir.join("blobs-photos");
        let data_dir = base.join("data");

        fs::create_dir_all(&shaders_sub).unwrap();
        fs::create_dir_all(&blobs_win).unwrap();
        fs::create_dir_all(&blobs_wine).unwrap();
        fs::create_dir_all(&unrelated_sibling).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        let blob1 = format_hex_lower_16(&key_for_index(1));
        let blob2 = format_hex_lower_16(&key_for_index(2));

        // Files that MUST be removed
        fs::write(shaders_dir.join("a.dxil"), vec![1u8; 100]).unwrap();
        fs::write(shaders_sub.join("b.dxil"), vec![2u8; 200]).unwrap();
        write_sharded_blob(&blobs_win, &blob1, &vec![3u8; 300]);
        write_sharded_blob(&blobs_wine, &blob2, &vec![4u8; 400]);
        fs::write(pipes_dir.join("warm-manifest-v1.bin"), vec![5u8; 50]).unwrap();
        fs::write(pipes_dir.join("warm-manifest.bin"), vec![6u8; 25]).unwrap();
        fs::write(pipes_dir.join("warm-bad.txt"), b"deadhash\n").unwrap();

        // Files that MUST be strictly preserved (including sibling blobs-photos & unknown file inside valid scope)
        fs::write(pipes_dir.join("created-shaders.bin"), b"shaders-list").unwrap();
        fs::write(pipes_dir.join("created-pipelines.bin"), b"pipelines-list").unwrap();
        fs::write(pipes_dir.join("drawn-pipelines.txt"), b"drawn-list\n").unwrap();
        fs::write(pipes_dir.join("notes.txt"), b"keep-me").unwrap();
        fs::write(unrelated_sibling.join("keep.jpg"), b"precious-photo").unwrap();
        fs::write(blobs_win.join("notes.txt"), b"user-note-inside-scope").unwrap();
        fs::write(cache_dir.join("unrelated.bin"), b"keep-root").unwrap();
        fs::write(data_dir.join("save.dat"), b"precious-save").unwrap();

        let res = clean_compiled_cache(Some(&cache_dir), None).expect("clean should succeed");
        assert_eq!(res.removed_files, 7);
        assert_eq!(res.freed_bytes, 100 + 200 + 300 + 400 + 50 + 25 + 9);

        // Compiled artifacts removed
        assert!(!shaders_dir.exists());
        assert!(!blobs_wine.exists());
        assert!(!blobs_win.join(&blob1[..2]).exists());
        assert!(!pipes_dir.join("warm-manifest-v1.bin").exists());
        assert!(!pipes_dir.join("warm-manifest.bin").exists());
        assert!(!pipes_dir.join("warm-bad.txt").exists());

        // Sibling unrelated folder & unknown file inside valid scope MUST survive
        assert_eq!(
            fs::read(unrelated_sibling.join("keep.jpg")).unwrap(),
            b"precious-photo"
        );
        assert_eq!(
            fs::read(blobs_win.join("notes.txt")).unwrap(),
            b"user-note-inside-scope"
        );

        // Discovery lists & unrelated files & data_dir preserved
        assert_eq!(
            fs::read(pipes_dir.join("created-shaders.bin")).unwrap(),
            b"shaders-list"
        );
        assert_eq!(
            fs::read(pipes_dir.join("created-pipelines.bin")).unwrap(),
            b"pipelines-list"
        );
        assert_eq!(
            fs::read(pipes_dir.join("drawn-pipelines.txt")).unwrap(),
            b"drawn-list\n"
        );
        assert_eq!(fs::read(pipes_dir.join("notes.txt")).unwrap(), b"keep-me");
        assert_eq!(
            fs::read(cache_dir.join("unrelated.bin")).unwrap(),
            b"keep-root"
        );
        assert_eq!(fs::read(data_dir.join("save.dat")).unwrap(), b"precious-save");

        // Second run is a clean no-op
        let res2 = clean_compiled_cache(Some(&cache_dir), None).expect("second clean should succeed");
        assert_eq!(res2.removed_files, 0);
        assert_eq!(res2.freed_bytes, 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn external_pipeline_cache_dir_is_cleaned_pruned_and_warm_bad_cleared() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-ext-pipe-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let shaders_dir = cache_dir.join("shaders");
        let ext_pipes = base.join("external-pipelines");
        let active_dir = ext_pipes.join(mock_win_scope('a', "0000000000000001", "plain"));
        let stale_dir = ext_pipes.join(mock_win_scope('b', "0000000000000000", "plain"));
        let photos_dir = ext_pipes.join("blobs-photos");

        fs::create_dir_all(&shaders_dir).unwrap();
        fs::create_dir_all(&active_dir).unwrap();
        fs::create_dir_all(&stale_dir).unwrap();
        fs::create_dir_all(&photos_dir).unwrap();

        // Discovery lists & unrelated user files MUST survive both prune and clean.
        fs::write(ext_pipes.join("created-shaders.bin"), b"ext-cs").unwrap();
        fs::write(ext_pipes.join("created-pipelines.bin"), b"ext-cp").unwrap();
        fs::write(ext_pipes.join("drawn-pipelines.txt"), b"ext-dp\n").unwrap();
        fs::write(photos_dir.join("keep.jpg"), b"family-photo").unwrap();
        fs::write(stale_dir.join("notes.txt"), b"stale-scope-user-note").unwrap();
        fs::write(active_dir.join("notes.txt"), b"active-scope-user-note").unwrap();
        fs::write(shaders_dir.join("s1.dxil"), vec![1u8; 64]).unwrap();

        let keys: Vec<[u8; 16]> = (0..10).map(key_for_index).collect();
        let active_hex = format_hex_lower_16(&keys[0]);
        let stale_hex = format_hex_lower_16(&key_for_index(999));
        write_sharded_blob(&active_dir, &active_hex, &vec![2u8; 100]);
        write_sharded_blob(&stale_dir, &stale_hex, &vec![3u8; 150]);
        fs::write(
            active_dir.join("warm-manifest-v1.bin"),
            make_manifest_bytes(&keys, &[]),
        )
        .unwrap();
        fs::write(active_dir.join("warm-bad.txt"), b"deadbeef\n").unwrap();

        // 1. clear_warm_bad removes warm-bad.txt from external pipelines dir.
        assert!(clear_warm_bad(Some(&cache_dir), Some(&ext_pipes)));
        assert!(!active_dir.join("warm-bad.txt").exists());
        assert!(!clear_warm_bad(Some(&cache_dir), Some(&ext_pipes)));

        // 2. prune_old_cache prunes stale blob inside stale_dir while keeping photos_dir AND stale_dir/notes.txt!
        let pruned = prune_old_cache(Some(&cache_dir), Some(&ext_pipes)).unwrap();
        assert_eq!(pruned.removed_files, 1);
        assert_eq!(pruned.freed_bytes, 150);
        assert!(!stale_dir.join(&stale_hex[..2]).exists());
        assert_eq!(fs::read(stale_dir.join("notes.txt")).unwrap(), b"stale-scope-user-note");
        assert_eq!(fs::read(photos_dir.join("keep.jpg")).unwrap(), b"family-photo");
        assert!(active_dir.exists());
        assert_eq!(fs::read(ext_pipes.join("created-shaders.bin")).unwrap(), b"ext-cs");

        // 3. clean_compiled_cache cleans shaders/ AND external pipelines blobs/manifests while preserving
        //    discovery lists, blobs-photos/keep.jpg, AND notes.txt inside valid scopes!
        let cleaned = clean_compiled_cache(Some(&cache_dir), Some(&ext_pipes)).unwrap();
        assert_eq!(cleaned.removed_files, 3); // s1.dxil + active blob + warm-manifest-v1.bin
        assert!(!shaders_dir.exists());
        assert!(!active_dir.join(&active_hex[..2]).exists());
        assert!(!active_dir.join("warm-manifest-v1.bin").exists());
        assert_eq!(fs::read(active_dir.join("notes.txt")).unwrap(), b"active-scope-user-note");
        assert_eq!(fs::read(stale_dir.join("notes.txt")).unwrap(), b"stale-scope-user-note");
        assert_eq!(fs::read(photos_dir.join("keep.jpg")).unwrap(), b"family-photo");
        assert_eq!(fs::read(ext_pipes.join("created-shaders.bin")).unwrap(), b"ext-cs");
        assert_eq!(fs::read(ext_pipes.join("created-pipelines.bin")).unwrap(), b"ext-cp");
        assert_eq!(fs::read(ext_pipes.join("drawn-pipelines.txt")).unwrap(), b"ext-dp\n");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_child_pipelines_dir_matches_larp_core_and_ignores_inherited_env() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-resolve-pipe-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("larp-root");
        let cache = base.join("cache");
        let ini = base.join("settings.ini");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&cache).unwrap();

        let empty_env = BTreeMap::new();

        // 1. Default fallback when no custom_env and no INI override.
        let def = resolve_child_pipelines_dir(Some(&cache), Some(&root), None, Some(&ini), &empty_env)
            .unwrap();
        assert_eq!(def, Some(std::path::absolute(cache.join("pipelines")).unwrap()));

        // 2. INI setting wins when custom_env is absent (inherited env is never consulted).
        let ini_dir = base.join("from-ini");
        fs::write(
            &ini,
            format!("[layer]\npipeline_cache_dir = \"{}\"\n", ini_dir.display()),
        )
        .unwrap();
        let from_ini =
            resolve_child_pipelines_dir(Some(&cache), Some(&root), None, Some(&ini), &empty_env)
                .unwrap();
        assert_eq!(from_ini, Some(std::path::absolute(&ini_dir).unwrap()));

        // 3. custom_env LARP_PIPELINE_CACHE_DIR is blocked as a managed path override (3C-69),
        //    so INI pipeline_cache_dir stays authoritative and custom_env cannot hijack cleanup.
        let custom_dir = base.join("from-custom-env");
        let mut custom_env = BTreeMap::new();
        custom_env.insert(
            "LARP_PIPELINE_CACHE_DIR".to_owned(),
            format!("\"{}\"", custom_dir.display()),
        );
        let from_custom =
            resolve_child_pipelines_dir(Some(&cache), Some(&root), None, Some(&ini), &custom_env)
                .unwrap();
        assert_eq!(from_custom, Some(std::path::absolute(&ini_dir).unwrap()));

        // 4. Relative path resolves against larp_root (child CWD); "auto"/"off"/"none" are NOT stripped.
        fs::write(&ini, "[layer]\npipeline_cache_dir = auto\n").unwrap();
        let rel_auto =
            resolve_child_pipelines_dir(Some(&cache), Some(&root), None, Some(&ini), &empty_env)
                .unwrap();
        assert_eq!(rel_auto, Some(std::path::absolute(root.join("auto")).unwrap()));

        // 5. Only empty or "default" (case-insensitive) falls back to <cache>/pipelines.
        fs::write(&ini, "[layer]\npipeline_cache_dir = DEFAULT\n").unwrap();
        let def_kw =
            resolve_child_pipelines_dir(Some(&cache), Some(&root), None, Some(&ini), &empty_env)
                .unwrap();
        assert_eq!(def_kw, Some(std::path::absolute(cache.join("pipelines")).unwrap()));

        // 6. Relative path without larp_root fails closed (Err).
        fs::write(&ini, "[layer]\npipeline_cache_dir = rel-pipes\n").unwrap();
        assert!(
            resolve_child_pipelines_dir(Some(&cache), None, None, Some(&ini), &empty_env).is_err()
        );

        // 7. Unreadable settings.ini (e.g. directory at settings.ini path) fails closed (Err).
        let bad_ini = base.join("bad-settings-dir");
        fs::create_dir_all(&bad_ini).unwrap();
        assert!(
            resolve_child_pipelines_dir(Some(&cache), Some(&root), None, Some(&bad_ini), &empty_env)
                .is_err()
        );

        // 8. When game_dir is unset (`settings_ini = None`), mirrors `apps/larp/src/warm.rs::find_settings`
        //    by discovering `<data_dir>/<8hex>/settings.ini` (ignoring non-8hex folders).
        let data_dir = base.join("data");
        let title_dir = data_dir.join("4A5B6C7D");
        let external_dir = base.join("external-pipelines");
        fs::create_dir_all(&title_dir).unwrap();
        fs::create_dir_all(data_dir.join("backups")).unwrap();
        fs::write(
            title_dir.join("settings.ini"),
            format!("[layer]\npipeline_cache_dir = \"{}\"\n", external_dir.display()),
        )
        .unwrap();
        let discovered =
            resolve_child_pipelines_dir(Some(&cache), Some(&root), Some(&data_dir), None, &empty_env)
                .unwrap();
        assert_eq!(discovered, Some(std::path::absolute(&external_dir).unwrap()));

        // 9. Non-regular discovered settings.ini fails closed (Err).
        fs::remove_file(title_dir.join("settings.ini")).unwrap();
        fs::create_dir_all(title_dir.join("settings.ini")).unwrap();
        assert!(
            resolve_child_pipelines_dir(Some(&cache), Some(&root), Some(&data_dir), None, &empty_env)
                .is_err()
        );
        fs::remove_dir_all(title_dir.join("settings.ini")).unwrap();
        fs::write(
            title_dir.join("settings.ini"),
            format!("[layer]\npipeline_cache_dir = \"{}\"\n", external_dir.display()),
        )
        .unwrap();

        // 10. Multiple 8-hex subdirectories fall back to `<cache>/pipelines` (matching `warm.rs`).
        fs::create_dir_all(data_dir.join("01234567")).unwrap();
        let multi =
            resolve_child_pipelines_dir(Some(&cache), Some(&root), Some(&data_dir), None, &empty_env)
                .unwrap();
        assert_eq!(multi, Some(std::path::absolute(cache.join("pipelines")).unwrap()));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collect_cache_info_handles_nested_default_and_custom_pipeline_dirs() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-cache-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let shaders_dir = cache_dir.join("shaders");
        let nested_pipes = cache_dir.join("pipelines");
        let custom_pipes = base.join("custom-pipelines");

        fs::create_dir_all(&shaders_dir).unwrap();
        fs::create_dir_all(&nested_pipes).unwrap();
        fs::create_dir_all(&custom_pipes).unwrap();

        fs::write(shaders_dir.join("s1.dxil"), vec![1u8; 100]).unwrap();
        fs::write(nested_pipes.join("p1.pso"), vec![2u8; 250]).unwrap();
        fs::write(nested_pipes.join("p2.pso"), vec![3u8; 150]).unwrap();
        fs::write(custom_pipes.join("c1.pso"), vec![4u8; 300]).unwrap();

        // 1. Unset pipeline_cache_dir falls back to <cache_dir>\pipelines without double-counting.
        let nested_info = collect_cache_info(Some(&cache_dir), None);
        let pipe = nested_info
            .pipeline_cache
            .as_ref()
            .expect("nested pipelines dir should be detected");
        assert!(pipe.exists);
        assert_eq!(pipe.file_count, 2);
        assert_eq!(pipe.total_bytes, 400);
        assert_eq!(nested_info.cache.as_ref().unwrap().total_bytes, 500);
        assert_eq!(nested_info.total_bytes, 500);

        // Explicit nested pipeline_cache_dir also avoids double-counting.
        let explicit_nested = collect_cache_info(Some(&cache_dir), Some(&nested_pipes));
        assert_eq!(explicit_nested.total_bytes, 500);

        // 2. Separate custom pipeline_cache_dir sums cleanly without overlap.
        let separate_info = collect_cache_info(Some(&cache_dir), Some(&custom_pipes));
        let custom_stats = separate_info
            .pipeline_cache
            .as_ref()
            .expect("custom pipelines dir should be detected");
        assert!(custom_stats.exists);
        assert_eq!(custom_stats.file_count, 1);
        assert_eq!(custom_stats.total_bytes, 300);
        assert_eq!(separate_info.total_bytes, 800);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rebar_check_maps_status_and_vendor_severities() {
        for vendor in [GpuVendor::Intel, GpuVendor::Nvidia, GpuVendor::Amd, GpuVendor::Unknown] {
            let ok = rebar_check("Enabled", vendor);
            assert_eq!(ok.id, "rebar");
            assert_eq!(ok.severity, DoctorSeverity::Ok);
            assert_eq!(ok.detail, "D3D12 reports GPU Upload Heap support.");
        }

        let intel_disabled = rebar_check("Disabled", GpuVendor::Intel);
        assert_eq!(intel_disabled.severity, DoctorSeverity::Warn);
        assert!(intel_disabled.detail.contains("Intel Arc"));

        for vendor in [GpuVendor::Nvidia, GpuVendor::Amd, GpuVendor::Unknown] {
            let other_disabled = rebar_check("Disabled", vendor);
            assert_eq!(other_disabled.severity, DoctorSeverity::Ok);
        }

        for vendor in [GpuVendor::Intel, GpuVendor::Nvidia, GpuVendor::Unknown] {
            let unknown = rebar_check("Unknown", vendor);
            assert_eq!(unknown.severity, DoctorSeverity::Warn);
            assert!(unknown.detail.contains("Windows 10"));
            assert!(unknown.detail.contains(r"bin\D3D12\D3D12Core.dll"));
            assert!(unknown.detail.contains("BIOS ReBAR"));
        }
    }

    fn make_manifest_bytes(blob_keys: &[[u8; 16]], trailing: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(40 + blob_keys.len() * 32 + trailing.len());
        out.extend_from_slice(b"VICMAN01");
        out.extend_from_slice(&[0xABu8; 32]); // identity
        for (i, key) in blob_keys.iter().enumerate() {
            let mut rec = [0u8; 32];
            rec[..16].copy_from_slice(&(i as u128).to_le_bytes()); // title_key
            rec[16..32].copy_from_slice(key); // blob_name
            out.extend_from_slice(&rec);
        }
        out.extend_from_slice(trailing);
        out
    }

    fn key_for_index(idx: u32) -> [u8; 16] {
        let mut k = [0u8; 16];
        k[0..4].copy_from_slice(&idx.to_be_bytes());
        k[12..16].copy_from_slice(&(!idx).to_be_bytes());
        k
    }

    fn write_sharded_blob(blobs_dir: &Path, hex_name: &str, bytes: &[u8]) {
        let p = blobs_dir.join(&hex_name[..2]).join(&hex_name[2..]);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    #[test]
    fn parse_warm_manifest_blobs_valid_torn_and_bad_magic() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-manifest-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Missing file -> None
        assert_eq!(parse_warm_manifest_blobs(&base), None);

        // Bad magic -> None
        let mut bad = make_manifest_bytes(&[key_for_index(1)], &[]);
        bad[0] = b'X';
        fs::write(base.join("warm-manifest-v1.bin"), &bad).unwrap();
        assert_eq!(parse_warm_manifest_blobs(&base), None);

        // Short header -> None
        fs::write(base.join("warm-manifest-v1.bin"), b"VICMAN01short").unwrap();
        assert_eq!(parse_warm_manifest_blobs(&base), None);

        // Header only (empty records) -> None
        fs::write(base.join("warm-manifest-v1.bin"), make_manifest_bytes(&[], &[])).unwrap();
        assert_eq!(parse_warm_manifest_blobs(&base), None);

        // Valid records + torn trailing 19 bytes -> decodes complete records only
        let k1 = key_for_index(0x0102_0304);
        let k2 = key_for_index(0xDEAD_BEEF);
        let valid = make_manifest_bytes(&[k1, k2, k1], &[0xFF; 19]);
        fs::write(base.join("warm-manifest-v1.bin"), &valid).unwrap();
        let parsed = parse_warm_manifest_blobs(&base).expect("valid manifest should parse");
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains(&format_hex_lower_16(&k1)));
        assert!(parsed.contains(&format_hex_lower_16(&k2)));

        // Duplicate title_key -> later record overwrites earlier record (matching manifest.rs)
        let old_blob = key_for_index(0x1111_0001);
        let new_blob = key_for_index(0x2222_0002);
        let keep_blob = key_for_index(0x3333_0003);
        let mut dup = Vec::with_capacity(40 + 3 * 32);
        dup.extend_from_slice(b"VICMAN01");
        dup.extend_from_slice(&[0xABu8; 32]);
        let title_a = 1u128.to_le_bytes();
        let title_b = 2u128.to_le_bytes();
        for (tk, bn) in [(title_a, old_blob), (title_b, keep_blob), (title_a, new_blob)] {
            dup.extend_from_slice(&tk);
            dup.extend_from_slice(&bn);
        }
        fs::write(base.join("warm-manifest-v1.bin"), &dup).unwrap();
        let parsed_dup = parse_warm_manifest_blobs(&base).expect("dup manifest should parse");
        assert_eq!(parsed_dup.len(), 2);
        assert!(!parsed_dup.contains(&format_hex_lower_16(&old_blob)));
        assert!(parsed_dup.contains(&format_hex_lower_16(&new_blob)));
        assert!(parsed_dup.contains(&format_hex_lower_16(&keep_blob)));

        let _ = fs::remove_dir_all(&base);
    }

    fn set_file_mtime(path: &Path, secs_from_epoch: u64) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        let ts = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_from_epoch);
        f.set_modified(ts).unwrap();
    }

    #[test]
    fn scoped_blobs_dirs_manifest_and_warm_bad_scan_prune_and_tie_fail_closed() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-scoped-blobs-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let pipes_dir = cache_dir.join("pipelines");
        let old_drv = pipes_dir.join(mock_win_scope('a', "0000000000000001", "plain"));
        let cur_pix = pipes_dir.join(mock_win_scope('a', "0000000000000002", "pix"));
        let cur_plain = pipes_dir.join(mock_win_scope('a', "0000000000000002", "plain"));
        fs::create_dir_all(&old_drv).unwrap();
        fs::create_dir_all(&cur_pix).unwrap();
        fs::create_dir_all(&cur_plain).unwrap();

        // Discovery lists must always be preserved
        fs::write(pipes_dir.join("created-shaders.bin"), b"cs").unwrap();
        fs::write(pipes_dir.join("created-pipelines.bin"), b"cp").unwrap();
        fs::write(pipes_dir.join("drawn-pipelines.txt"), b"dp").unwrap();

        // Old driver dir with older manifest + blob + stale warm-bad.txt
        let old_key = key_for_index(10);
        let old_hex = format_hex_lower_16(&old_key);
        write_sharded_blob(&old_drv, &old_hex, &vec![1u8; 110]);
        let old_man_bytes = make_manifest_bytes(&[old_key], &[]);
        let old_man = old_drv.join("warm-manifest-v1.bin");
        fs::write(&old_man, &old_man_bytes).unwrap();
        set_file_mtime(&old_man, 1_700_000_000);
        fs::write(old_drv.join("warm-bad.txt"), b"oldbad\n").unwrap();

        // Current -pix dir with even newer manifest than cur_plain (plain must still win!)
        let pix_key = key_for_index(20);
        let pix_hex = format_hex_lower_16(&pix_key);
        write_sharded_blob(&cur_pix, &pix_hex, &vec![2u8; 220]);
        let pix_man_bytes = make_manifest_bytes(&[pix_key], &[]);
        let pix_man = cur_pix.join("warm-manifest-v1.bin");
        fs::write(&pix_man, &pix_man_bytes).unwrap();
        set_file_mtime(&pix_man, 1_700_000_900);

        // Current -plain dir with >= 100 entries, duplicate title_key (later wins),
        // an unreferenced blob, and a warm-bad.txt inside active dir.
        let mut active_bytes = Vec::new();
        active_bytes.extend_from_slice(b"VICMAN01");
        active_bytes.extend_from_slice(&[0xCDu8; 32]);
        let superseded_hex = format_hex_lower_16(&key_for_index(777));
        let replacement_key = key_for_index(778);
        let replacement_hex = format_hex_lower_16(&replacement_key);
        for i in 0..105u32 {
            let tk = (i as u128).to_le_bytes();
            let bn = if i == 0 {
                key_for_index(777)
            } else {
                key_for_index(1000 + i)
            };
            active_bytes.extend_from_slice(&tk);
            active_bytes.extend_from_slice(&bn);
        }
        // Overwrite title_key 0 with replacement_key
        active_bytes.extend_from_slice(&0u128.to_le_bytes());
        active_bytes.extend_from_slice(&replacement_key);

        let cur_man = cur_plain.join("warm-manifest-v1.bin");
        fs::write(&cur_man, &active_bytes).unwrap();
        set_file_mtime(&cur_man, 1_700_000_500);

        let active_keep_hex = format_hex_lower_16(&key_for_index(1001));
        let unref_hex = format_hex_lower_16(&key_for_index(9999));
        write_sharded_blob(&cur_plain, &active_keep_hex, &vec![3u8; 50]);
        write_sharded_blob(&cur_plain, &replacement_hex, &vec![3u8; 60]);
        write_sharded_blob(&cur_plain, &superseded_hex, &vec![4u8; 70]);
        write_sharded_blob(&cur_plain, &unref_hex, &vec![5u8; 80]);
        let active_wb_bytes = b"activebad\n";
        fs::write(cur_plain.join("warm-bad.txt"), active_wb_bytes).unwrap();

        // Exact expected stale totals (no double counting of old_drv/warm-bad.txt):
        // old_drv: blob (110) + manifest + warm-bad (7) = 3 files
        // cur_pix: blob (220) + manifest = 2 files
        // cur_plain: superseded (70) + unref (80) + warm-bad (10) = 3 files
        let expected_files = 3 + 2 + 3;
        let expected_bytes = 110
            + old_man_bytes.len() as u64
            + 7
            + 220
            + pix_man_bytes.len() as u64
            + 70
            + 80
            + active_wb_bytes.len() as u64;

        let scan = scan_stale_cache(Some(&cache_dir));
        assert_eq!(scan.stale_dirs, 2);
        assert_eq!(scan.stale_files, expected_files);
        assert_eq!(scan.stale_bytes, expected_bytes);

        // Post-warm variant preserves active_dir/warm-bad.txt while pruning stale dirs & blobs
        let res_keep = prune_old_cache_keep_quarantine(Some(&cache_dir), None).unwrap();
        assert_eq!(res_keep.removed_files, expected_files - 1);
        assert_eq!(res_keep.freed_bytes, expected_bytes - active_wb_bytes.len() as u64);
        assert!(!old_drv.exists());
        assert!(!cur_pix.exists());
        assert!(cur_plain.join("warm-bad.txt").is_file());
        assert!(cur_plain.join("warm-manifest-v1.bin").is_file());
        assert!(cur_plain.join(&active_keep_hex[..2]).join(&active_keep_hex[2..]).is_file());
        assert!(cur_plain.join(&replacement_hex[..2]).join(&replacement_hex[2..]).is_file());
        assert!(!cur_plain.join(&superseded_hex[..2]).join(&superseded_hex[2..]).exists());
        assert!(!cur_plain.join(&unref_hex[..2]).join(&unref_hex[2..]).exists());
        assert_eq!(fs::read(pipes_dir.join("created-shaders.bin")).unwrap(), b"cs");
        assert_eq!(fs::read(pipes_dir.join("created-pipelines.bin")).unwrap(), b"cp");
        assert_eq!(fs::read(pipes_dir.join("drawn-pipelines.txt")).unwrap(), b"dp");

        // Manual prune_old_cache removes active_dir/warm-bad.txt
        let res_wb = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(res_wb.removed_files, 1);
        assert_eq!(res_wb.freed_bytes, active_wb_bytes.len() as u64);
        assert!(!cur_plain.join("warm-bad.txt").exists());

        // clear_warm_bad removes blobs*/warm-bad.txt
        fs::write(cur_plain.join("warm-bad.txt"), b"retry\n").unwrap();
        assert!(clear_warm_bad(Some(&cache_dir), None));
        assert!(!cur_plain.join("warm-bad.txt").exists());
        assert!(!clear_warm_bad(Some(&cache_dir), None));

        // Tie test: two -plain dirs with identical mtime AND identical entry count -> fail-closed
        let tie_dir = pipes_dir.join(mock_win_scope('b', "0000000000000002", "plain"));
        fs::create_dir_all(&tie_dir).unwrap();
        let tie_key = key_for_index(1001);
        write_sharded_blob(&tie_dir, &format_hex_lower_16(&tie_key), &vec![9u8; 40]);
        let tie_man = tie_dir.join("warm-manifest-v1.bin");
        fs::write(&tie_man, &active_bytes).unwrap();
        set_file_mtime(&cur_man, 1_700_000_500);
        set_file_mtime(&tie_man, 1_700_000_500);

        let scan_tie = scan_stale_cache(Some(&cache_dir));
        assert_eq!(scan_tie.stale_dirs, 0);
        assert_eq!(scan_tie.stale_files, 0);
        assert_eq!(scan_tie.stale_bytes, 0);
        let res_tie = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(res_tie.removed_files, 0);
        assert!(tie_dir.exists());
        assert!(cur_plain.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prune_old_cache_prunes_stale_dirs_and_unreferenced_blobs_and_fails_closed() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-prune-cache-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let shaders_dir = cache_dir.join("shaders");
        let pipes_dir = cache_dir.join("pipelines");
        let active_dir = pipes_dir.join(mock_win_scope('a', "0000000000000001", "plain"));
        let old_dir = pipes_dir.join(mock_win_scope('b', "0000000000000000", "plain"));
        let data_dir = base.join("data");

        fs::create_dir_all(&shaders_dir).unwrap();
        fs::create_dir_all(&active_dir).unwrap();
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        // Preserved non-blob files
        fs::write(shaders_dir.join("s.dxil"), vec![1u8; 50]).unwrap();
        fs::write(pipes_dir.join("created-shaders.bin"), b"cs").unwrap();
        fs::write(pipes_dir.join("created-pipelines.bin"), b"cp").unwrap();
        fs::write(pipes_dir.join("drawn-pipelines.txt"), b"dp").unwrap();
        fs::write(data_dir.join("save.dat"), b"save").unwrap();

        // 1. Fail-closed when manifest missing
        let stale_hex = format_hex_lower_16(&key_for_index(999));
        let active_hex0 = format_hex_lower_16(&key_for_index(0));
        write_sharded_blob(&active_dir, &active_hex0, &vec![2u8; 100]);
        write_sharded_blob(&old_dir, &stale_hex, &vec![3u8; 200]);
        let r0 = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(r0.removed_files, 0);
        assert_eq!(r0.freed_bytes, 0);
        assert!(old_dir.exists());

        // 2. Tiny manifest (10 entries, < 100): deletes stale other blobs* dir, keeps unreferenced in active dir
        let tiny_keys: Vec<[u8; 16]> = (0..10).map(key_for_index).collect();
        fs::write(
            pipes_dir.join("warm-manifest-v1.bin"),
            make_manifest_bytes(&tiny_keys, &[]),
        )
        .unwrap();
        let unref_hex = format_hex_lower_16(&key_for_index(500));
        let unref_empty_shard_hex = format_hex_lower_16(&key_for_index(0xEE00_0001));
        write_sharded_blob(&active_dir, &unref_hex, &vec![4u8; 77]);
        write_sharded_blob(&active_dir, &unref_empty_shard_hex, &vec![5u8; 33]);

        let scan_tiny = scan_stale_cache(Some(&cache_dir));
        assert_eq!(scan_tiny.stale_dirs, 1);
        assert_eq!(scan_tiny.stale_files, 1);
        assert_eq!(scan_tiny.stale_bytes, 200);

        let r_tiny = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(r_tiny.removed_files, 1);
        assert_eq!(r_tiny.freed_bytes, 200);
        assert!(!old_dir.exists());
        assert!(active_dir.join(&unref_hex[..2]).join(&unref_hex[2..]).is_file());

        // 3. Full manifest (>= 100 entries): prunes unreferenced sharded blobs and removes empty 2-hex subdirs
        let full_keys: Vec<[u8; 16]> = (0..120).map(key_for_index).collect();
        fs::write(
            pipes_dir.join("warm-manifest-v1.bin"),
            make_manifest_bytes(&full_keys, &[]),
        )
        .unwrap();
        // Recreate an old dir to verify both (a) and (b) together
        fs::create_dir_all(&old_dir).unwrap();
        write_sharded_blob(&old_dir, &stale_hex, &vec![6u8; 150]);

        let scan_full = scan_stale_cache(Some(&cache_dir));
        assert_eq!(scan_full.stale_dirs, 1);
        assert_eq!(scan_full.stale_files, 3);
        assert_eq!(scan_full.stale_bytes, 150 + 77 + 33);

        let info = collect_cache_info(Some(&cache_dir), None);
        assert_eq!(info.stale_files, 3);
        assert_eq!(info.stale_bytes, 150 + 77 + 33);

        let r_full = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(r_full.removed_files, 3);
        assert_eq!(r_full.freed_bytes, 150 + 77 + 33);
        assert!(!old_dir.exists());
        assert!(!active_dir.join(&unref_hex[..2]).join(&unref_hex[2..]).exists());
        assert!(!active_dir.join(&unref_empty_shard_hex[..2]).exists());

        // Active blob, manifest, shaders, discovery lists, and saves untouched
        assert!(active_dir.join(&active_hex0[..2]).join(&active_hex0[2..]).is_file());
        assert!(pipes_dir.join("warm-manifest-v1.bin").is_file());
        assert!(shaders_dir.join("s.dxil").is_file());
        assert_eq!(fs::read(pipes_dir.join("created-shaders.bin")).unwrap(), b"cs");
        assert_eq!(fs::read(pipes_dir.join("created-pipelines.bin")).unwrap(), b"cp");
        assert_eq!(fs::read(pipes_dir.join("drawn-pipelines.txt")).unwrap(), b"dp");
        assert_eq!(fs::read(data_dir.join("save.dat")).unwrap(), b"save");

        // 4. Fail-closed when no blobs* dir matches any manifest entry
        let unrelated_keys: Vec<[u8; 16]> = (1000..1120).map(key_for_index).collect();
        fs::write(
            pipes_dir.join("warm-manifest-v1.bin"),
            make_manifest_bytes(&unrelated_keys, &[]),
        )
        .unwrap();
        fs::create_dir_all(&old_dir).unwrap();
        write_sharded_blob(&old_dir, &stale_hex, &vec![7u8; 99]);
        let r_nomatch = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(r_nomatch.removed_files, 0);
        assert_eq!(r_nomatch.freed_bytes, 0);
        assert!(old_dir.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn warm_bad_is_scanned_and_pruned_safely_while_blobs_fail_closed() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-warm-bad-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let pipes_dir = cache_dir.join("pipelines");
        let old_dir = pipes_dir.join(mock_win_scope('b', "0000000000000000", "plain"));
        fs::create_dir_all(&old_dir).unwrap();

        let stale_hex = format_hex_lower_16(&key_for_index(999));
        write_sharded_blob(&old_dir, &stale_hex, &vec![3u8; 200]);

        let warm_bad = pipes_dir.join("warm-bad.txt");
        let warm_bad_bytes = b"deadbeef01234567 timeout\n";
        fs::write(&warm_bad, warm_bad_bytes).unwrap();

        // No manifest: scan reports ONLY warm-bad.txt; blobs remain fail-closed.
        let scan = scan_stale_cache(Some(&cache_dir));
        assert_eq!(scan.stale_dirs, 0);
        assert_eq!(scan.stale_files, 1);
        assert_eq!(scan.stale_bytes, warm_bad_bytes.len() as u64);

        // Post-warm variant keeps freshly-written warm-bad.txt intact.
        let keep_res = prune_old_cache_keep_quarantine(Some(&cache_dir), None).unwrap();
        assert_eq!(keep_res.removed_files, 0);
        assert_eq!(keep_res.freed_bytes, 0);
        assert!(warm_bad.is_file());
        assert!(old_dir.exists());

        // Manual prune_old_cache removes warm-bad.txt even with missing manifest,
        // while still failing closed on blobs*.
        let prune_res = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(prune_res.removed_files, 1);
        assert_eq!(prune_res.freed_bytes, warm_bad_bytes.len() as u64);
        assert!(!warm_bad.exists());
        assert!(old_dir.exists());

        // Second clear_warm_bad / None returns false cleanly.
        assert!(!clear_warm_bad(None, None));
        assert!(!clear_warm_bad(Some(&cache_dir), None));

        // Re-create warm-bad.txt and verify clear_warm_bad deletes it and returns true.
        fs::write(&warm_bad, b"cafebabe\n").unwrap();
        assert!(clear_warm_bad(Some(&cache_dir), None));
        assert!(!warm_bad.exists());

        // Non-file warm-bad.txt (directory) is safely skipped.
        fs::create_dir_all(&warm_bad).unwrap();
        assert_eq!(scan_stale_cache(Some(&cache_dir)).stale_files, 0);
        assert!(!clear_warm_bad(Some(&cache_dir), None));
        let dir_prune = prune_old_cache(Some(&cache_dir), None).unwrap();
        assert_eq!(dir_prune.removed_files, 0);
        assert!(warm_bad.is_dir());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_d3d12_sdk_version_handles_pe32_plus_export_forwarder_and_fallback() {
        // Minimal synthetic PE32+ exporting `D3D12SDKVersion = 620`
        let (pe, raw, va, size) = (0x80usize, 0x200usize, 0x1000u32, 0x100u32);
        let optional = pe + 24;
        let table = optional + 120;
        let at = |rva: u32| raw + (rva - va) as usize;
        let mut dll = vec![0u8; raw + size as usize];
        dll[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        dll[pe..pe + 4].copy_from_slice(b"PE\0\0");
        dll[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes());
        dll[pe + 20..pe + 22].copy_from_slice(&120u16.to_le_bytes());
        dll[optional..optional + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        dll[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
        dll[optional + 112..optional + 116].copy_from_slice(&va.to_le_bytes());
        dll[optional + 116..optional + 120].copy_from_slice(&0x28u32.to_le_bytes());
        dll[at(va + 20)..at(va + 24)].copy_from_slice(&1u32.to_le_bytes());
        dll[at(va + 24)..at(va + 28)].copy_from_slice(&1u32.to_le_bytes());
        dll[at(va + 28)..at(va + 32)].copy_from_slice(&(va + 0x28).to_le_bytes());
        dll[at(va + 32)..at(va + 36)].copy_from_slice(&(va + 0x2c).to_le_bytes());
        dll[at(va + 36)..at(va + 40)].copy_from_slice(&(va + 0x30).to_le_bytes());
        dll[at(va + 0x28)..at(va + 0x2c)].copy_from_slice(&(va + 0x42).to_le_bytes());
        dll[at(va + 0x2c)..at(va + 0x30)].copy_from_slice(&(va + 0x32).to_le_bytes());
        dll[at(va + 0x30)..at(va + 0x32)].copy_from_slice(&0u16.to_le_bytes());
        dll[at(va + 0x32)..at(va + 0x42)].copy_from_slice(b"D3D12SDKVersion\0");
        dll[at(va + 0x42)..at(va + 0x46)].copy_from_slice(&620u32.to_le_bytes());
        dll[table + 8..table + 12].copy_from_slice(&size.to_le_bytes());
        dll[table + 12..table + 16].copy_from_slice(&va.to_le_bytes());
        dll[table + 16..table + 20].copy_from_slice(&size.to_le_bytes());
        dll[table + 20..table + 24].copy_from_slice(&(raw as u32).to_le_bytes());

        assert_eq!(parse_d3d12_sdk_version(&dll), Some(620));

        // Forwarded export (pointing inside export directory) is rejected
        let mut forwarded = dll.clone();
        forwarded[at(va + 0x28)..at(va + 0x2c)].copy_from_slice(&(va + 4).to_le_bytes());
        assert_eq!(parse_d3d12_sdk_version(&forwarded), None);

        // Corrupt/non-PE falls back to VS_FIXEDFILEINFO when present
        let mut fixed = vec![0u8; 32];
        fixed.extend_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
        fixed.extend_from_slice(&0x0001_0000_u32.to_le_bytes());
        fixed.extend_from_slice(&((1u32 << 16) | 618u32).to_le_bytes());
        assert_eq!(parse_d3d12_sdk_version(&fixed), Some(618));

        // Garbage bytes -> None
        assert_eq!(parse_d3d12_sdk_version(b"MZ"), None);
    }

    fn build_fake_agility_dll(sdk_version: u32) -> Vec<u8> {
        let (pe, raw, va, size) = (0x80usize, 0x200usize, 0x1000u32, 0x100u32);
        let optional = pe + 24;
        let table = optional + 120;
        let at = |rva: u32| raw + (rva - va) as usize;
        let mut dll = vec![0u8; raw + size as usize];
        dll[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        dll[pe..pe + 4].copy_from_slice(b"PE\0\0");
        dll[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes());
        dll[pe + 20..pe + 22].copy_from_slice(&120u16.to_le_bytes());
        dll[optional..optional + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        dll[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
        dll[optional + 112..optional + 116].copy_from_slice(&va.to_le_bytes());
        dll[optional + 116..optional + 120].copy_from_slice(&0x28u32.to_le_bytes());
        dll[at(va + 20)..at(va + 24)].copy_from_slice(&1u32.to_le_bytes());
        dll[at(va + 24)..at(va + 28)].copy_from_slice(&1u32.to_le_bytes());
        dll[at(va + 28)..at(va + 32)].copy_from_slice(&(va + 0x28).to_le_bytes());
        dll[at(va + 32)..at(va + 36)].copy_from_slice(&(va + 0x2c).to_le_bytes());
        dll[at(va + 36)..at(va + 40)].copy_from_slice(&(va + 0x30).to_le_bytes());
        dll[at(va + 0x28)..at(va + 0x2c)].copy_from_slice(&(va + 0x42).to_le_bytes());
        dll[at(va + 0x2c)..at(va + 0x30)].copy_from_slice(&(va + 0x32).to_le_bytes());
        dll[at(va + 0x30)..at(va + 0x32)].copy_from_slice(&0u16.to_le_bytes());
        dll[at(va + 0x32)..at(va + 0x42)].copy_from_slice(b"D3D12SDKVersion\0");
        dll[at(va + 0x42)..at(va + 0x46)].copy_from_slice(&sdk_version.to_le_bytes());
        dll[table + 8..table + 12].copy_from_slice(&size.to_le_bytes());
        dll[table + 12..table + 16].copy_from_slice(&va.to_le_bytes());
        dll[table + 16..table + 20].copy_from_slice(&size.to_le_bytes());
        dll[table + 20..table + 24].copy_from_slice(&(raw as u32).to_le_bytes());
        dll
    }

    #[derive(Default)]
    struct MockD3d12ProbeBackend {
        sdk_cfg_res: (i32, Option<u32>),
        factory_res: (i32, Option<u32>),
        agility_dev_res: (i32, Option<u32>),
        inbox_dev_res: (i32, Option<u32>),
        agility_caps: Option<D3d12CapsSample>,
        inbox_caps: Option<D3d12CapsSample>,
        acquired_cfg: usize,
        released_cfg: usize,
        acquired_factory: usize,
        released_factory: usize,
        acquired_devices: usize,
        released_devices: usize,
        factory_calls: Vec<(u32, String)>,
        agility_luids: Vec<u64>,
        inbox_luids: Vec<u64>,
        call_order: Vec<&'static str>,
        queried_devices: usize,
    }

    impl MockD3d12ProbeBackend {
        fn assert_com_balanced(&self) {
            assert_eq!(
                self.acquired_cfg, self.released_cfg,
                "sdk_cfg COM acquire/release mismatch"
            );
            assert_eq!(
                self.acquired_factory, self.released_factory,
                "factory COM acquire/release mismatch"
            );
            assert_eq!(
                self.acquired_devices, self.released_devices,
                "device COM acquire/release mismatch"
            );
        }
    }

    impl D3d12ProbeBackend for MockD3d12ProbeBackend {
        type SdkConfig = u32;
        type Factory = u32;
        type Device = u32;

        fn get_sdk_configuration(&mut self) -> (i32, Option<Self::SdkConfig>) {
            self.call_order.push("get_sdk_configuration");
            if self.sdk_cfg_res.1.is_some() {
                self.acquired_cfg += 1;
            }
            self.sdk_cfg_res
        }

        fn create_device_factory(
            &mut self,
            _sdk_cfg: &Self::SdkConfig,
            sdk_version: u32,
            sdk_path: &std::ffi::CStr,
        ) -> (i32, Option<Self::Factory>) {
            self.call_order.push("create_device_factory");
            self.factory_calls
                .push((sdk_version, sdk_path.to_string_lossy().into_owned()));
            if self.factory_res.1.is_some() {
                self.acquired_factory += 1;
            }
            self.factory_res
        }

        fn factory_create_device(
            &mut self,
            _factory: &Self::Factory,
            adapter_luid: u64,
        ) -> (i32, Option<Self::Device>) {
            self.call_order.push("factory_create_device");
            self.agility_luids.push(adapter_luid);
            if self.agility_dev_res.1.is_some() {
                self.acquired_devices += 1;
            }
            self.agility_dev_res
        }

        fn inbox_create_device(&mut self, adapter_luid: u64) -> (i32, Option<Self::Device>) {
            self.call_order.push("inbox_create_device");
            self.inbox_luids.push(adapter_luid);
            if self.inbox_dev_res.1.is_some() {
                self.acquired_devices += 1;
            }
            self.inbox_dev_res
        }

        fn query_caps(&mut self, device: &Self::Device) -> D3d12CapsSample {
            self.queried_devices += 1;
            if *device == 100 {
                self.agility_caps.expect("agility_caps configured")
            } else {
                self.inbox_caps.expect("inbox_caps configured")
            }
        }

        fn release_device(&mut self, _device: Self::Device) {
            self.released_devices += 1;
        }

        fn release_factory(&mut self, _factory: Self::Factory) {
            self.released_factory += 1;
        }

        fn release_sdk_config(&mut self, _sdk_cfg: Self::SdkConfig) {
            self.released_cfg += 1;
        }
    }

    #[test]
    fn resolve_agility_dir_is_strictly_scoped_to_selected_runner() {
        let base = std::env::temp_dir().join(format!(
            "larp-doctor-agility-scope-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let runner_dir = base.join("runner");
        let runner_exe = runner_dir.join("larp.exe");
        fs::create_dir_all(&runner_dir).unwrap();
        fs::write(&runner_exe, b"MZ").unwrap();

        // None runner never falls back to launcher executable directory.
        assert_eq!(resolve_agility_dir(None), None);
        // Missing D3D12\ beside selected runner returns None even when nested bin\D3D12\ exists.
        let nested_d3d12 = runner_dir.join("bin").join("D3D12");
        fs::create_dir_all(&nested_d3d12).unwrap();
        fs::write(nested_d3d12.join("D3D12Core.dll"), b"MZ").unwrap();
        assert_eq!(resolve_agility_dir(Some(&runner_exe)), None);

        // Runner's own D3D12\D3D12Core.dll is accepted.
        let direct_d3d12 = runner_dir.join("D3D12");
        fs::create_dir_all(&direct_d3d12).unwrap();
        fs::write(direct_d3d12.join("D3D12Core.dll"), b"MZ").unwrap();
        assert_eq!(resolve_agility_dir(Some(&runner_exe)), Some(direct_d3d12));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn encode_agility_sdk_path_validates_strict_ascii_lpcstr() {
        let ok = encode_agility_sdk_path(Path::new(r"\\?\D:\Runners\bin\D3D12")).unwrap();
        assert_eq!(ok.to_str().unwrap(), r"D:\Runners\bin\D3D12\");
        let unc = encode_agility_sdk_path(Path::new(r"\\?\UNC\server\share\D3D12\")).unwrap();
        assert_eq!(unc.to_str().unwrap(), r"\\server\share\D3D12\");
        assert!(encode_agility_sdk_path(Path::new("")).is_none());
        assert!(encode_agility_sdk_path(Path::new(r"\\?\")).is_none());
        assert!(encode_agility_sdk_path(Path::new("C:\\Spiele\\M\u{00fc}nchen\\D3D12")).is_none());
        assert!(encode_agility_sdk_path(Path::new("C:\\bad\\\u{FFFD}\\D3D12")).is_none());
        assert!(encode_agility_sdk_path(Path::new("C:\\bad\0path\\D3D12")).is_none());
        #[cfg(windows)]
        {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            let invalid_utf16 = OsString::from_wide(&[b'C' as u16, b':' as u16, b'\\' as u16, 0xD800]);
            assert!(encode_agility_sdk_path(Path::new(&invalid_utf16)).is_none());
        }
    }

    #[test]
    fn probe_d3d12_caps_agility_first_fallbacks_luid_and_com_balance() {
        const LUID: u64 = 0x0000_0001_0000_ABCD;
        let base = std::env::temp_dir().join(format!(
            "larp-doctor-agility-probe-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let stage620 = base.join("stage620").join("D3D12");
        let stage618 = base.join("stage618").join("D3D12");
        let corrupt = base.join("corrupt").join("D3D12");
        let non_ascii = base.join("M\u{00fc}nchen").join("D3D12");
        for dir in [&stage620, &stage618, &corrupt, &non_ascii] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(stage620.join("D3D12Core.dll"), build_fake_agility_dll(620)).unwrap();
        fs::write(stage618.join("D3D12Core.dll"), build_fake_agility_dll(618)).unwrap();
        fs::write(corrupt.join("D3D12Core.dll"), b"MZ-not-a-valid-agility-dll").unwrap();
        fs::write(non_ascii.join("D3D12Core.dll"), build_fake_agility_dll(620)).unwrap();

        let agility_ok = D3d12CapsSample {
            arch_hr: 0,
            opt_hr: 0,
            uma: false,
            gpu_upload_heap_supported: true,
        };
        let inbox_disabled = D3d12CapsSample {
            arch_hr: 0,
            opt_hr: 0,
            uma: true,
            gpu_upload_heap_supported: false,
        };

        // 1. Valid staged Agility 620 runs FIRST; inbox is never called.
        let mut b = MockD3d12ProbeBackend {
            sdk_cfg_res: (0, Some(1)),
            factory_res: (0, Some(2)),
            agility_dev_res: (0, Some(100)),
            inbox_dev_res: (0, Some(200)),
            agility_caps: Some(agility_ok),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out = probe_d3d12_caps_with_backend(&mut b, LUID, Some(&stage620));
        assert_eq!(out.rebar_status, "Enabled");
        assert!(!out.is_uma);
        assert_eq!(out.options_runtime, D3d12ProbeRuntime::Agility);
        assert_eq!(out.arch_runtime, D3d12ProbeRuntime::Agility);
        assert_eq!(out.sdk_version, Some(620));
        assert_eq!(b.agility_luids, vec![LUID]);
        assert!(b.inbox_luids.is_empty());
        assert_eq!(b.factory_calls.len(), 1);
        assert_eq!(b.factory_calls[0].0, 620);
        assert!(b.factory_calls[0].1.ends_with('\\'));
        assert_eq!(
            b.call_order,
            vec!["get_sdk_configuration", "create_device_factory", "factory_create_device"]
        );
        b.assert_com_balanced();
        assert!(
            rebar_check_with_runtime(&out.rebar_status, GpuVendor::Intel, &out)
                .detail
                .contains("runtime: agility SDK 620")
        );

        // 2. Staged 618 passes 618, never mismatched 620.
        let mut b618 = MockD3d12ProbeBackend {
            sdk_cfg_res: (0, Some(1)),
            factory_res: (0, Some(2)),
            agility_dev_res: (0, Some(100)),
            agility_caps: Some(agility_ok),
            ..Default::default()
        };
        let out618 = probe_d3d12_caps_with_backend(&mut b618, LUID, Some(&stage618));
        assert_eq!(out618.sdk_version, Some(618));
        assert_eq!(b618.factory_calls[0].0, 618);
        b618.assert_com_balanced();

        // 3. Missing stage falls back directly to inbox with exact LUID.
        let mut b_missing = MockD3d12ProbeBackend {
            inbox_dev_res: (0, Some(200)),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out_missing = probe_d3d12_caps_with_backend(&mut b_missing, LUID, None);
        assert_eq!(out_missing.rebar_status, "Disabled");
        assert!(out_missing.is_uma);
        assert_eq!(out_missing.options_runtime, D3d12ProbeRuntime::Inbox);
        assert_eq!(out_missing.arch_runtime, D3d12ProbeRuntime::Inbox);
        assert_eq!(out_missing.sdk_version, None);
        assert_eq!(b_missing.inbox_luids, vec![LUID]);
        assert_eq!(b_missing.call_order, vec!["inbox_create_device"]);
        b_missing.assert_com_balanced();

        // 4. Corrupt D3D12Core.dll skips Agility factory and falls back to inbox.
        let mut b_corrupt = MockD3d12ProbeBackend {
            inbox_dev_res: (0, Some(200)),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out_corrupt = probe_d3d12_caps_with_backend(&mut b_corrupt, LUID, Some(&corrupt));
        assert_eq!(out_corrupt.options_runtime, D3d12ProbeRuntime::Inbox);
        assert_eq!(b_corrupt.call_order, vec!["inbox_create_device"]);
        b_corrupt.assert_com_balanced();

        // 5. Non-ASCII path skips Agility factory (no lossy LPCSTR) and falls back to inbox.
        let mut b_non_ascii = MockD3d12ProbeBackend {
            inbox_dev_res: (0, Some(200)),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out_non_ascii = probe_d3d12_caps_with_backend(&mut b_non_ascii, LUID, Some(&non_ascii));
        assert_eq!(out_non_ascii.options_runtime, D3d12ProbeRuntime::Inbox);
        assert!(b_non_ascii.factory_calls.is_empty());
        assert_eq!(b_non_ascii.call_order, vec!["inbox_create_device"]);
        b_non_ascii.assert_com_balanced();

        // 6. Factory error (with non-null factory handle) releases factory + sdk_cfg and falls back.
        let mut b_fac_err = MockD3d12ProbeBackend {
            sdk_cfg_res: (0, Some(1)),
            factory_res: (-2005008381, Some(2)),
            inbox_dev_res: (0, Some(200)),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out_fac_err = probe_d3d12_caps_with_backend(&mut b_fac_err, LUID, Some(&stage620));
        assert_eq!(out_fac_err.options_runtime, D3d12ProbeRuntime::Inbox);
        assert_eq!(b_fac_err.acquired_factory, 1);
        assert_eq!(b_fac_err.released_factory, 1);
        assert_eq!(b_fac_err.acquired_cfg, 1);
        assert_eq!(b_fac_err.released_cfg, 1);
        b_fac_err.assert_com_balanced();

        // 7. Null device return from Agility factory (hr == 0, device == None) skips query and falls back.
        let mut b_null_dev = MockD3d12ProbeBackend {
            sdk_cfg_res: (0, Some(1)),
            factory_res: (0, Some(2)),
            agility_dev_res: (0, None),
            inbox_dev_res: (0, Some(200)),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out_null_dev = probe_d3d12_caps_with_backend(&mut b_null_dev, LUID, Some(&stage620));
        assert_eq!(out_null_dev.options_runtime, D3d12ProbeRuntime::Inbox);
        assert_eq!(b_null_dev.queried_devices, 1);
        assert_eq!(b_null_dev.agility_luids, vec![LUID]);
        assert_eq!(b_null_dev.inbox_luids, vec![LUID]);
        b_null_dev.assert_com_balanced();

        // 8. Error HRESULT with non-null Agility device releases all 3 COM handles without querying.
        let mut b_dev_err = MockD3d12ProbeBackend {
            sdk_cfg_res: (0, Some(1)),
            factory_res: (0, Some(2)),
            agility_dev_res: (-1, Some(100)),
            inbox_dev_res: (0, Some(200)),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out_dev_err = probe_d3d12_caps_with_backend(&mut b_dev_err, LUID, Some(&stage620));
        assert_eq!(out_dev_err.options_runtime, D3d12ProbeRuntime::Inbox);
        assert_eq!(b_dev_err.queried_devices, 1);
        assert_eq!(b_dev_err.acquired_devices, 2);
        assert_eq!(b_dev_err.released_devices, 2);
        b_dev_err.assert_com_balanced();

        // 9. Both Agility and inbox fail -> Unknown / none, non-disqualifying message, COM balanced.
        let mut b_both_fail = MockD3d12ProbeBackend {
            sdk_cfg_res: (-1, Some(1)),
            inbox_dev_res: (-1, Some(200)),
            ..Default::default()
        };
        let out_both_fail = probe_d3d12_caps_with_backend(&mut b_both_fail, LUID, Some(&stage620));
        assert_eq!(out_both_fail.rebar_status, "Unknown");
        assert!(!out_both_fail.is_uma);
        assert_eq!(out_both_fail.options_runtime, D3d12ProbeRuntime::None);
        assert_eq!(out_both_fail.arch_runtime, D3d12ProbeRuntime::None);
        assert_eq!(b_both_fail.queried_devices, 0);
        b_both_fail.assert_com_balanced();
        let chk = rebar_check_with_runtime(&out_both_fail.rebar_status, GpuVendor::Intel, &out_both_fail);
        assert!(chk.detail.contains("runtime: none"));
        assert!(chk.detail.contains("does not disqualify a runner-staged Agility run"));

        // 10. Partial Agility OPTIONS16 is never overwritten by inbox fallback supplying ARCHITECTURE1.
        let mut b_partial = MockD3d12ProbeBackend {
            sdk_cfg_res: (0, Some(1)),
            factory_res: (0, Some(2)),
            agility_dev_res: (0, Some(100)),
            inbox_dev_res: (0, Some(200)),
            agility_caps: Some(D3d12CapsSample {
                arch_hr: -1,
                opt_hr: 0,
                uma: false,
                gpu_upload_heap_supported: true,
            }),
            inbox_caps: Some(inbox_disabled),
            ..Default::default()
        };
        let out_partial = probe_d3d12_caps_with_backend(&mut b_partial, LUID, Some(&stage620));
        assert_eq!(out_partial.rebar_status, "Enabled");
        assert!(out_partial.is_uma);
        assert_eq!(out_partial.options_runtime, D3d12ProbeRuntime::Agility);
        assert_eq!(out_partial.arch_runtime, D3d12ProbeRuntime::Inbox);
        assert_eq!(out_partial.sdk_version, Some(620));
        assert!(
            rebar_check_with_runtime(&out_partial.rebar_status, GpuVendor::Intel, &out_partial)
                .detail
                .contains("runtime: agility SDK 620 (options), inbox (architecture)")
        );
        b_partial.assert_com_balanced();

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn detect_hardware_probes_live_rebar_status() {
        let hw = detect_hardware();
        println!(
            "live detect_hardware: gpu={:?} vendor={:?} rebar_status={}",
            hw.gpu_name, hw.vendor, hw.rebar_status
        );
        assert_ne!(hw.rebar_status, "unknown");
        assert!(
            matches!(hw.rebar_status.as_str(), "Enabled" | "Disabled" | "Unknown"),
            "unexpected rebar_status: {}",
            hw.rebar_status
        );
        #[cfg(windows)]
        if hw.gpu_name.is_some() {
            assert!(
                matches!(hw.rebar_status.as_str(), "Enabled" | "Disabled"),
                "expected live D3D12 OPTIONS16 probe to resolve Enabled/Disabled on hardware GPU, got: {}",
                hw.rebar_status
            );
        }
    }

    #[test]
    fn build_tester_report_redacts_user_paths_and_includes_key_sections() {
        let base = std::env::temp_dir().join(format!(
            "larp-launcher-report-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let fake_larp = base.join("larp.exe");
        fs::write(&fake_larp, vec![0u8; 4096]).unwrap();

        let doctor = DoctorReport {
            hardware: HardwareInfo {
                gpu_name: Some("Intel(R) Arc(TM) B580 Graphics".into()),
                vendor: GpuVendor::Intel,
                vendor_id: 0x8086,
                device_id: 0xE20B,
                vram_mb: 12288,
                is_uma: false,
                local_budget_mb: 11500,
                driver_version: "32.0.101.9175".into(),
                rebar_status: "Enabled".into(),
                logical_cores: 16,
                total_ram_mb: 32768,
                commit_limit_mb: 49152,
                os_version: "Windows 11 24H2".into(),
            },
            dev_mode_enabled: Some(true),
            power_plan_name: "Balanced".into(),
            power_plan_guid: None,
            proxy_dlls_found: vec![],
            checks: vec![
                DoctorCheck {
                    id: "dev_mode".into(),
                    title: "Windows Developer Mode".into(),
                    severity: DoctorSeverity::Ok,
                    detail: "Enabled (checked C:\\Users\\AliceSecret\\AppData\\Local\\larp)".into(),
                    action: None,
                },
                DoctorCheck {
                    id: "rebar".into(),
                    title: "Resizable BAR".into(),
                    severity: DoctorSeverity::Warn,
                    detail: "Check D:/Users/BobPrivate/docs for details".into(),
                    action: None,
                },
            ],
            legacy_settings_issues: Vec::new(),
        };

        let mut settings = crate::settings_io::AllSettingsSnapshot::default();
        settings.menu.insert("console".into(), "series-s".into());
        settings.menu.insert("display_mode".into(), "borderless".into());
        settings.menu.insert("perf_overlay".into(), "1".into());
        settings.settings.insert("resolution".into(), "2560x1440".into());
        settings.settings.insert("upscaler".into(), "xess".into());
        settings.settings.insert("upscaler_mode".into(), "balanced".into());
        settings.settings.insert("frame_generator".into(), "xess".into());
        settings.settings.insert("frame_generation".into(), "2x".into());
        settings.settings.insert("texture_detail".into(), "full".into());

        let launch = crate::state::LaunchPrefs {
            skip_to_iis: true,
            ..Default::default()
        };
        let telemetry = crate::state::SessionTelemetry {
            launches: 3,
            total_play_secs: 615,
            last_played_epoch: Some(1_700_000_000),
            last_exit_code: Some(0),
            last_error: None,
            last_session_fps: Some(72.4),
        };
        let cache = CacheInfo {
            cache: Some(CacheDirStats {
                path: r"C:\Users\AliceSecret\AppData\Local\larp\cache".into(),
                exists: true,
                total_bytes: 5 * 1024 * 1024,
                file_count: 12,
            }),
            pipeline_cache: Some(CacheDirStats {
                path: r"C:\Users\AliceSecret\AppData\Local\larp\cache\pipelines".into(),
                exists: true,
                total_bytes: 2 * 1024 * 1024,
                file_count: 4,
            }),
            total_bytes: 5 * 1024 * 1024,
            stale_files: 0,
            stale_bytes: 0,
        };

        let md = build_tester_report(&TesterReportInput {
            app_version: "0.5.0",
            larp_exe: Some(&fake_larp),
            doctor: &doctor,
            settings: &settings,
            launch: &launch,
            telemetry: &telemetry,
            cache: &cache,
            xess_sr_installed: true,
            xess_fg_installed: true,
        });

        assert!(md.contains("Intel(R) Arc(TM) B580 Graphics"));
        assert!(md.contains("32.0.101.9175"));
        assert!(md.contains("`series-s`"));
        assert!(md.contains("`borderless`"));
        assert!(md.contains("`2560x1440`"));
        assert!(md.contains("`xess` (`balanced`)"));
        assert!(md.contains("`72.4 FPS`"));
        assert!(md.contains("**[Pass] Windows Developer Mode:**"));
        assert!(md.contains("**[Warn] Resizable BAR:**"));
        assert!(!md.contains("AliceSecret"));
        assert!(!md.contains("BobPrivate"));
        assert!(md.contains("<REDACTED>"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn d3d12_agility_check_reports_ok_when_present_and_problem_when_missing() {
        let missing_cfg = d3d12_agility_check(None);
        assert_eq!(missing_cfg.id, "d3d12_agility");
        assert_eq!(missing_cfg.severity, DoctorSeverity::Problem);
        assert!(missing_cfg.detail.contains("0x887E0003"));

        let base = std::env::temp_dir().join(format!(
            "larp-doctor-d3d12-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let bin_dir = base.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_exe = bin_dir.join("larp.exe");
        fs::write(&fake_exe, b"MZ").unwrap();

        let fail = d3d12_agility_check(Some(&fake_exe.to_string_lossy()));
        assert_eq!(fail.severity, DoctorSeverity::Problem);
        assert!(fail.detail.contains("0x887E0003"));
        assert!(fail.detail.contains("D3D12 Debug Layer"));

        let d3d12_dir = bin_dir.join("D3D12");
        fs::create_dir_all(&d3d12_dir).unwrap();
        fs::write(d3d12_dir.join("D3D12Core.dll"), b"dll").unwrap();
        let pass_core_only = d3d12_agility_check(Some(&fake_exe.to_string_lossy()));
        assert_eq!(pass_core_only.severity, DoctorSeverity::Ok);

        fs::write(d3d12_dir.join("d3d12SDKLayers.dll"), b"dll").unwrap();
        let pass_both = d3d12_agility_check(Some(&fake_exe.to_string_lossy()));
        assert_eq!(pass_both.severity, DoctorSeverity::Ok);
        assert!(pass_both.detail.contains("d3d12SDKLayers.dll"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn nv_profile_needs_elevation_detects_exit_1_nvapi_privilege_refusal() {
        // Exact NvAPI -137 administrator prompt refusal (exits with code 1 from anyhow)
        assert!(nv_profile_needs_elevation(
            Some(1),
            "Error: NvAPI_DRS_SetSetting: the driver refused the change (-137): run this from an administrator prompt (right-click Terminal or PowerShell, Run as administrator)\n"
        ));
        // Case-insensitive privilege keywords and ANSI-colored stderr
        assert!(nv_profile_needs_elevation(
            Some(1),
            "\x1b[31mERROR\x1b[0m: NvAPI returned INVALID_USER_PRIVILEGE"
        ));
        assert!(nv_profile_needs_elevation(
            Some(1),
            "Run this from an Administrator prompt"
        ));
        assert!(nv_profile_needs_elevation(
            Some(1),
            "Insufficient user privilege for DRS session"
        ));
        // Legacy exit code 2 still triggers elevation even with empty stderr
        assert!(nv_profile_needs_elevation(Some(2), ""));
        // Non-privilege exit 1 failures must NOT trigger UAC elevation
        assert!(!nv_profile_needs_elevation(
            Some(1),
            "Error: nvapi64.dll is not on this PC: no NVIDIA driver, nothing to do\n"
        ));
        assert!(!nv_profile_needs_elevation(
            Some(1),
            "Error: NvAPI_Initialize failed (-2): no NVIDIA card in use?\n"
        ));
        assert!(!nv_profile_needs_elevation(Some(1), ""));
        assert!(!nv_profile_needs_elevation(Some(0), "administrator"));
    }

    #[test]
    fn nv_profile_args_include_game_exe_when_present() {
        assert_eq!(
            build_nv_profile_args(2048, None),
            vec!["nv-profile", "--mb", "2048"]
        );
        assert_eq!(
            build_nv_profile_elevated_params(2048, None),
            "nv-profile --mb 2048"
        );

        let game_path = Path::new(r"D:\Games\Title\Game\game_scarlett_master.exe");
        assert_eq!(
            build_nv_profile_args(2048, Some(game_path)),
            vec![
                "nv-profile",
                "--mb",
                "2048",
                "--exe",
                "game_scarlett_master.exe"
            ]
        );
        assert_eq!(
            build_nv_profile_elevated_params(2048, Some(game_path)),
            "nv-profile --mb 2048 --exe \"game_scarlett_master.exe\""
        );

        let spaced_path = Path::new(r"D:\Games\My Game\My Title.exe");
        assert_eq!(
            build_nv_profile_args(1024, Some(spaced_path)),
            vec!["nv-profile", "--mb", "1024", "--exe", "My Title.exe"]
        );
        assert_eq!(
            build_nv_profile_elevated_params(1024, Some(spaced_path)),
            "nv-profile --mb 1024 --exe \"My Title.exe\""
        );

        // Non-.exe path is ignored
        let non_exe = Path::new(r"D:\Games\Title\Game\MicrosoftGame.config");
        assert_eq!(
            build_nv_profile_args(1024, Some(non_exe)),
            vec!["nv-profile", "--mb", "1024"]
        );
        assert_eq!(
            build_nv_profile_elevated_params(1024, Some(non_exe)),
            "nv-profile --mb 1024"
        );

        // Non-privilege stderr detail extraction strips ANSI and returns trimmed final line
        assert_eq!(
            relevant_stderr_line(
                "\x1b[2m2026-12-15T00:00:00Z\x1b[0m \x1b[31mERROR\x1b[0m: nvapi64.dll missing\n\n"
            ),
            Some("2026-12-15T00:00:00Z ERROR: nvapi64.dll missing".to_owned())
        );
    }

    #[test]
    fn tester_report_uses_current_launcher_version_without_v03() {
        let input = TesterReportInput {
            app_version: "0.5.0",
            larp_exe: None,
            doctor: &DoctorReport {
                hardware: HardwareInfo {
                    gpu_name: Some("Mock GPU".to_owned()),
                    vendor: GpuVendor::Intel,
                    vendor_id: 0x8086,
                    device_id: 0xE20B,
                    vram_mb: 12288,
                    is_uma: false,
                    local_budget_mb: 0,
                    driver_version: "32.0.101.9175".to_owned(),
                    rebar_status: "Enabled".to_owned(),
                    logical_cores: 16,
                    total_ram_mb: 32768,
                    commit_limit_mb: 65536,
                    os_version: "Windows 11".to_owned(),
                },
                dev_mode_enabled: Some(true),
                power_plan_name: "Balanced".to_owned(),
                power_plan_guid: None,
                proxy_dlls_found: Vec::new(),
                checks: Vec::new(),
                legacy_settings_issues: Vec::new(),
            },
            settings: &crate::settings_io::AllSettingsSnapshot::default(),
            launch: &crate::state::LaunchPrefs::default(),
            telemetry: &crate::state::SessionTelemetry::default(),
            cache: &CacheInfo {
                cache: None,
                pipeline_cache: None,
                total_bytes: 0,
                stale_files: 0,
                stale_bytes: 0,
            },
            xess_sr_installed: false,
            xess_fg_installed: false,
        };
        let report = build_tester_report(&input);
        assert!(report.contains("- **Launcher:** Battlemage Unified (`v0.5.0`)"));
        assert!(!report.contains("Battlemage Unified v0.3"));
    }

    #[test]
    fn diagnose_crash_logs_covers_known_cause_oom_dxgi_stream_utf16_and_clean_exit() {
        // Clean exit with no fatal lines -> None
        assert_eq!(diagnose_crash_logs("INFO running fine\nframe=120\n", "", Some(0)), None);
        assert_eq!(diagnose_crash_logs("INFO running fine\n", "", None), None);

        // 1. Explicit known cause + what helps (missing ttdb_graphics.ttpf)
        let play_kc = "ERROR known cause: missing ttdb_graphics.ttpf in game folder\n\
                       ERROR what helps: Verify your game dump includes ttdb_graphics.ttpf and relaunch.\n";
        let d_kc = diagnose_crash_logs(play_kc, "", Some(1)).expect("known cause diagnosed");
        assert_eq!(d_kc.kind, "known_cause");
        assert!(d_kc.cause.contains("ttdb_graphics.ttpf"));
        assert!(d_kc.fix.contains("Verify your game dump"));

        // 2. Out of memory (0x8007000E)
        let d_oom = diagnose_crash_logs("ERROR CreateCommittedResource failed: 0x8007000E\n", "", Some(1))
            .expect("OOM diagnosed");
        assert_eq!(d_oom.kind, "out_of_memory");
        assert_eq!(d_oom.cause, "A memory allocation failed (0x8007000E)");
        assert!(d_oom.actions.contains(&"open_doctor".to_owned()));

        // 3. DXGI device hung (0x887A0006) with DRED off and DRED on
        let d_hang = diagnose_crash_logs("ERROR device removed: 0x887A0006 DXGI_ERROR_DEVICE_HUNG\n", "", Some(1))
            .expect("device hung diagnosed");
        assert_eq!(d_hang.kind, "device_removed");
        assert!(d_hang.title.contains("0x887A0006"));
        assert!(!d_hang.dred_enabled);
        assert!(d_hang.cause.contains("DRED was off"));
        assert_eq!(
            d_hang.actions,
            vec!["launch_dred_only", "launch_dred", "save_zip"]
        );

        let d_hang_dred = diagnose_crash_logs(
            "INFO LARP_D3D12_DRED=1\nERROR 0x887A0006\n",
            "",
            Some(1),
        )
        .expect("dred hang diagnosed");
        assert!(d_hang_dred.dred_enabled);
        assert!(d_hang_dred.cause.contains("enabled"));

        // 4. High streaming refusals (>= 100,000)
        let d_stream = diagnose_crash_logs(
            "WARN streamed memory: 2,470,000 refused in last minute\n",
            "",
            Some(1),
        )
        .expect("stream budget diagnosed");
        assert_eq!(d_stream.kind, "stream_budget");
        assert!(d_stream.fix.contains("2560") && !d_stream.fix.contains("Auto"));
        assert!(d_stream.actions.contains(&"open_graphics_stream".to_owned()));

        // Low streaming refusals (< 100,000) fall back to generic non-zero crash
        let d_low_stream = diagnose_crash_logs(
            "WARN streamed memory: 120 refused in last minute\n",
            "",
            Some(2),
        )
        .expect("generic crash diagnosed");
        assert_eq!(d_low_stream.kind, "generic_crash");

        // 5. UTF-16 LE BOM decoding
        let text = "ERROR host GPU failure: 0x887A0005\r\n";
        let mut utf16 = vec![0xFFu8, 0xFE];
        for unit in text.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let decoded = decode_log_bytes(&utf16);
        let d_u16 = diagnose_crash_logs(&decoded, "", None).expect("utf16 fatal line diagnosed");
        assert_eq!(d_u16.kind, "device_removed");
        assert!(d_u16.title.contains("0x887A0005"));
    }

    #[test]
    fn diagnose_crash_logs_prefers_play_log_over_stale_crashes_and_surfaces_dred_shader() {
        let play_log = "INFO LARP_D3D12_DRED=1\n\
                        ERROR host GPU failure: 0x887A0006 DXGI_ERROR_DEVICE_HUNG; a list stopped at command 12 of 40 (op 5 ExecuteIndirect); command 12 (op 5 ExecuteIndirect, the first not finished): indirect [compute 6f225b641c5b0708]; command 13 (op 6 Dispatch): dispatch [compute aabbccdd11223344]\n";
        let stale_crashes = "unix time 1700000001, process 100\n\
                             known cause: stale crash at +0x2279daa\n\
                             what helps: old workaround\n";

        let diag = diagnose_crash_logs(play_log, stale_crashes, Some(1)).expect("diagnosis");
        assert_eq!(diag.kind, "device_removed");
        assert!(diag.title.contains("0x887A0006"), "title: {}", diag.title);
        assert!(
            diag.cause.contains("indirect [compute 6f225b641c5b0708]"),
            "cause should surface hanging DRED shader: {}",
            diag.cause
        );
        assert!(!diag.cause.contains("+0x2279daa"), "stale crash shadowed play.log");
        assert!(diag.dred_enabled);
    }

    #[test]
    fn diagnose_crash_logs_fallback_reads_only_latest_unix_time_block() {
        let clean_play = "INFO startup ok\nINFO shutting down\n";
        let crashes = "unix time 1700000001, process 100\n\
                       known cause: stale crash at +0x2279daa\n\
                       what helps: ignore me\n\
                       unix time 1700000999, process 200\n\
                       ERROR unhandled exception 0xC0000005\n";

        let diag = diagnose_crash_logs(clean_play, crashes, Some(1)).expect("fallback diagnosis");
        assert_eq!(diag.kind, "access_violation_or_pso");
        assert!(
            diag.cause.contains("0xC0000005"),
            "expected access violation plain-English explanation, got: {}",
            diag.cause
        );
        assert!(
            !diag.cause.contains("+0x2279daa"),
            "earlier unix time block leaked into diagnosis: {}",
            diag.cause
        );

        let crashes_with_dxgi = "unix time 1700000001, process 100\n\
                                 known cause: stale crash at +0x2279daa\n\
                                 unix time 1700001000, process 201\n\
                                 ERROR 0x887A0006; command 4 (op 5 ExecuteIndirect, the first not finished): indirect [compute 6f225b641c5b0708]\n";
        let d2 = diagnose_crash_logs(clean_play, crashes_with_dxgi, Some(1)).expect("dxgi fallback");
        assert_eq!(d2.kind, "device_removed");
        assert!(d2.dred_enabled);
        assert!(d2.cause.contains("indirect [compute 6f225b641c5b0708]"));
    }

    #[test]
    fn has_dred_markers_ignores_off_hint_and_detects_real_breadcrumbs() {
        let hint_only = [
            "no breadcrumbs: device-removed data is off (LARP_D3D12_DRED=1 turns it on for hangs)",
        ];
        assert!(!has_dred_markers(&hint_only));

        let d_off = diagnose_crash_logs(
            "INFO no breadcrumbs: device-removed data is off (LARP_D3D12_DRED=1 turns it on for hangs)\n\
             ERROR host GPU failure: 0x887A0006 DXGI_ERROR_DEVICE_HUNG\n",
            "",
            Some(1),
        )
        .expect("hang diagnosed");
        assert_eq!(d_off.kind, "device_removed");
        assert!(!d_off.dred_enabled, "hint line must not set dred_enabled");

        let real_breadcrumbs = [
            "ERROR DRED breadcrumbs: op 12 DrawInstanced; the first not finished",
        ];
        assert!(has_dred_markers(&real_breadcrumbs));

        let d_on = diagnose_crash_logs(
            "ERROR 0x887A0006; DRED breadcrumbs captured 4 commands\n",
            "",
            Some(1),
        )
        .expect("dred hang diagnosed");
        assert!(d_on.dred_enabled);
    }

    #[test]
    fn dxgi_priority_prefers_hung_over_removed_and_extracts_crash_facts() {
        let log = "larp build dev (test), commit da5bd2e\n\
                   DEBUG video memory as the system counts it, before crash: the card's own: budget 10956 MB, in use 9318 MB, 1638 MB could still be reserved, 0 MB reserved\n\
                   ERROR host GPU failure: no upload buffer left for frame\n\
                   ERROR host GPU device removed after 4 submissions sent ahead of 12 lists; 0x887A0005 DXGI_ERROR_DEVICE_REMOVED; 0x887A0006 DXGI_ERROR_DEVICE_HUNG\n\
                   ERROR device removal: the submitting thread was waiting for the card to run a submission, of 12 lists, for 2010.0 ms; pipelines: no creation running\n";
        let d = diagnose_crash_logs(log, "", Some(1)).expect("diagnosis");
        assert_eq!(d.reason_code.as_deref(), Some("0x887A0006"));
        assert_eq!(d.title, "GPU Hang (0x887A0006)");
        assert_eq!(d.build_commit.as_deref(), Some("da5bd2e"));
        assert_eq!(d.vram_summary.as_deref(), Some("9.1 / 10.7 GB"));
        assert_eq!(d.in_flight_summary.as_deref(), Some("4 submits, 0 PSOs"));
        assert_eq!(d.hanging_shader, None);
        assert!(!d.dred_enabled);
        assert_eq!(
            d.actions,
            vec!["launch_dred_only", "launch_dred", "save_zip"]
        );

        // 0x887A0007 beats 0x887A0005 when both appear
        let reset_log = "ERROR 0x887A0005; 0x887A0007 DXGI_ERROR_DEVICE_RESET\n";
        let d_reset = diagnose_crash_logs(reset_log, "", Some(1)).expect("reset diagnosis");
        assert_eq!(d_reset.reason_code.as_deref(), Some("0x887A0007"));
        assert_eq!(d_reset.title, "GPU Reset (0x887A0007)");

        // High VRAM (>= 95%) produces VRAM-aware fix guidance
        let high_vram_log = "DEBUG video memory as the system counts it, late: the card's own: budget 10240 MB, in use 9900 MB, 340 MB could still be reserved, 0 MB reserved\n\
                             ERROR 0x887A0006 DXGI_ERROR_DEVICE_HUNG\n";
        let d_vram = diagnose_crash_logs(high_vram_log, "", Some(1)).expect("high vram hang");
        assert!(d_vram.fix.contains("VRAM") && d_vram.fix.contains("Hair"), "fix: {}", d_vram.fix);
        assert!(d_vram.fix.contains("DRED (Fast)"), "fix: {}", d_vram.fix);

        // DRED shader named -> tells user to share Crash ZIP with that shader
        let dred_log = "INFO LARP_D3D12_DRED=1\n\
                        ERROR host GPU device removed after 2 submissions; 0x887A0006; command 4 (op 5 ExecuteIndirect, the first not finished): indirect [compute 6f225b641c5b0708]\n";
        let d_dred = diagnose_crash_logs(dred_log, "", Some(1)).expect("dred hang");
        assert_eq!(d_dred.hanging_shader.as_deref(), Some("indirect [compute 6f225b641c5b0708]"));
        assert!(d_dred.fix.contains("indirect [compute 6f225b641c5b0708]"), "fix: {}", d_dred.fix);
    }

    #[test]
    fn diagnose_crash_logs_classifies_vram_upscaler_missing_files_and_av_pso() {
        let d_vram = diagnose_crash_logs(
            "ERROR host GPU failure: no upload buffer left for frame\n",
            "",
            Some(1),
        )
        .expect("vram diagnosed");
        assert_eq!(d_vram.kind, "vram_exhausted");
        assert_eq!(d_vram.title, "GPU Ran Out of Video Memory (VRAM)");
        assert!(d_vram.fix.contains("Series S"));

        let d_vram2 = diagnose_crash_logs(
            "WARN moved memory of the layer's off the card\n",
            "",
            None,
        )
        .expect("vram moved off card diagnosed");
        assert_eq!(d_vram2.kind, "vram_exhausted");

        let d_xess = diagnose_crash_logs(
            "ERROR xessD3D12Execute failed with status -4\n",
            "",
            Some(1),
        )
        .expect("xess diagnosed");
        assert_eq!(d_xess.kind, "upscaler_error");
        assert_eq!(d_xess.title, "Upscaler / Frame Generation Error");
        assert!(d_xess.fix.contains("bin\\xess\\"));

        let d_missing = diagnose_crash_logs(
            "ERROR failed to load bin\\D3D12\\D3D12Core.dll\n",
            "",
            Some(1),
        )
        .expect("missing dll diagnosed");
        assert_eq!(d_missing.kind, "missing_runtime_files");
        assert_eq!(d_missing.title, "Missing Runtime Files");
        assert!(d_missing.fix.contains("bin\\shader-replace\\"));

        let d_sr = diagnose_crash_logs(
            "ERROR shader-replace directory not found\n",
            "",
            Some(1),
        )
        .expect("missing shader-replace diagnosed");
        assert_eq!(d_sr.kind, "missing_runtime_files");

        let d_av = diagnose_crash_logs("INFO running\n", "", Some(-1073741819))
            .expect("access violation exit code diagnosed");
        assert_eq!(d_av.kind, "access_violation_or_pso");
        assert!(d_av.cause.contains("access violation"));

        let d_arg = diagnose_crash_logs("ERROR CreateGraphicsPipelineState: 0x80070057\n", "", Some(1))
            .expect("invalid arg diagnosed");
        assert_eq!(d_arg.kind, "access_violation_or_pso");
        assert!(d_arg.cause.contains("E_INVALIDARG"));

        let d_pso = diagnose_crash_logs("WARN refused PSO 1234abcd during warm\n", "", Some(1))
            .expect("refused pso diagnosed");
        assert_eq!(d_pso.kind, "access_violation_or_pso");
        assert!(d_pso.cause.contains("Refused PSO"));

        let d_benign = diagnose_crash_logs(
            "INFO loaded libxess.dll 2.0\n\
             WARN XeSS frame generation: live multiplier refused\n\
             WARN nvngx_dlss.dll not found\n\
             ERROR unhandled exception 0xC0000005\n",
            "",
            Some(-1073741819),
        )
        .expect("access violation diagnosed despite benign upscaler lines");
        assert_eq!(d_benign.kind, "access_violation_or_pso");
    }

    #[test]
    fn sanitize_privacy_preserves_diagnostics_and_redacts_sids_paths_and_bounded_usernames() {
        let sample = "\
            ERROR device hung HR=0x887A0006 FPS=72.4 W=1920 os=Windows path=D:\\Games\n\
            SID=S-1-5-21-3623811015-3361044348-30300820-1013\n\
            json=\"C:\\\\Users\\\\Jane Doe\\\\AppData\\\\Local\"\n\
            slash=D:/Profiles/Jane/cache\n\
            escaped=D:\\\\Profiles\\\\Jane\\\\cache\n\
            bare=C:\\Users\\Jane trailing words\n\
            Intel(R) Arc(TM) B580 failed <REDACTED>\n\
            token=secret_abc123\n\
            env: CUSTOM_KEY=private_val\n";

        let scrubbed = sanitize_privacy_with_env(sample, Some("ail"), Some(r"D:\Profiles\Jane"));
        assert!(scrubbed.contains("HR=0x887A0006"));
        assert!(scrubbed.contains("FPS=72.4"));
        assert!(scrubbed.contains("W=1920"));
        assert!(scrubbed.contains("os=Windows"));
        assert!(scrubbed.contains(r"path=D:\Games"));
        assert!(scrubbed.contains("SID=<SID>"));
        assert!(!scrubbed.contains("3623811015"));
        assert!(scrubbed.contains(r#"json="C:\\Users\\<REDACTED>\\AppData\\Local""#));
        assert!(scrubbed.contains("slash=<REDACTED>/cache"));
        assert!(scrubbed.contains(r"escaped=<REDACTED>\\cache"));
        assert!(scrubbed.contains(r"bare=C:\Users\<REDACTED> trailing words"));
        assert!(scrubbed.contains("Intel(R) Arc(TM) B580 failed <REDACTED>"));
        assert!(scrubbed.contains("token=<REDACTED>"));
        assert!(!scrubbed.contains("secret_abc123"));
        assert!(scrubbed.contains("env: CUSTOM_KEY=<REDACTED>"));
        assert!(!scrubbed.contains("private_val"));

        // Short (<3) USERNAME and `<REDACTED>` tag words never corrupt words or tags.
        let short_user = sanitize_privacy_with_env("Intel Arc failed <REDACTED>", Some("ar"), None);
        assert_eq!(short_user, "Intel Arc failed <REDACTED>");
        let redacted_user =
            sanitize_privacy_with_env("status <REDACTED> and redacted user", Some("redacted"), None);
        assert_eq!(redacted_user, "status <REDACTED> and <REDACTED> user");
    }

    #[test]
    fn exit_zero_with_panicked_or_fatal_line_is_non_fatal_while_nonzero_diagnoses() {
        let panic_log = "INFO startup\nthread 'worker' panicked at 'caught panic'\nINFO clean exit\n";
        assert_eq!(diagnose_crash_logs(panic_log, "", Some(0)), None);

        let fatal_log = "INFO startup\nWARN fatal error recovered cleanly\n";
        assert_eq!(diagnose_crash_logs(fatal_log, "", Some(0)), None);

        let nonzero = diagnose_crash_logs(panic_log, "", Some(101))
            .expect("non-zero exit with panic line should diagnose");
        assert_eq!(nonzero.kind, "generic_crash");
        assert_eq!(nonzero.exit_code, Some(101));
        assert!(nonzero.cause.contains("panicked at"));

        let unknown_exit = diagnose_crash_logs(panic_log, "", None)
            .expect("unknown exit code with panic line should diagnose");
        assert_eq!(unknown_exit.kind, "generic_crash");
    }

    #[test]
    fn post_tdr_no_upload_buffer_spam_prefers_crashes_log_dxgi_root_cause() {
        assert_eq!(MAX_DIAG_PLAY_LOG_BYTES, 2 * 1024 * 1024);

        let play_head = "larp build dev (test), commit 578c243\n";
        let mut play_tail = String::from(
            "DEBUG video memory as the system counts it, before crash: the card's own: budget 10956 MB, in use 9318 MB, 1638 MB could still be reserved, 0 MB reserved\n",
        );
        for _ in 0..5000 {
            play_tail.push_str("ERROR host GPU failure: no upload buffer left for frame\n");
        }
        let crashes_tail = "\
unix time 1700000000
ERROR host GPU device removed after 4 submissions sent ahead of 12 lists; 0x887A0005 DXGI_ERROR_DEVICE_REMOVED; 0x887A0006 DXGI_ERROR_DEVICE_HUNG
ERROR device removal: the submitting thread was waiting for the card to run a submission, of 12 lists, for 2010.0 ms; pipelines: no creation running
";

        let d = diagnose_crash_logs_with_head(play_head, &play_tail, crashes_tail, Some(1))
            .expect("post-TDR spam should still diagnose DXGI root cause");
        assert_eq!(d.kind, "device_removed");
        assert_eq!(d.title, "GPU Hang (0x887A0006)");
        assert_eq!(d.reason_code.as_deref(), Some("0x887A0006"));
        assert_eq!(d.build_commit.as_deref(), Some("578c243"));
        assert_eq!(d.vram_summary.as_deref(), Some("9.1 / 10.7 GB"));
        assert_eq!(d.in_flight_summary.as_deref(), Some("4 submits, 0 PSOs"));

        // Real VRAM exhaustion in play.log keeps vram_exhausted even if crashes.log has an older hang.
        let mut real_vram = play_tail.clone();
        real_vram.push_str("ERROR out of video memory while allocating buffer\n");
        let d_real = diagnose_crash_logs_with_head(play_head, &real_vram, crashes_tail, Some(1))
            .expect("real vram exhaustion should diagnose");
        assert_eq!(d_real.kind, "vram_exhausted");
    }

    #[test]
    fn stale_crashes_log_block_is_ignored_matching_block_used_and_app_hang_classified() {
        let clean_play = "INFO startup ok\nINFO running\n";
        let old_crashes = "\
unix time 1700000100, process 4242
ERROR host GPU device removed: 0x887A0006 DXGI_ERROR_DEVICE_HUNG
";
        assert_eq!(
            parse_crash_block_header(&["unix time 1700000100, process 4242"]),
            (Some(1_700_000_100), Some(4242))
        );

        // (a) Stale crashes.log (unix time earlier than started - 5) is ignored even on non-zero exit.
        let stale_ts = diagnose_crash_logs_for_run(
            "",
            clean_play,
            old_crashes,
            Some(1),
            Some(1_700_003_600),
            None,
        )
        .expect("generic crash fallback");
        assert_eq!(stale_ts.kind, "generic_crash");
        assert!(!stale_ts.cause.contains("0x887A0006"));

        // Mismatched PID also ignores crashes.log even if timestamps are close.
        let wrong_pid = diagnose_crash_logs_for_run(
            "",
            clean_play,
            old_crashes,
            Some(1),
            Some(1_700_000_098),
            Some(9999),
        )
        .expect("generic crash fallback");
        assert_eq!(wrong_pid.kind, "generic_crash");

        // (b) Matching crashes.log block (within started - 5s and matching pid) is still used.
        let matched = diagnose_crash_logs_for_run(
            "",
            clean_play,
            old_crashes,
            Some(1),
            Some(1_700_000_090),
            Some(4242),
        )
        .expect("matching crash block diagnosed");
        assert_eq!(matched.kind, "device_removed");
        assert_eq!(matched.reason_code.as_deref(), Some("0x887A0006"));

        // (c) Exit code -805306369 (0xCFFFFFFF / STATUS_APPLICATION_HANG) classifies cleanly as
        // app_hang ("Window Not Responding (Closed)") instead of blaming a stale crashes.log block.
        let hang = diagnose_crash_logs_for_run(
            "",
            clean_play,
            old_crashes,
            Some(-805_306_369),
            Some(1_700_003_600),
            Some(7777),
        )
        .expect("app hang diagnosed");
        assert_eq!(hang.kind, "app_hang");
        assert_eq!(hang.title, "Window Not Responding (Closed)");
        assert_eq!(hang.reason_code.as_deref(), Some("0xCFFFFFFF"));
        assert_eq!(hang.exit_code, Some(-805_306_369));
    }

    #[test]
    fn power_plan_utf16_decoding_and_canonical_guid_fallback() {
        // Cyrillic UTF-16LE power plan name decodes without mojibake.
        let cyrillic = "Высокая производительность";
        let mut utf16le: Vec<u8> = cyrillic
            .encode_utf16()
            .chain(Some(0u16))
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(decode_utf16le_z(&utf16le), cyrillic);
        assert_eq!(
            resolve_power_plan_name(Some(&utf16le), Some("8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c")),
            cyrillic
        );

        // Trailing garbage after NUL is ignored.
        utf16le.extend_from_slice(&[b'X', 0, b'Y', 0]);
        assert_eq!(decode_utf16le_z(&utf16le), cyrillic);

        // Missing or empty friendly name falls back cleanly to canonical GUID names.
        assert_eq!(
            resolve_power_plan_name(None, Some("381b4222-f694-41f0-9685-ff5bb260df2e")),
            "Balanced"
        );
        assert_eq!(
            resolve_power_plan_name(Some(&[0, 0]), Some("8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c")),
            "High Performance"
        );
        assert_eq!(
            resolve_power_plan_name(None, Some("a1841308-3541-4fab-bc81-f71556f20b4a")),
            "Power Saver"
        );
        assert_eq!(
            resolve_power_plan_name(None, Some("e9a42b02-d5df-448d-aa00-03f14749eb61")),
            "Ultimate Performance"
        );
        assert_eq!(
            resolve_power_plan_name(None, Some("11111111-2222-3333-4444-555555555555")),
            "Custom Power Plan"
        );
        assert_eq!(resolve_power_plan_name(None, None), "Unknown");
    }

    #[test]
    fn advisory_pagefile_warning_thresholds_never_offer_registry_action() {
        // Unknown (0 commit) -> Warn, no action.
        let unknown = commit_limit_pagefile_check(0, 0);
        assert_eq!(unknown.severity, DoctorSeverity::Warn);
        assert_eq!(unknown.action, None);

        // < 32 GB commit limit (e.g. 16 GB RAM + 8 GB pagefile = 24 GB) -> Problem, advisory only.
        let low_commit = commit_limit_pagefile_check(16 * 1024, 24 * 1024);
        assert_eq!(low_commit.severity, DoctorSeverity::Problem);
        assert_eq!(low_commit.action, None);
        assert!(low_commit.detail.contains("32 GB"));
        assert!(low_commit.detail.contains("Virtual memory"));

        // >= 32 GB commit limit but < 16 GB pagefile (e.g. 32 GB RAM + 4 GB pagefile = 36 GB) -> Warn.
        let small_pagefile = commit_limit_pagefile_check(32 * 1024, 36 * 1024);
        assert_eq!(small_pagefile.severity, DoctorSeverity::Warn);
        assert_eq!(small_pagefile.action, None);
        assert!(small_pagefile.detail.contains("16 GB"));
        assert!(small_pagefile.detail.contains("Virtual memory"));

        // 16 GB RAM + 16 GB pagefile = 32 GB commit -> Ok.
        let ok_16_16 = commit_limit_pagefile_check(16 * 1024, 32 * 1024);
        assert_eq!(ok_16_16.severity, DoctorSeverity::Ok);
        assert_eq!(ok_16_16.action, None);

        // 32 GB RAM + 16 GB pagefile = 48 GB commit -> Ok.
        let ok_32_16 = commit_limit_pagefile_check(32 * 1024, 48 * 1024);
        assert_eq!(ok_32_16.severity, DoctorSeverity::Ok);
        assert_eq!(ok_32_16.action, None);
    }

    #[test]
    fn custom_cache_dir_validation_blocks_system_root_and_game_folders() {
        let game = Path::new(r"D:\Games\MyTitle");
        for bad in [
            Path::new(r"C:\"),
            Path::new(r"C:\Windows"),
            Path::new(r"C:\Windows\System32"),
            Path::new(r"C:\Program Files"),
            Path::new(r"C:\Users\Alice"),
            Path::new(r"D:\Games"),
            Path::new(r"D:\Games\MyTitle"),
        ] {
            assert!(
                validate_safe_cache_dir(bad, Some(game)).is_err(),
                "expected {} to be rejected",
                bad.display()
            );
        }
        assert!(validate_safe_cache_dir(Path::new(r"D:\LarpCache\pipelines"), Some(game)).is_ok());

        // #1531: In a custom pipelines folder, bare `blobs` / `blobs-pix` are left untouched.
        let base = std::env::temp_dir().join(format!("larp-custom-cache-1531-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let custom_pipes = base.join("shared_custom");
        fs::create_dir_all(cache_dir.join("pipelines")).unwrap();
        fs::create_dir_all(custom_pipes.join("blobs").join("aa")).unwrap();
        fs::create_dir_all(custom_pipes.join("blobs-pix").join("bb")).unwrap();
        let hex30 = "0123456789abcdef0123456789abcd";
        fs::write(custom_pipes.join("blobs").join("aa").join(hex30), b"user-data").unwrap();
        fs::write(custom_pipes.join("blobs-pix").join("bb").join(hex30), b"user-pix").unwrap();

        let res = clean_compiled_cache(Some(&cache_dir), Some(&custom_pipes)).unwrap();
        assert_eq!(res.removed_files, 0);
        assert!(custom_pipes.join("blobs").join("aa").join(hex30).is_file());
        assert!(custom_pipes.join("blobs-pix").join("bb").join(hex30).is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn commit_limit_exhaustion_is_diagnosed_with_pagefile_hint() {
        let diag = diagnose_crash_logs(
            "WARN commit failed: The paging file is too small for this operation to complete (os error 1455)\n",
            "",
            Some(1),
        )
        .expect("commit limit exhaustion should be diagnosed");
        assert_eq!(diag.kind, "commit_limit_exhausted");
        assert_eq!(diag.reason_code.as_deref(), Some("ERROR_COMMITMENT_LIMIT"));
        assert!(diag.fix.contains("16 GB") && diag.fix.contains("32 GB"));
    }

    #[test]
    fn clean_and_prune_reject_game_dir_parent_and_reparse_ancestor_but_allow_dedicated_cache() {
        let base = std::env::temp_dir().join(format!(
            "larp-l2-cache-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&base);
        let parent = base.join("Games");
        let game = parent.join("MyTitle");
        let dedicated = base.join("DedicatedCache");
        let dedicated_pipes = dedicated.join("pipelines");

        fs::create_dir_all(game.join("shaders")).unwrap();
        fs::write(game.join("shaders").join("game_shader.bin"), b"keep-game").unwrap();
        fs::write(game.join("warm-bad.txt"), b"keep-bad\n").unwrap();

        fs::create_dir_all(parent.join("shaders")).unwrap();
        fs::write(parent.join("shaders").join("parent_shader.bin"), b"keep-parent").unwrap();
        fs::write(parent.join("warm-bad.txt"), b"keep-parent-bad\n").unwrap();

        fs::create_dir_all(dedicated.join("shaders")).unwrap();
        fs::write(dedicated.join("shaders").join("cached.dxil"), b"clean-me").unwrap();
        fs::create_dir_all(&dedicated_pipes).unwrap();
        fs::write(dedicated_pipes.join("warm-bad.txt"), b"prune-me\n").unwrap();

        // 1. Game directory itself must be rejected by BOTH clean and prune.
        assert!(clean_compiled_cache_at(Some(&game), Some(&game), Some(&game)).is_err());
        assert!(prune_old_cache_at(Some(&game), Some(&game), true).is_err());
        assert!(game.join("shaders").join("game_shader.bin").is_file());
        assert!(game.join("warm-bad.txt").is_file());

        // 2. Parent of game directory must be rejected by BOTH clean and prune.
        assert!(clean_compiled_cache_at(Some(&parent), Some(&parent), Some(&game)).is_err());
        assert!(prune_old_cache_at(Some(&parent), Some(&parent), true).is_err());
        assert!(parent.join("shaders").join("parent_shader.bin").is_file());
        assert!(parent.join("warm-bad.txt").is_file());

        // 3. Symlink/reparse ancestor pointing to another folder must be rejected.
        #[cfg(windows)]
        {
            let alias_root = base.join("AliasRoot");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&alias_root)
                .arg(&parent)
                .status()
                .expect("spawn mklink /J");
            assert!(status.success());
            let aliased_child = alias_root.join("MyTitle");
            assert!(clean_compiled_cache_at(Some(&aliased_child), None, Some(&game)).is_err());
            assert!(prune_old_cache_at(Some(&aliased_child), Some(&game), true).is_err());
            assert!(game.join("shaders").join("game_shader.bin").is_file());
            let _ = fs::remove_dir(&alias_root);
        }

        // 4. Valid dedicated cache directory succeeds for BOTH prune and clean.
        let pruned = prune_old_cache_at(Some(&dedicated_pipes), Some(&game), true).unwrap();
        assert_eq!(pruned.removed_files, 1);
        assert!(!dedicated_pipes.join("warm-bad.txt").exists());

        let cleaned =
            clean_compiled_cache_at(Some(&dedicated), Some(&dedicated_pipes), Some(&game)).unwrap();
        assert_eq!(cleaned.removed_files, 1);
        assert!(!dedicated.join("shaders").join("cached.dxil").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
