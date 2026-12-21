//! `LARP_COPY_ENGINE` (default `early` on native Windows Intel, off on
//! NVIDIA/AMD/Wine unless explicitly set): offloads mip-handle texture uploads
//! into unused `COMMON`-initialized textures and (with `back`/`all`) eligible
//! non-RT/non-DS texture readbacks onto `D3D12_COMMAND_LIST_TYPE_COPY` queues.
//!
//! Native Windows D3D12 copy-queue rules:
//! - Copy lists record zero layout transitions and access textures only in
//!   `COMMON` (`D3D12_RESOURCE_STATE_COMMON` / `D3D12_BARRIER_LAYOUT_COMMON`).
//! - After a copy queue `ExecuteCommandLists` completes, accessed resources
//!   decay/remain in `COMMON`; the acquiring Direct/Compute queue transitions
//!   from `COMMON` to its target state/layout behind the queue fence wait.
//! - Render-target / depth-stencil / pooled / `UNDEFINED` / `DISPLAYED`
//!   textures remain on the host graphics/compute queue.
//!
//! Proof lines: once, when the dedicated copy-back queue is made; once a
//! minute while `LARP_COPY_ENGINE` is active, per-frame counts and CPU cost.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

const FLIGHTS: usize = 0;
const COPIES: usize = 1;
const BYTES: usize = 2;
const KEPT_HOST: usize = 3;
const WAITS: usize = 4;
const KEPT_OLD: usize = 5;
const HOP_US: usize = 6;
const FEW: usize = 7;
const FEW_COPIES: usize = 8;
const MIP_SENDS: usize = 9;
const MIP_TEXTURES: usize = 10;
const MIP_COPIES: usize = 11;
const MIP_US: usize = 12;
const MIP_KEPT: usize = 13;
const MIP_WAITS: usize = 14;
const BACK_SUBMISSIONS: usize = 15;
const BACK_COPIES: usize = 16;
const BACK_FIT: usize = 17;
const EARLY_LISTS: usize = 18;
const EARLY_TEXTURES: usize = 19;
const EARLY_COPIES: usize = 20;
const EARLY_US: usize = 21;
const TAKEN_SENDS: usize = 22;
const TAKEN_UPLOADS: usize = 23;
const TAKEN_WAITS: usize = 24;
const TAKEN_SKIPPED: usize = 25;
const TAKEN_AGAIN: usize = 26;
const TAKEN_LATE: usize = 27;
const N: usize = 28;

static COUNTS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

pub(crate) fn flight(copies: usize, bytes: u64, kept: usize) {
    COUNTS[FLIGHTS].fetch_add(1, Relaxed);
    COUNTS[COPIES].fetch_add(copies as u64, Relaxed);
    COUNTS[BYTES].fetch_add(bytes, Relaxed);
    COUNTS[KEPT_HOST].fetch_add(kept as u64, Relaxed);
}

pub(crate) fn waited(hop: std::time::Duration) {
    COUNTS[WAITS].fetch_add(1, Relaxed);
    COUNTS[HOP_US].fetch_add(hop.as_micros() as u64, Relaxed);
}

pub(crate) fn mip_uploads(textures: usize, copies: usize, waited: bool, took: std::time::Duration) {
    COUNTS[MIP_SENDS].fetch_add(1, Relaxed);
    COUNTS[MIP_WAITS].fetch_add(u64::from(waited), Relaxed);
    COUNTS[MIP_TEXTURES].fetch_add(textures as u64, Relaxed);
    COUNTS[MIP_COPIES].fetch_add(copies as u64, Relaxed);
    COUNTS[MIP_US].fetch_add(took.as_micros() as u64, Relaxed);
}

pub(crate) fn early_sent(textures: usize, copies: usize, took: std::time::Duration) {
    COUNTS[EARLY_LISTS].fetch_add(1, Relaxed);
    COUNTS[EARLY_TEXTURES].fetch_add(textures as u64, Relaxed);
    COUNTS[EARLY_COPIES].fetch_add(copies as u64, Relaxed);
    COUNTS[EARLY_US].fetch_add(took.as_micros() as u64, Relaxed);
}

pub(crate) fn early_taken(uploads: usize, had: bool, waited: bool, again: usize, late: usize) {
    if had {
        COUNTS[TAKEN_SENDS].fetch_add(1, Relaxed);
        COUNTS[if waited { TAKEN_WAITS } else { TAKEN_SKIPPED }].fetch_add(1, Relaxed);
    }
    COUNTS[TAKEN_UPLOADS].fetch_add(uploads as u64, Relaxed);
    COUNTS[TAKEN_AGAIN].fetch_add(again as u64, Relaxed);
    COUNTS[TAKEN_LATE].fetch_add(late as u64, Relaxed);
}

pub(crate) fn mip_kept(uploads: usize) {
    COUNTS[MIP_KEPT].fetch_add(uploads as u64, Relaxed);
}

