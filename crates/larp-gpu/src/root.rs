//! Root signatures.
//!
//! Serializing goes to the host's `D3D12SerializeRootSignature` (or its
//! versioned form): the description is laid out as on PC, and the blob it
//! returns works as the console's, whose two methods sit in the same slots.
//! The console's own flags (bit 24 and up) are dropped first.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use crate::object::{
    self, E_INVALIDARG, E_NOTIMPL, HRESULT, Iid, Object, ROOT_SIGNATURE, Table, This, guid,
};
use crate::resource::PAGEABLE_IIDS;

const ROOT_SIGNATURE_IIDS: [Iid; 3] = [
    guid(
        0xc54a6b66,
        0x72df,
        0x4ee8,
        [0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

const CONSOLE_FLAGS: u32 = 0xff00_0000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Desc {
    parameter_count: u32,
    parameters: *const c_void,
    sampler_count: u32,
    samplers: *const c_void,
    flags: u32,
}

/// Every version's description starts with the fields of [`Desc`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VersionedDesc {
    version: u32,
    desc: Desc,
}

type Serialize =
    unsafe extern "system" fn(*const Desc, u32, *mut *mut c_void, *mut *mut c_void) -> HRESULT;
type SerializeVersioned =
    unsafe extern "system" fn(*const VersionedDesc, *mut *mut c_void, *mut *mut c_void) -> HRESULT;

/// An export of the host's `d3d12.dll` in System32, looked up once.
fn host_export(cache: &OnceLock<Option<usize>>, name: &CStr) -> Option<usize> {
    *cache.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        let dll: Vec<u16> = "d3d12.dll".encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated name; System32 only.
        let module = unsafe {
            LoadLibraryExW(
                dll.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return None;
        }
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }.map(|f| f as usize)
    })
}

fn without_console_flags(desc: Desc) -> Desc {
    if desc.flags & CONSOLE_FLAGS != 0 {
        tracing::debug!(
            flags = format_args!("{:#x}", desc.flags),
            "root signature: the console's flags dropped"
        );
    }
    Desc {
        flags: desc.flags & !CONSOLE_FLAGS,
        ..desc
    }
}

/// `d3d12_xs!D3D12SerializeRootSignature`.
pub extern "system" fn serialize(
    desc: *const Desc,
    version: u32,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12SerializeRootSignature") else {
        tracing::warn!("root signatures: no host d3d12.dll to serialize them");
        return E_NOTIMPL;
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    unsafe {
        std::mem::transmute::<usize, Serialize>(address)(
            &without_console_flags(desc),
            version,
            blob,
            error,
        )
    }
}

/// `d3d12_xs!D3D12SerializeVersionedRootSignature`.
pub extern "system" fn serialize_versioned(
    desc: *const VersionedDesc,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12SerializeVersionedRootSignature") else {
        tracing::warn!("root signatures: no host d3d12.dll to serialize them");
        return E_NOTIMPL;
    };
    let desc = VersionedDesc {
        desc: without_console_flags(desc.desc),
        ..desc
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    unsafe { std::mem::transmute::<usize, SerializeVersioned>(address)(&desc, blob, error) }
}

/// Acquires the process-wide `CreateRootSignature` serialization lock when `enabled` is true.
pub(crate) fn one_at_a_time_for(enabled: bool) -> Option<std::sync::MutexGuard<'static, ()>> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    enabled.then(|| ONE.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Held while a host root signature is made on native discrete Intel Arc Battlemage
/// (Xe2-HPG, `8086:e20b`, `UMA == FALSE`); `None` elsewhere.
///
/// Intel's Windows driver (`32.0.101.9261`) grows its internal border-sampler pool inside
/// `CreateRootSignature` without synchronizing concurrent first calls across threads, crashing in
/// `igd12um64xe2.dll` during cold startup (23/5,965 starts without a lock -> 0/6,275 with).
/// Queried dynamically on each call (never latched in a `OnceLock`) so pre-init vendor `0`
/// cannot stick and Wine / Alchemist / UMA / NVIDIA / AMD keep full parallel creation.
pub(crate) fn one_at_a_time() -> Option<std::sync::MutexGuard<'static, ()>> {
    one_at_a_time_for(crate::host::is_native_discrete_xe2_hpg())
}

/// `CreateRootSignature` on the host, serialized via [`one_at_a_time`] on B580.
///
/// # Safety
/// `bytes` is a whole serialized root signature, or a shader with one inside.
pub(crate) unsafe fn make_host(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    bytes: &[u8],
) -> windows::core::Result<windows::Win32::Graphics::Direct3D12::ID3D12RootSignature> {
    let _one = one_at_a_time();
    // SAFETY: upheld by caller.
    unsafe { device.CreateRootSignature(0, bytes) }
}