pub(crate) fn seen(copies: usize, fit: usize) {
    COUNTS[BACK_SUBMISSIONS].fetch_add(1, Relaxed);
    COUNTS[BACK_COPIES].fetch_add(copies as u64, Relaxed);
    COUNTS[BACK_FIT].fetch_add(fit as u64, Relaxed);
}

pub(crate) fn few(copies: usize) {
    COUNTS[FEW].fetch_add(1, Relaxed);
    COUNTS[FEW_COPIES].fetch_add(copies as u64, Relaxed);
}

pub(crate) fn kept_old() {
    COUNTS[KEPT_OLD].fetch_add(1, Relaxed);
}

/// Dedicated `D3D12_COMMAND_LIST_TYPE_COPY` queue and fence for copies back,
/// separate from `Host::copy_queue` so cross-queue waits cannot deadlock.
pub(crate) fn queue_made(device: &ID3D12Device) -> Option<(ID3D12CommandQueue, ID3D12Fence)> {
    // SAFETY: plain object creation on a live device.
    let made = unsafe {
        device
            .CreateCommandQueue::<ID3D12CommandQueue>(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })
            .and_then(|queue| {
                device
                    .CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE)
                    .map(|fence| (queue, fence))
            })
    };
    match made {
        Ok(pair) => {
            tracing::info!(
                "copy engine (LARP_COPY_ENGINE): dedicated D3D12 copy queue created for copies back"
            );
            Some(pair)
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "copy engine (LARP_COPY_ENGINE): no copy queue could be made; copies back stay on host queues"
            );
            None
        }
    }
}

/// Once a minute (`crate::host`'s report calls it each second with `frames`).
pub(crate) fn line(frames: f64) {
    static LAST: Mutex<Option<(std::time::Instant, f64)>> = Mutex::new(None);
    if !crate::perf_flags::copy_engine() {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let Some((since, summed)) = last.as_mut() else {
        *last = Some((std::time::Instant::now(), 0.0));
        return;
    };
    *summed += frames;
    if since.elapsed() < std::time::Duration::from_secs(60) {
        return;
    }
    let elapsed = since.elapsed().as_secs_f64();
    let frames = summed.max(1.0);
    let c: [u64; N] = std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed));
    let per = |i: usize| c[i] as f64 / frames;
    tracing::info!(
        "copy engine (LARP_COPY_ENGINE) over the last {elapsed:.0} s, per frame: \
         submissions with copies back {:.2} (textures {:.1}, copy-queue eligible {:.1}); \
         flights on copy queue {:.2} (copies {:.1}, {:.3} MB, kept on host {:.1}, waits {:.2}, \
         below {} {:.2} / {:.1} copies, no list {:.3}, CPU {:.1} us); \
         mip uploads on copy queue {:.2} (textures {:.1}, copies {:.1}, waited {:.2}, CPU {:.1} us, kept on graphics {:.1})",
        per(BACK_SUBMISSIONS),
        per(BACK_COPIES),
        per(BACK_FIT),
        per(FLIGHTS),
        per(COPIES),
        c[BYTES] as f64 / 1e6 / frames,
        per(KEPT_HOST),
        per(WAITS),
        crate::copyback::HOP_LEAST,
        per(FEW),
        per(FEW_COPIES),
        per(KEPT_OLD),
        c[HOP_US] as f64 / frames,
        per(MIP_SENDS),
        per(MIP_TEXTURES),
        per(MIP_COPIES),
        per(MIP_WAITS),
        c[MIP_US] as f64 / frames,
        per(MIP_KEPT),
    );
    if crate::perf_flags::copy_engine_early() {
        tracing::info!(
            "copy engine early (LARP_COPY_ENGINE=early) over the last {elapsed:.0} s, per frame: \
             lists sent ahead {:.2} (textures {:.1}, copies {:.1}, CPU {:.1} us); \
             mip sends taking them {:.2} (waited {:.3}, already done {:.2}, uploads {:.1}, \
             recorded again {:.2}, late on graphics {:.1})",
            per(EARLY_LISTS),
            per(EARLY_TEXTURES),
            per(EARLY_COPIES),
            c[EARLY_US] as f64 / frames,
            per(TAKEN_SENDS),
            per(TAKEN_WAITS),
            per(TAKEN_SKIPPED),
            per(TAKEN_UPLOADS),
            per(TAKEN_AGAIN),
            per(TAKEN_LATE),
        );
    }
    *last = Some((std::time::Instant::now(), 0.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_common_holds_a_native_d3d12_copy_queue_copy() {
        use crate::barriers::{
            LAYOUT_COMMON, LAYOUT_COPY_SOURCE, LAYOUT_UNDEFINED, holds_copy_queue,
        };
        assert!(holds_copy_queue(LAYOUT_COMMON));
        // Native D3D12 copy queues require COMMON; COPY_SOURCE and all other
        // layouts must be bracketed on a Direct/Compute queue.
        for layout in [1, 2, 3, 4, 5, 6, LAYOUT_COPY_SOURCE, 8, 18, 19, 20, 21, 22, 23, 31, LAYOUT_UNDEFINED] {
            assert!(!holds_copy_queue(layout), "layout {layout}");
        }
    }

    #[test]
    fn bracket_copy_queue_transitions_via_common_and_rejects_undefined_or_displayed() {
        use crate::barriers::{
            ACCESS_COMMON, ACCESS_NO_ACCESS, LAYOUT_COMMON, LAYOUT_COPY_SOURCE,
            LAYOUT_SHADER_RESOURCE, LAYOUT_UNDEFINED, LAYOUT_UNORDERED_ACCESS, SYNC_ALL,
            SYNC_NONE, bracket_copy_queue_layouts_raw,
        };
        let sub = [0u32; 6];
        let dummy = 0x1234usize as *mut core::ffi::c_void;

        // Already COMMON -> empty bracket (fence orders cross-queue access).
        let (there, back) = bracket_copy_queue_layouts_raw(dummy, &[(sub, LAYOUT_COMMON)]).unwrap();
        assert!(there.is_empty() && back.is_empty());

        // SRV / UAV / COPY_SOURCE -> release to COMMON with SYNC_NONE/NO_ACCESS, acquire back.
        for layout in [LAYOUT_SHADER_RESOURCE, LAYOUT_UNORDERED_ACCESS, LAYOUT_COPY_SOURCE] {
            let (there, back) = bracket_copy_queue_layouts_raw(dummy, &[(sub, layout)]).unwrap();
            assert_eq!(there.len(), 1);
            assert_eq!(back.len(), 1);
            assert_eq!(there[0].layout, [layout, LAYOUT_COMMON]);
            assert_eq!(there[0].sync, [SYNC_ALL, SYNC_NONE]);
            assert_eq!(there[0].access, [ACCESS_COMMON, ACCESS_NO_ACCESS]);
            assert_eq!(back[0].layout, [LAYOUT_COMMON, layout]);
            assert_eq!(back[0].sync, [SYNC_NONE, SYNC_NONE]);
            assert_eq!(back[0].access, [ACCESS_NO_ACCESS, ACCESS_NO_ACCESS]);
        }

        // UNDEFINED and DISPLAYED (31) must stay on host queue.
        assert!(bracket_copy_queue_layouts_raw(dummy, &[(sub, LAYOUT_UNDEFINED)]).is_none());
        assert!(bracket_copy_queue_layouts_raw(dummy, &[(sub, 31)]).is_none());
    }

    #[test]
    fn copy_queue_flags_exclude_rt_and_ds() {
        use crate::copyback::copy_queue_flags;
        assert!(copy_queue_flags(0));
        assert!(copy_queue_flags(0x4)); // ALLOW_UNORDERED_ACCESS
        assert!(!copy_queue_flags(0x1)); // ALLOW_RENDER_TARGET
        assert!(!copy_queue_flags(0x2)); // ALLOW_DEPTH_STENCIL
        assert!(copy_queue_flags(0x1 | 0x20)); // RT + SIMULTANEOUS_ACCESS
        assert!(!copy_queue_flags(0x2 | 0x20)); // DS never allowed on copy queue
    }

    #[test]
    fn copy_queue_excludes_depth_formats() {
        use crate::copyback::is_depth_format;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_D16_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT,
            DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM,
        };
        for fmt in [
            DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
            DXGI_FORMAT_D32_FLOAT,
            DXGI_FORMAT_D24_UNORM_S8_UINT,
            DXGI_FORMAT_D16_UNORM,
        ] {
            assert!(is_depth_format(fmt.0), "depth format {} must be excluded", fmt.0);
        }
        assert!(!is_depth_format(DXGI_FORMAT_R8G8B8A8_UNORM.0));
        assert!(!is_depth_format(DXGI_FORMAT_R32_FLOAT.0));
    }

    /// Live D3D12 Debug Layer test on native Windows Intel (Arc B580):
    /// exercises both the Copy-queue texture upload (`COMMON` initial state +
    /// implicit promotion + decay back to `COMMON` -> Direct queue barrier)
    /// and the dedicated Copy-queue copy-back hop (Enhanced Barriers
    /// `SHADER_RESOURCE`/`UNORDERED_ACCESS` <-> `COMMON` via
    /// `bracket_copy_queue_layouts_raw`), verifying exact byte readback and
    /// 0 Debug Layer CORRUPTION / ERROR / WARNING messages.
    #[test]
    fn live_b580_debug_layer_copy_queue_upload_and_copyback_hop() {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIFactory4};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        use windows::core::Interface;

        const W: u32 = 64;
        const H: u32 = 64;
        const ROW: u32 = W * 4; // 256-byte aligned

        let factory: IDXGIFactory4 = match unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) } {
            Ok(f) => f,
            Err(e) => {
                eprintln!("SKIP live_b580_debug_layer_copy_queue_upload_and_copyback_hop: no DXGI factory ({e})");
                return;
            }
        };
        let mut intel_adapter = None;
        let mut adapter_name = String::new();
        for i in 0.. {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
                break;
            };
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.VendorId == 0x8086 {
                let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
                intel_adapter = Some(adapter);
                break;
            }
        }
        let Some(adapter) = intel_adapter else {
            eprintln!("SKIP live_b580_debug_layer_copy_queue_upload_and_copyback_hop: no Intel adapter found");
            return;
        };

        let mut debug: Option<ID3D12Debug> = None;
        if let Err(e) = unsafe { D3D12GetDebugInterface(&mut debug) } {
            panic!("D3D12 Debug Layer unavailable on {adapter_name}: {e}");
        }
        unsafe { debug.as_ref().unwrap().EnableDebugLayer() };

        let mut device: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }
            .expect("D3D12CreateDevice on Intel adapter");
        let device = device.expect("device");
        let device10: ID3D12Device10 = device.cast().expect("ID3D12Device10 required for Enhanced Barriers");

        let mut eb = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut eb).cast(),
                size_of_val(&eb) as u32,
            )
        }
        .expect("OPTIONS12");
        assert!(eb.EnhancedBarriersSupported.as_bool(), "Enhanced Barriers must be supported on {adapter_name}");

        let info_queue: ID3D12InfoQueue = device.cast().expect("ID3D12InfoQueue must be available with Debug Layer");
        unsafe { info_queue.ClearStoredMessages() };

        let direct_queue: ID3D12CommandQueue = unsafe {
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
        }
        .expect("direct queue");
        let direct_fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("direct fence");
        let (early_queue, early_fence) = queue_made(&device).expect("early copy queue");
        let (back_queue, back_fence) = queue_made(&device).expect("back copy queue");

        let direct_alloc: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("direct alloc");
        let direct_list: ID3D12GraphicsCommandList7 = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &direct_alloc, None)
        }
        .expect("direct list");
        unsafe { direct_list.Close() }.expect("close direct");

        let direct_alloc_post: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("direct alloc post");
        let direct_list_post: ID3D12GraphicsCommandList7 = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &direct_alloc_post, None)
        }
        .expect("direct list post");
        unsafe { direct_list_post.Close() }.expect("close direct post");

        let copy_alloc: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY) }.expect("copy alloc");
        let copy_list: ID3D12GraphicsCommandList = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &copy_alloc, None)
        }
        .expect("copy list");
        unsafe { copy_list.Close() }.expect("close copy");

        let event = unsafe { CreateEventW(None, false, false, None) }.expect("event");
        let wait_fence = |fence: &ID3D12Fence, val: u64| unsafe {
            if fence.GetCompletedValue() < val {
                fence.SetEventOnCompletion(val, event).expect("SetEventOnCompletion");
                assert_eq!(WaitForSingleObject(event, 10_000), WAIT_OBJECT_0, "GPU fence timeout");
            }
        };

        let make_buffer = |heap_type: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, size: u64| -> ID3D12Resource {
            let mut res: Option<ID3D12Resource> = None;
            unsafe {
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: size,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    state,
                    None,
                    &mut res,
                )
            }
            .expect("buffer");
            res.unwrap()
        };

        let size = (ROW * H) as u64;
        let pattern: Vec<u8> = (0..size as usize)
            .map(|i| ((i.wrapping_mul(37)) ^ (i >> 5) ^ 0xA5) as u8)
            .collect();
        let upload = make_buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, size);
        let readback_a = make_buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, size);
        let readback_b = make_buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, size);
        let readback_uav = make_buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, size);
        let readback_common = make_buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, size);
        unsafe {
            let mut ptr = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut ptr)).expect("map upload");
            std::ptr::copy_nonoverlapping(pattern.as_ptr(), ptr.cast::<u8>(), pattern.len());
            upload.Unmap(0, None);
        }

        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Width: W,
                Height: H,
                Depth: 1,
                RowPitch: ROW,
            },
        };
        let loc_buf = |buf: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(buf) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let loc_tex = |tex: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(tex) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let verify_readback = |buf: &ID3D12Resource, label: &str| unsafe {
            let mut ptr = std::ptr::null_mut();
            buf.Map(0, None, Some(&mut ptr)).expect("map readback");
            let got = std::slice::from_raw_parts(ptr.cast::<u8>(), pattern.len());
            assert_eq!(got, pattern.as_slice(), "byte mismatch in {label}");
            buf.Unmap(0, None);
        };

        // Scenario A: mip/early Copy-queue upload into COMMON-initialized texture,
        // implicit promotion to COPY_DEST, decay back to COMMON, Direct transition
        // COMMON -> SRV -> COPY_SOURCE -> readback.
        let mut tex_a: Option<ID3D12Resource> = None;
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: W as u64,
                    Height: H,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut tex_a,
            )
        }
        .expect("tex_a");
        let tex_a = tex_a.unwrap();

        unsafe {
            copy_alloc.Reset().expect("reset copy_alloc");
            copy_list.Reset(&copy_alloc, None).expect("reset copy_list");
            copy_list.CopyTextureRegion(&loc_tex(&tex_a), 0, 0, 0, &loc_buf(&upload), None);
            copy_list.Close().expect("close copy_list A");
            early_queue.ExecuteCommandLists(&[Some(copy_list.cast().unwrap())]);
            early_queue.Signal(&early_fence, 1).expect("signal early_fence");

            direct_queue.Wait(&early_fence, 1).expect("wait early_fence");
            // Barrier-only legacy transition mirrors `Host::mips_send` when all uploads ran early.
            direct_alloc.Reset().expect("reset direct_alloc A");
            direct_list.Reset(&direct_alloc, None).expect("reset direct_list A");
            let sr = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
            direct_list.ResourceBarrier(&[crate::host::transition(&tex_a, D3D12_RESOURCE_STATE_COMMON, sr)]);
            direct_list.Close().expect("close direct_list A");
            direct_queue.ExecuteCommandLists(&[Some(direct_list.cast().unwrap())]);
            direct_queue.Signal(&direct_fence, 1).expect("signal direct_fence 1");

            direct_alloc_post.Reset().expect("reset direct_alloc_post A");
            direct_list_post.Reset(&direct_alloc_post, None).expect("reset direct_list_post A");
            direct_list_post.ResourceBarrier(&[crate::host::transition(&tex_a, sr, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            direct_list_post.CopyTextureRegion(&loc_buf(&readback_a), 0, 0, 0, &loc_tex(&tex_a), None);
            direct_list_post.Close().expect("close direct_list_post A");
            direct_queue.ExecuteCommandLists(&[Some(direct_list_post.cast().unwrap())]);
            direct_queue.Signal(&direct_fence, 2).expect("signal direct_fence 2");
        }
        wait_fence(&direct_fence, 2);
        verify_readback(&readback_a, "Scenario A (early copy-queue upload)");

        // Scenario B & C: Enhanced-Barrier HostTexture copy-back hop on back_queue
        // for SRV, UAV, and COMMON layouts using barriers::bracket_copy_queue_layouts_raw.
        let mut tex_b: Option<ID3D12Resource> = None;
        unsafe {
            device10.CreateCommittedResource3(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC1 {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: W as u64,
                    Height: H,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    ..Default::default()
                },
                D3D12_BARRIER_LAYOUT_COMMON,
                None,
                None::<&ID3D12ProtectedResourceSession>,
                None,
                &mut tex_b,
            )
        }
        .expect("tex_b");
        let tex_b = tex_b.unwrap();

        let sub = [0u32; 6];
        let raw_b = tex_b.as_raw();
        let mut d_val = 2u64;
        let mut b_val = 0u64;
        let mut run_hop = |initial_layout: u32, target_layout: u32, dst: &ID3D12Resource, label: &str| {
            let (there, back) = crate::barriers::bracket_copy_queue_layouts_raw(raw_b, &[(sub, target_layout)])
                .expect("valid layout bracket");
            unsafe {
                // Mirror production `submit_locked`: upload/title write work and the
                // release-to-COMMON barrier execute together before `mid` is signalled.
                direct_alloc.Reset().expect("reset direct_alloc");
                direct_list.Reset(&direct_alloc, None).expect("reset direct_list");
                if initial_layout != crate::barriers::LAYOUT_COMMON {
                    crate::barriers::record_textures(&direct_list, &[crate::barriers::Texture {
                        sync: [crate::barriers::SYNC_NONE, crate::barriers::SYNC_COPY],
                        access: [crate::barriers::ACCESS_NO_ACCESS, crate::barriers::ACCESS_COPY_DEST],
                        layout: [initial_layout, crate::barriers::LAYOUT_COMMON],
                        resource: raw_b,
                        sub,
                        flags: 0,
                    }]);
                }
                direct_list.CopyTextureRegion(&loc_tex(&tex_b), 0, 0, 0, &loc_buf(&upload), None);
                if target_layout != crate::barriers::LAYOUT_COMMON {
                    crate::barriers::record_textures(&direct_list, &[crate::barriers::Texture {
                        sync: [crate::barriers::SYNC_COPY, crate::barriers::SYNC_ALL],
                        access: [crate::barriers::ACCESS_COPY_DEST, crate::barriers::ACCESS_COMMON],
                        layout: [crate::barriers::LAYOUT_COMMON, target_layout],
                        resource: raw_b,
                        sub,
                        flags: 0,
                    }]);
                }
                crate::barriers::record_textures(&direct_list, &there);
                direct_list.Close().expect("close direct pre-hop");
                direct_queue.ExecuteCommandLists(&[Some(direct_list.cast().unwrap())]);
                d_val += 1;
                direct_queue.Signal(&direct_fence, d_val).expect("signal mid");

                back_queue.Wait(&direct_fence, d_val).expect("back wait mid");
                copy_alloc.Reset().expect("reset copy_alloc hop");
                copy_list.Reset(&copy_alloc, None).expect("reset copy_list hop");
                copy_list.CopyTextureRegion(&loc_buf(dst), 0, 0, 0, &loc_tex(&tex_b), None);
                copy_list.Close().expect("close copy_list hop");
                back_queue.ExecuteCommandLists(&[Some(copy_list.cast().unwrap())]);
                b_val += 1;
                back_queue.Signal(&back_fence, b_val).expect("signal back_fence");

                // Mirror production `record_behind_after`: separate allocator, barrier-only list.
                direct_queue.Wait(&back_fence, b_val).expect("direct wait back_fence");
                direct_alloc_post.Reset().expect("reset direct_alloc_post");
                direct_list_post.Reset(&direct_alloc_post, None).expect("reset direct_list_post");
                crate::barriers::record_textures(&direct_list_post, &back);
                direct_list_post.Close().expect("close direct post-hop");
                direct_queue.ExecuteCommandLists(&[Some(direct_list_post.cast().unwrap())]);
                d_val += 1;
                direct_queue.Signal(&direct_fence, d_val).expect("signal final");
            }
            wait_fence(&direct_fence, d_val);
            verify_readback(dst, label);
        };

        use crate::barriers::{LAYOUT_COMMON, LAYOUT_SHADER_RESOURCE, LAYOUT_UNORDERED_ACCESS};
        run_hop(LAYOUT_COMMON, LAYOUT_SHADER_RESOURCE, &readback_b, "Scenario B (SRV <-> COMMON hop)");
        run_hop(LAYOUT_SHADER_RESOURCE, LAYOUT_UNORDERED_ACCESS, &readback_uav, "Scenario C1 (UAV <-> COMMON hop)");
        run_hop(LAYOUT_UNORDERED_ACCESS, LAYOUT_COMMON, &readback_common, "Scenario C2 (COMMON zero-barrier hop)");

        // Verify Debug Layer recorded 0 CORRUPTION / ERROR / WARNING messages.
        let count = unsafe { info_queue.GetNumStoredMessagesAllowedByRetrievalFilter() };
        let mut issues = Vec::new();
        for i in 0..count {
            let mut len = 0usize;
            if unsafe { info_queue.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                continue;
            }
            let mut buf = vec![0u8; len];
            let msg_ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if unsafe { info_queue.GetMessage(i, Some(msg_ptr), &mut len) }.is_err() {
                continue;
            }
            let msg = unsafe { &*msg_ptr };
            let sev = msg.Severity;
            if matches!(
                sev,
                D3D12_MESSAGE_SEVERITY_CORRUPTION
                    | D3D12_MESSAGE_SEVERITY_ERROR
                    | D3D12_MESSAGE_SEVERITY_WARNING
            ) {
                let text = unsafe {
                    let bytes = std::slice::from_raw_parts(msg.pDescription.cast::<u8>(), msg.DescriptionByteLength);
                    String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or(bytes)).into_owned()
                };
                issues.push(format!("[sev={} id={}] {text}", sev.0, msg.ID.0));
            }
        }
        unsafe { let _ = CloseHandle(event); };
        eprintln!(
            "live_b580_debug_layer_copy_queue_upload_and_copyback_hop: adapter={adapter_name} stored_msgs={count} issues={}",
            issues.len()
        );
        assert!(
            issues.is_empty(),
            "D3D12 Debug Layer reported {} errors/warnings on {adapter_name}:\n{}",
            issues.len(),
            issues.join("\n")
        );
    }

    /// Live D3D12 Debug Layer test for `G3-5`:
    /// 1) Enhanced Barrier `COPY_DEST` -> `COPY_SOURCE` -> `COPY_DEST` ->
    ///    `SHADER_RESOURCE` on a `DIRECT` list (resolved through
    ///    `host::resolve_layouts_for_read_copy` / `barriers::bracket_for_layouts`).
    /// 2) Cross-queue `DIRECT` write -> `COPY` queue write -> `DIRECT` read
    ///    ordering on a reused `DEFAULT` buffer (mirroring `Host::copies_behind_hosts`).
    #[test]
    fn live_b580_debug_layer_copy_dest_bracket_and_cross_queue_write_order() {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        use windows::core::Interface;

        let factory: IDXGIFactory4 = match unsafe { CreateDXGIFactory1() } {
            Ok(f) => f,
            Err(e) => {
                eprintln!("SKIP live_b580_debug_layer_copy_dest_bracket_and_cross_queue_write_order: no DXGI factory ({e})");
                return;
            }
        };
        let mut intel = None;
        for i in 0.. {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
                break;
            };
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.VendorId == 0x8086 && desc.Flags & 2 == 0 {
                let name = String::from_utf16_lossy(
                    desc.Description.split(|&c| c == 0).next().unwrap_or(&desc.Description),
                );
                intel = Some((adapter, name));
                break;
            }
        }
        let Some((adapter, adapter_name)) = intel else {
            eprintln!("SKIP live_b580_debug_layer_copy_dest_bracket_and_cross_queue_write_order: no Intel adapter found");
            return;
        };

        let mut debug: Option<ID3D12Debug> = None;
        if let Err(e) = unsafe { D3D12GetDebugInterface(&mut debug) } {
            eprintln!("SKIP live_b580_debug_layer_copy_dest_bracket_and_cross_queue_write_order: debug layer unavailable ({e})");
            return;
        }
        unsafe { debug.as_ref().unwrap().EnableDebugLayer() };

        let mut device: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }
            .expect("D3D12CreateDevice on Intel adapter");
        let device = device.expect("device");
        let device10: ID3D12Device10 = device.cast().expect("ID3D12Device10");
        let info_queue: ID3D12InfoQueue = device.cast().expect("ID3D12InfoQueue");
        unsafe { info_queue.ClearStoredMessages() };

        let direct_queue: ID3D12CommandQueue = unsafe {
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
        }
        .expect("direct queue");
        let direct_fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("direct fence");
        let (copy_queue, copy_fence) = queue_made(&device).expect("copy queue");

        let direct_alloc: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("direct alloc");
        let direct_list: ID3D12GraphicsCommandList7 = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &direct_alloc, None)
        }
        .expect("direct list");
        unsafe { direct_list.Close() }.expect("close direct");

        let copy_alloc: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY) }.expect("copy alloc");
        let copy_list: ID3D12GraphicsCommandList = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &copy_alloc, None)
        }
        .expect("copy list");
        unsafe { copy_list.Close() }.expect("close copy");

        let event = unsafe { CreateEventW(None, false, false, None) }.expect("event");
        let wait_fence = |fence: &ID3D12Fence, val: u64| unsafe {
            if fence.GetCompletedValue() < val {
                fence.SetEventOnCompletion(val, event).expect("SetEventOnCompletion");
                assert_eq!(WaitForSingleObject(event, 10_000), WAIT_OBJECT_0, "GPU fence timeout");
            }
        };

        let make_buffer = |heap_type: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, size: u64| -> ID3D12Resource {
            let mut res: Option<ID3D12Resource> = None;
            unsafe {
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: size,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    state,
                    None,
                    &mut res,
                )
            }
            .expect("buffer");
            res.unwrap()
        };

        const W: u32 = 16;
        const H: u32 = 4;
        const ROW: u32 = 256;
        let size = (ROW * H) as u64;
        let pat_a: Vec<u8> = (0..size as usize).map(|i| (i as u8).wrapping_mul(3).wrapping_add(1)).collect();
        let pat_b: Vec<u8> = (0..size as usize).map(|i| (i as u8).wrapping_mul(7).wrapping_add(0x5A)).collect();

        let upload_a = make_buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, size);
        let upload_b = make_buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, size);
        let shared_buf = make_buffer(D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, size);
        let readback = make_buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, size);
        let readback_tex = make_buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, size);

        for (buf, pat) in [(&upload_a, &pat_a), (&upload_b, &pat_b)] {
            unsafe {
                let mut ptr = std::ptr::null_mut();
                buf.Map(0, None, Some(&mut ptr)).expect("map upload");
                std::ptr::copy_nonoverlapping(pat.as_ptr(), ptr.cast::<u8>(), pat.len());
                buf.Unmap(0, None);
            }
        }

        // Scenario 1: Enhanced-Barrier texture created in COPY_DEST; resolved
        // via `resolve_layouts_for_read_copy` (with `fallback_layout = SRV`) and
        // bracketed to COPY_SOURCE and back to COPY_DEST, then transitioned to SRV.
        let mut tex: Option<ID3D12Resource> = None;
        unsafe {
            device10.CreateCommittedResource3(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC1 {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: W as u64,
                    Height: H,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                },
                D3D12_BARRIER_LAYOUT_COPY_DEST,
                None,
                None::<&ID3D12ProtectedResourceSession>,
                None,
                &mut tex,
            )
        }
        .expect("tex COPY_DEST");
        let tex = tex.unwrap();
        let host_tex = crate::resource::HostTexture::new_for_test(tex.clone(), crate::barriers::LAYOUT_COPY_DEST);
        let layouts = crate::host::layouts_from_in_list(&host_tex, &[], crate::barriers::LAYOUT_SHADER_RESOURCE);
        assert_eq!(layouts, vec![(crate::barriers::WHOLE, crate::barriers::LAYOUT_COPY_DEST)]);
        let (to_src, back_to_dst) = crate::barriers::bracket_for_layouts(
            &host_tex,
            &layouts,
            crate::barriers::ACCESS_COPY_SOURCE,
        );
        assert_eq!(to_src[0].layout, [crate::barriers::LAYOUT_COPY_DEST, crate::barriers::LAYOUT_COPY_SOURCE]);
        assert_eq!(back_to_dst[0].layout, [crate::barriers::LAYOUT_COPY_SOURCE, crate::barriers::LAYOUT_COPY_DEST]);

        let loc_tex = |t: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(t) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let loc_buf = |b: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(b) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: W,
                        Height: H,
                        Depth: 1,
                        RowPitch: ROW,
                    },
                },
            },
        };

        unsafe {
            direct_alloc.Reset().expect("reset direct alloc 1");
            direct_list.Reset(&direct_alloc, None).expect("reset direct list 1");
            direct_list.CopyTextureRegion(&loc_tex(&tex), 0, 0, 0, &loc_buf(&upload_a), None);
            crate::barriers::record_textures(&direct_list, &to_src);
            direct_list.CopyTextureRegion(&loc_buf(&readback_tex), 0, 0, 0, &loc_tex(&tex), None);
            crate::barriers::record_textures(&direct_list, &back_to_dst);
            crate::barriers::record_textures(&direct_list, &[crate::barriers::Texture {
                sync: [crate::barriers::SYNC_COPY, crate::barriers::SYNC_ALL_SHADING],
                access: [crate::barriers::ACCESS_COPY_DEST, crate::barriers::ACCESS_SHADER_RESOURCE],
                layout: [crate::barriers::LAYOUT_COPY_DEST, crate::barriers::LAYOUT_SHADER_RESOURCE],
                resource: tex.as_raw(),
                sub: crate::barriers::WHOLE,
                flags: 0,
            }]);
            // Scenario 2 step 1: DIRECT writes pattern A into `shared_buf`.
            direct_list.CopyBufferRegion(&shared_buf, 0, &upload_a, 0, size);
            direct_list.Close().expect("close direct list 1");
            direct_queue.ExecuteCommandLists(&[Some(direct_list.cast().unwrap())]);
            direct_queue.Signal(&direct_fence, 1).expect("signal direct 1");

            // Scenario 2 step 2: COPY queue waits behind DIRECT's write before writing pattern B.
            copy_queue.Wait(&direct_fence, 1).expect("copy wait direct 1");
            copy_alloc.Reset().expect("reset copy alloc");
            copy_list.Reset(&copy_alloc, None).expect("reset copy list");
            copy_list.CopyBufferRegion(&shared_buf, 0, &upload_b, 0, size);
            copy_list.Close().expect("close copy list");
            copy_queue.ExecuteCommandLists(&[Some(copy_list.cast().unwrap())]);
            copy_queue.Signal(&copy_fence, 1).expect("signal copy 1");

            // Scenario 2 step 3: DIRECT waits behind COPY queue and reads pattern B back.
            direct_queue.Wait(&copy_fence, 1).expect("direct wait copy 1");
            wait_fence(&direct_fence, 1);
            direct_alloc.Reset().expect("reset direct alloc 2");
            direct_list.Reset(&direct_alloc, None).expect("reset direct list 2");
            direct_list.CopyBufferRegion(&readback, 0, &shared_buf, 0, size);
            direct_list.Close().expect("close direct list 2");
            direct_queue.ExecuteCommandLists(&[Some(direct_list.cast().unwrap())]);
            direct_queue.Signal(&direct_fence, 2).expect("signal direct 2");
        }
        wait_fence(&direct_fence, 2);
        unsafe {
            let mut ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).expect("map readback");
            let got = std::slice::from_raw_parts(ptr.cast::<u8>(), pat_b.len());
            assert_eq!(got, pat_b.as_slice(), "reused buffer must hold pattern B");
            readback.Unmap(0, None);
        }

        let count = unsafe { info_queue.GetNumStoredMessagesAllowedByRetrievalFilter() };
        let mut issues = Vec::new();
        for i in 0..count {
            let mut len = 0usize;
            if unsafe { info_queue.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                continue;
            }
            let mut buf = vec![0u8; len];
            let msg_ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if unsafe { info_queue.GetMessage(i, Some(msg_ptr), &mut len) }.is_err() {
                continue;
            }
            let msg = unsafe { &*msg_ptr };
            if matches!(
                msg.Severity,
                D3D12_MESSAGE_SEVERITY_CORRUPTION
                    | D3D12_MESSAGE_SEVERITY_ERROR
                    | D3D12_MESSAGE_SEVERITY_WARNING
            ) {
                let text = unsafe {
                    let bytes = std::slice::from_raw_parts(msg.pDescription.cast::<u8>(), msg.DescriptionByteLength);
                    String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or(bytes)).into_owned()
                };
                issues.push(format!("[sev={} id={}] {text}", msg.Severity.0, msg.ID.0));
            }
        }
        unsafe { let _ = CloseHandle(event); };
        eprintln!(
            "live_b580_debug_layer_copy_dest_bracket_and_cross_queue_write_order: adapter={adapter_name} stored_msgs={count} issues={}",
            issues.len()
        );
        assert!(
            issues.is_empty(),
            "D3D12 Debug Layer reported {} errors/warnings on {adapter_name}:\n{}",
            issues.len(),
            issues.join("\n")
        );
    }
}