type Deserialize =
    unsafe extern "system" fn(*const u8, usize, *const Iid, *mut *mut c_void) -> HRESULT;

/// `d3d12_xs!D3D12CreateRootSignatureDeserializer`: our blobs are the
/// host's serialization, so the host's deserializer reads them, and its
/// object (IUnknown, then the description getter) is laid out as the
/// console's. The title's upscaler asks with the PC interface id.
pub extern "system" fn create_deserializer(
    blob: *const u8,
    size: usize,
    iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    if blob.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12CreateRootSignatureDeserializer") else {
        tracing::warn!("root signatures: no host d3d12.dll to deserialize them");
        return E_NOTIMPL;
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    unsafe { std::mem::transmute::<usize, Deserialize>(address)(blob, size, iid, out) }
}

#[repr(C)]
struct RootSignature {
    object: Object,
    /// The serialized form, kept for translating pipelines later.
    blob: Vec<u8>,
}

/// Device method.
pub(crate) extern "system" fn create(
    _: This,
    _nodes: u32,
    blob: *const u8,
    size: usize,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if blob.is_null() || size == 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes `size` bytes.
    let blob = unsafe { std::slice::from_raw_parts(blob, size) }.to_vec();
    tracing::debug!(size, "root signature: created");
    let root = Box::new(RootSignature {
        object: Object::new(&FUNCTIONS),
        blob,
    });
    object::hand_out(ROOT_SIGNATURE, root, iid, &ROOT_SIGNATURE_IIDS, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ROOT_SIGNATURE_IIDS).then_some(this);
    object::answer(ROOT_SIGNATURE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<RootSignature>(this)
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ROOT_SIGNATURE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    fn gate_for(vendor: u32, device_id: u32, uma: Option<bool>, wine: bool) -> bool {
        let is_intel_native = crate::host::intel_for(vendor, wine).0;
        crate::host::native_discrete_xe2_hpg_for(is_intel_native, vendor, device_id, uma)
    }

    #[test]
    fn root_serialization_gate_only_enables_native_discrete_b580() {
        // Native discrete Battlemage (8086:e20b, UMA == FALSE, not Wine): serialized.
        assert!(gate_for(crate::host::INTEL, 0xe20b, Some(false), false));
        assert!(one_at_a_time_for(true).is_some());

        // Pre-init vendor 0 / unknown UMA must NOT serialize or latch.
        assert!(!gate_for(0, 0, None, false));
        assert!(!gate_for(crate::host::INTEL, 0xe20b, None, false));

        // Wine Intel, Alchemist (0x56a0), Intel UMA, NVIDIA, AMD: all unserialized.
        assert!(!gate_for(crate::host::INTEL, 0xe20b, Some(false), true));
        assert!(!gate_for(crate::host::INTEL, 0x56a0, Some(false), false));
        assert!(!gate_for(crate::host::INTEL, 0xe20b, Some(true), false));
        assert!(!gate_for(crate::host::INTEL, 0x7d55, Some(true), false));
        assert!(!gate_for(crate::host::INTEL, 0x64a0, Some(true), false));
        assert!(!gate_for(crate::host::INTEL, 0xb080, Some(true), false));
        assert!(!gate_for(0x10de, 0x2d19, Some(false), false));
        assert!(!gate_for(crate::host::AMD, 0x747e, Some(false), false));
        assert!(one_at_a_time_for(false).is_none());
    }

    #[test]
    fn one_at_a_time_for_serializes_when_enabled_and_allows_parallel_when_disabled() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(4));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let start = Arc::clone(&start);
            threads.push(std::thread::spawn(move || {
                start.wait();
                for _ in 0..25 {
                    let _guard = one_at_a_time_for(true).expect("enabled gate must lock");
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(now, Ordering::SeqCst);
                    std::thread::yield_now();
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }));
        }
        for t in threads {
            t.join().expect("worker thread panicked");
        }
        assert_eq!(max_active.load(Ordering::SeqCst), 1, "serialized gate must enforce mutual exclusion");

        // Disabled path must allow concurrent entry without blocking.
        let parallel = Arc::new(Barrier::new(2));
        let mut parallel_threads = Vec::new();
        for _ in 0..2 {
            let parallel = Arc::clone(&parallel);
            parallel_threads.push(std::thread::spawn(move || {
                let guard = one_at_a_time_for(false);
                assert!(guard.is_none());
                parallel.wait();
            }));
        }
        for t in parallel_threads {
            t.join().expect("parallel thread panicked");
        }
    }
}
