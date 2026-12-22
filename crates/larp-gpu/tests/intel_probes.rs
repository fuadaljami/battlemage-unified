//! Intel Arc D3D12 driver probes. Standalone: only needs the `windows` / `windows-sys` crates and `dxc.exe`.
//!
//!   $env:PROBE_DXC="C:\path\to\dxc.exe"   # optional: auto-discovers PATH & Windows Kits 10
//!   cargo test --release -p larp-gpu --test intel_probes -- --ignored --nocapture --test-threads=1
//!
//! Opt-in (can TDR or hang the GPU): PROBE_MESH_EI=1, PROBE_ALLOW_HANG=1, PROBE_CLIFF=1
//! PROBE_DEBUG=1 enables the debug layer (correctness pass only; never time with it).
#![cfg(windows)]
#![allow(clippy::missing_safety_doc)]

use std::mem::{ManuallyDrop, align_of, offset_of, size_of};
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

type R<T> = windows::core::Result<T>;
type List = ID3D12GraphicsCommandList;

const N: u32 = 1500; // dispatches / draws
const SLOTS: u32 = 320; // 5 groups x 64 threads
const REPS: usize = 5;

// ---------------------------------------------------------------- shaders
const CS_CHAIN: &str = r#"
cbuffer C : register(b0) { uint iters; uint pad0, pad1, pad2; };
RWByteAddressBuffer u : register(u0);
[numthreads(64,1,1)] void main(uint3 id : SV_DispatchThreadID) {
  uint v = u.Load(id.x * 4);              // non-atomic read-modify-write on purpose:
  uint x = v + id.x;                      // overlap without a barrier loses updates
  [loop] for (uint i = 0; i < iters; ++i) x = x * 1664525u + 1013904223u;
  u.Store(id.x * 4, v + 1 + (x == 0x12345678u ? 1u : 0u));
}"#;

const CS_SCATTER: &str = r#"
ByteAddressBuffer src : register(t0);
ByteAddressBuffer tbl : register(t1);     // {srcOffset, dstOffset} per group
RWByteAddressBuffer dst : register(u0);
[numthreads(64,1,1)] void main(uint3 g : SV_GroupID, uint3 t : SV_GroupThreadID) {
  uint2 e = tbl.Load2(g.x * 8);
  for (uint k = 0; k < 5; ++k) {          // 64 * 5 * 16 B = 5120 B
    uint off = (t.x * 5 + k) * 16;
    dst.Store4(e.y + off, src.Load4(e.x + off));
  }
}"#;

const GFX: &str = r#"
cbuffer C : register(b0) { uint iters; uint pad0, pad1, pad2; };
RWByteAddressBuffer u : register(u0);
struct V { float4 p : SV_Position; };
V tri(uint i) { V o; float2 c = float2((i << 1) & 2, i & 2);
  o.p = float4(c * float2(0.125,-0.125) + float2(-1,1), 0, 1); return o; }
V vs(uint i : SV_VertexID) { return tri(i); }
[outputtopology("triangle")][numthreads(1,1,1)]
void ms(out vertices V v[3], out indices uint3 t[1]) {
  SetMeshOutputCounts(3,1); [unroll] for (uint i=0;i<3;++i) v[i]=tri(i); t[0]=uint3(0,1,2); }
float4 ps(V i) : SV_Target {
#ifdef UAV
  uint a = ((uint)i.p.y * 16 + (uint)i.p.x) % 320 * 4;
  uint v = u.Load(a); uint x = v + a;
  [loop] for (uint k = 0; k < iters; ++k) x = x * 1664525u + 1013904223u;
  u.Store(a, v + 1 + (x == 0x12345678u ? 1u : 0u));
#endif
  return float4(1,0,0,1);
}"#;

const GFX_CCS: &str = r#"
cbuffer C : register(b0) { uint pass_idx; uint pad0, pad1, pad2; };
struct V { float4 p : SV_Position; };
V vs(uint i : SV_VertexID) {
  V o;
  float2 c = float2((i << 1) & 2, i & 2);
  o.p = float4(c * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
  return o;
}
float4 ps(V i) : SV_Target {
  float2 tile = floor(i.p.xy * (1.0 / 32.0)) * (1.0 / 64.0);
  float c = ((pass_idx & 15u) + 1u) * (1.0 / 16.0);
  return float4(tile.x, tile.y, c, 1.0);
}"#;

const CS_CCS_FILL: &str = r#"
cbuffer C : register(b0) { uint pass_idx; uint pad0, pad1, pad2; };
RWTexture2D<float4> tex : register(u0);
[numthreads(8,8,1)] void main(uint3 id : SV_DispatchThreadID) {
  float2 tile = floor(float2(id.xy) * (1.0 / 32.0)) * (1.0 / 64.0);
  float c = ((pass_idx & 15u) + 1u) * (1.0 / 16.0);
  tex[id.xy] = float4(tile.x, tile.y, c, 1.0);
}"#;

fn find_dxc() -> &'static PathBuf {
    static DXC_PATH: OnceLock<PathBuf> = OnceLock::new();
    DXC_PATH.get_or_init(|| {
        if let Some(env_dxc) = std::env::var_os("PROBE_DXC") {
            let p = PathBuf::from(env_dxc);
            if !p.as_os_str().is_empty() {
                return p;
            }
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("dxc.exe");
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        let kits_bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
        if let Ok(entries) = std::fs::read_dir(&kits_bin) {
            let mut candidates: Vec<(Vec<u32>, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let exe = path.join("x64").join("dxc.exe");
                if exe.is_file() {
                    let version: Vec<u32> = entry
                        .file_name()
                        .to_string_lossy()
                        .split('.')
                        .filter_map(|part| part.parse::<u32>().ok())
                        .collect();
                    candidates.push((version, exe));
                }
            }
            candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            if let Some((_, best)) = candidates.into_iter().next() {
                return best;
            }
            let direct = kits_bin.join("x64").join("dxc.exe");
            if direct.is_file() {
                return direct;
            }
        }
        PathBuf::from("dxc.exe")
    })
}

fn dxc(src: &str, entry: &str, profile: &str, defs: &[&str]) -> Vec<u8> {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir();
    let tag = format!("probe_{}_{seq}_{entry}_{profile}_{}", std::process::id(), defs.len());
    let (hlsl, cso) = (dir.join(format!("{tag}.hlsl")), dir.join(format!("{tag}.cso")));
    std::fs::write(&hlsl, src).unwrap();
    let exe = find_dxc();
    let mut c = Command::new(exe);
    c.args(["-T", profile, "-E", entry, "-Fo"]).arg(&cso);
    for d in defs {
        c.args(["-D", d]);
    }
    let st = c.arg(&hlsl).status().unwrap_or_else(|e| {
        panic!(
            "dxc.exe not found at `{}` ({e}); set PROBE_DXC or install Windows 10/11 SDK",
            exe.display()
        )
    });
    let _ = std::fs::remove_file(&hlsl);
    assert!(st.success(), "dxc failed for {entry} ({profile})");
    let bytes = std::fs::read(&cso).unwrap();
    let _ = std::fs::remove_file(&cso);
    bytes
}

// ---------------------------------------------------------------- device
struct Q {
    q: ID3D12CommandQueue,
    ty: D3D12_COMMAND_LIST_TYPE,
    fence: ID3D12Fence,
    value: std::cell::Cell<u64>,
    freq: u64,
}

struct Gpu {
    adapter: IDXGIAdapter3,
    dev: ID3D12Device2,
    direct: Q,
    compute: Q,
    copy: Q,
    event: HANDLE,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

fn queue(dev: &ID3D12Device2, ty: D3D12_COMMAND_LIST_TYPE) -> R<Q> {
    unsafe {
        let q: ID3D12CommandQueue =
            dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: ty, ..Default::default() })?;
        let freq = q.GetTimestampFrequency().unwrap_or(1);
        Ok(Q { fence: dev.CreateFence(0, D3D12_FENCE_FLAG_NONE)?, q, ty, value: 0.into(), freq })
    }
}

impl Gpu {
    fn new() -> R<Self> {
        unsafe {
            if std::env::var_os("PROBE_DEBUG").is_some() {
                let mut d: Option<ID3D12Debug> = None;
                if D3D12GetDebugInterface(&mut d).is_ok()
                    && let Some(debug) = d
                {
                    debug.EnableDebugLayer();
                }
            }
            let f: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let mut pick: Option<IDXGIAdapter3> = None;
            for i in 0.. {
                let Ok(a) = f.EnumAdapterByGpuPreference::<IDXGIAdapter3>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
                else {
                    break;
                };
                let d = a.GetDesc1()?;
                if d.VendorId == 0x8086 {
                    println!("adapter 8086:{:04x}", d.DeviceId);
                    pick = Some(a);
                    break;
                }
            }
            let adapter = pick.expect("no Intel adapter");
            let mut dev: Option<ID3D12Device2> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev)?;
            let dev = dev.unwrap();
            Ok(Gpu {
                direct: queue(&dev, D3D12_COMMAND_LIST_TYPE_DIRECT)?,
                compute: queue(&dev, D3D12_COMMAND_LIST_TYPE_COMPUTE)?,
                copy: queue(&dev, D3D12_COMMAND_LIST_TYPE_COPY)?,
                event: CreateEventW(None, false, false, None)?,
                adapter,
                dev,
            })
        }
    }

    fn buf(&self, size: u64, heap: D3D12_HEAP_TYPE) -> R<ID3D12Resource> {
        let (flags, state) = match heap {
            D3D12_HEAP_TYPE_UPLOAD => (D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ),
            D3D12_HEAP_TYPE_READBACK => (D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST),
            _ => (D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
        };
        let hp = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut r: Option<ID3D12Resource> = None;
        unsafe { self.dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r)? };
        Ok(r.unwrap())
    }

    fn upload<T: Copy>(&self, data: &[T]) -> R<ID3D12Resource> {
        let bytes = std::mem::size_of_val(data);
        let r = self.buf(bytes.max(256) as u64, D3D12_HEAP_TYPE_UPLOAD)?;
        unsafe {
            let mut p = std::ptr::null_mut();
            r.Map(0, None, Some(&mut p))?;
            std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, p as *mut u8, bytes);
            r.Unmap(0, None);
        }
        Ok(r)
    }

    fn open(&self, q: &Q) -> R<(ID3D12CommandAllocator, List)> {
        unsafe {
            let a: ID3D12CommandAllocator = self.dev.CreateCommandAllocator(q.ty)?;
            let l: List = self.dev.CreateCommandList(0, q.ty, &a, None)?;
            Ok((a, l))
        }
    }

    fn wait(&self, q: &Q) -> R<()> {
        unsafe {
            let v = q.value.get() + 1;
            q.value.set(v);
            q.q.Signal(&q.fence, v)?;
            q.fence.SetEventOnCompletion(v, self.event)?;
            let _ = WaitForSingleObject(self.event, 10_000);
            self.dev.GetDeviceRemovedReason()
        }
    }

    fn run(&self, q: &Q, rec: impl FnOnce(&List) -> R<()>) -> R<()> {
        let (_a, l) = self.open(q)?;
        rec(&l)?;
        unsafe {
            l.Close()?;
            q.q.ExecuteCommandLists(&[Some(l.cast()?)]);
        }
        self.wait(q)
    }

    /// GPU microseconds and CPU record microseconds for `body` (median of REPS, 1 warm-up).
    fn time(&self, q: &Q, mut before: impl FnMut() -> R<()>, body: impl Fn(&List) -> R<()>) -> R<(f64, f64)> {
        let copy = q.ty == D3D12_COMMAND_LIST_TYPE_COPY;
        let hd = D3D12_QUERY_HEAP_DESC {
            Type: if copy {
                D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP
            } else {
                D3D12_QUERY_HEAP_TYPE_TIMESTAMP
            },
            Count: 2,
            NodeMask: 0,
        };
        let mut heap: Option<ID3D12QueryHeap> = None;
        unsafe { self.dev.CreateQueryHeap(&hd, &mut heap)? };
        let heap = heap.unwrap();
        let rb = self.buf(256, D3D12_HEAP_TYPE_READBACK)?;
        let (mut gpu, mut cpu) = (Vec::new(), Vec::new());
        for i in 0..=REPS {
            before()?;
            let mut c = 0.0;
            self.run(q, |l| unsafe {
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                let t = Instant::now();
                body(l)?;
                c = t.elapsed().as_secs_f64() * 1e6;
                if !copy {
                    l.ResourceBarrier(&[uav_all()]); // one constant drain before the end stamp
                }
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                l.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &rb, 0);
                Ok(())
            })?;
            let t = read::<u64>(&rb, 2)?;
            if i > 0 {
                gpu.push(t[1].saturating_sub(t[0]) as f64 * 1e6 / q.freq as f64);
                cpu.push(c);
            }
        }
        gpu.sort_by(f64::total_cmp);
        cpu.sort_by(f64::total_cmp);
        Ok((gpu[REPS / 2], cpu[REPS / 2]))
    }

    fn mem(&self) -> (u64, u64, u64) {
        unsafe {
            let mut pm = PROCESS_MEMORY_COUNTERS {
                cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                ..Default::default()
            };
            let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pm, pm.cb);
            let mut v = [0u64; 2];
            for (i, seg) in [DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL]
                .iter()
                .enumerate()
            {
                let mut q = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                let _ = self.adapter.QueryVideoMemoryInfo(0, *seg, &mut q);
                v[i] = q.CurrentUsage;
            }
            (pm.PagefileUsage as u64, v[0], v[1])
        }
    }
}

fn read<T: Copy + Default>(r: &ID3D12Resource, n: usize) -> R<Vec<T>> {
    let mut out = vec![T::default(); n];
    unsafe {
        let mut p = std::ptr::null_mut();
        r.Map(0, None, Some(&mut p))?;
        std::ptr::copy_nonoverlapping(p as *const T, out.as_mut_ptr(), n);
        r.Unmap(0, None);
    }
    Ok(out)
}

fn uav_all() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() }
}

fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: borrowed pointer; barrier does not outlive `resource` and never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

unsafe fn enhanced_compute_barrier(l: &List) {
    let l7: ID3D12GraphicsCommandList7 = l.cast().expect("no enhanced barriers");
    let g = [D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
    }];
    unsafe {
        l7.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr() },
        }]);
    }
}

// b0: 4 constants, u0, t0, t1. One layout for every probe.
fn root_sig(dev: &ID3D12Device2) -> R<ID3D12RootSignature> {
    let root = |ty, reg| D3D12_ROOT_PARAMETER {
        ParameterType: ty,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: reg, RegisterSpace: 0 },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        root(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
        root(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
        root(D3D12_ROOT_PARAMETER_TYPE_SRV, 1),
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: 4, pParameters: params.as_ptr(), ..Default::default() };
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let b = blob.unwrap();
        dev.CreateRootSignature(0, std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()))
    }
}

// b0: 4 constants, u0 descriptor table (for RWTexture2D in Probe 9).
fn root_sig_uav_table(dev: &ID3D12Device2) -> R<ID3D12RootSignature> {
    let ranges = [D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    }];
    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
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
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        ..Default::default()
    };
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let b = blob.unwrap();
        dev.CreateRootSignature(0, std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()))
    }
}

fn code(b: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: b.as_ptr() as _, BytecodeLength: b.len() }
}

fn cs(dev: &ID3D12Device2, rs: &ID3D12RootSignature, b: &[u8]) -> R<ID3D12PipelineState> {
    // SAFETY: `rs` and `b` stay live across `CreateComputePipelineState`; `pRootSignature`
    // is `ManuallyDrop<Option<ID3D12RootSignature>>`, so `transmute_copy` borrows without
    // touching the COM refcount (matching `xess.rs` / `ambient.rs`).
    unsafe {
        let d = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(rs),
            CS: code(b),
            ..Default::default()
        };
        dev.CreateComputePipelineState(&d)
    }
}

fn raster() -> D3D12_RASTERIZER_DESC {
    D3D12_RASTERIZER_DESC { FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, ..Default::default() }
}

fn blend() -> D3D12_BLEND_DESC {
    let mut b = D3D12_BLEND_DESC::default();
    b.RenderTarget[0].RenderTargetWriteMask = 15;
    b
}

fn gfx(dev: &ID3D12Device2, rs: &ID3D12RootSignature, vs: &[u8], ps: &[u8]) -> R<ID3D12PipelineState> {
    // SAFETY: `rs`, `vs`, `ps` stay live across `CreateGraphicsPipelineState`; `pRootSignature`
    // is `ManuallyDrop`, so `transmute_copy` borrows without AddRef/Release.
    unsafe {
        let mut d = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(rs),
            VS: code(vs),
            PS: code(ps),
            BlendState: blend(),
            SampleMask: u32::MAX,
            RasterizerState: raster(),
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        d.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        dev.CreateGraphicsPipelineState(&d)
    }
}

/// D3D12 pipeline state stream subobject (`CD3DX12_PIPELINE_STATE_STREAM_SUBOBJECT`):
/// pointer-aligned (`align(8)` on x64), with the 4-byte `D3D12_PIPELINE_STATE_SUBOBJECT_TYPE`
/// tag followed by `T` at `T`'s natural alignment (offset 8 for pointer/bytecode, offset 4 for
/// 4-byte-aligned structs, matching `crates/larp-gpu/src/pipeline/host.rs`).
#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

#[repr(C)]
struct MeshStream {
    rs: Sub<*mut core::ffi::c_void>,
    ms: Sub<D3D12_SHADER_BYTECODE>,
    ps: Sub<D3D12_SHADER_BYTECODE>,
    rt: Sub<D3D12_RT_FORMAT_ARRAY>,
    raster: Sub<D3D12_RASTERIZER_DESC>,
    blend: Sub<D3D12_BLEND_DESC>,
}

// Compile-time verification of x64 D3D12_PIPELINE_STATE_STREAM_DESC subobject ABI layout.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE>() == 4);
    assert!(align_of::<MeshStream>() == 8);
    assert!(size_of::<MeshStream>().is_multiple_of(8));
    assert!(offset_of!(Sub<*mut core::ffi::c_void>, 1) == 8);
    assert!(offset_of!(Sub<D3D12_SHADER_BYTECODE>, 1) == 8);
    assert!(offset_of!(Sub<D3D12_RT_FORMAT_ARRAY>, 1) == 4);
    assert!(offset_of!(Sub<D3D12_RASTERIZER_DESC>, 1) == 4);
    assert!(offset_of!(Sub<D3D12_BLEND_DESC>, 1) == 4);
    assert!(offset_of!(MeshStream, rs).is_multiple_of(8));
    assert!(offset_of!(MeshStream, ms).is_multiple_of(8));
    assert!(offset_of!(MeshStream, ps).is_multiple_of(8));
    assert!(offset_of!(MeshStream, rt).is_multiple_of(8));
    assert!(offset_of!(MeshStream, raster).is_multiple_of(8));
    assert!(offset_of!(MeshStream, blend).is_multiple_of(8));
};

fn mesh(dev: &ID3D12Device2, rs: &ID3D12RootSignature, ms: &[u8], ps: &[u8]) -> R<ID3D12PipelineState> {
    let mut rt = D3D12_RT_FORMAT_ARRAY { NumRenderTargets: 1, ..Default::default() };
    rt.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    let mut s = MeshStream {
        rs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, rs.as_raw()),
        ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, code(ms)),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, code(ps)),
        rt: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, rt),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster()),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend()),
    };
    let d = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<MeshStream>(),
        pPipelineStateSubobjectStream: &mut s as *mut _ as _,
    };
    unsafe { dev.CreatePipelineState(&d) }
}

fn signature(dev: &ID3D12Device2, ty: D3D12_INDIRECT_ARGUMENT_TYPE, stride: u32) -> R<ID3D12CommandSignature> {
    let a = [D3D12_INDIRECT_ARGUMENT_DESC { Type: ty, ..Default::default() }];
    let d = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: stride,
        NumArgumentDescs: 1,
        pArgumentDescs: a.as_ptr(),
        NodeMask: 0,
    };
    let mut s: Option<ID3D12CommandSignature> = None;
    unsafe { dev.CreateCommandSignature(&d, None::<&ID3D12RootSignature>, &mut s)? };
    Ok(s.unwrap())
}

#[derive(Clone, Copy, PartialEq)]
enum Bar {
    None,
    Legacy,
    Enhanced,
}

#[derive(Clone, Copy)]
enum Issue {
    Direct,
    Indirect1,
    IndirectN,
}

// ---------------------------------------------------------------- probes 1 + 2
fn probe_dispatch(g: &Gpu, q: &Q, label: &str, rs: &ID3D12RootSignature) -> R<()> {
    let pso = cs(&g.dev, rs, &dxc(CS_CHAIN, "main", "cs_6_0", &[]))?;
    let sig = signature(&g.dev, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12)?;
    let args = g.upload(&vec![[5u32, 1, 1]; N as usize])?; // 12-byte stride
    let uav = g.buf(N as u64 * 4096, D3D12_HEAP_TYPE_DEFAULT)?;
    let zero = g.upload(&vec![0u8; SLOTS as usize * 4])?;
    let rb = g.buf(SLOTS as u64 * 4, D3D12_HEAP_TYPE_READBACK)?;
    let enhanced = unsafe {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        g.dev
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                &mut o as *mut _ as _,
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
            .is_ok()
            && o.EnhancedBarriersSupported.as_bool()
    };
    for iters in [64u32, 4096] {
        println!("\n[{label}] {N} x Dispatch(5,1,1), iters={iters}");
        println!("  {:<30}{:>10}{:>10}{:>12}{:>14}", "variant", "GPU us/op", "CPU us/op", "vs serial", "final count");
        let cases = [
            ("A0 direct + UAV barrier", Issue::Direct, Bar::Legacy, false),
            ("A  direct, no barrier", Issue::Direct, Bar::None, false),
            ("A2 direct, distinct UAVs", Issue::Direct, Bar::None, true),
            ("B  EI count=1, no barrier", Issue::Indirect1, Bar::None, false),
            ("B0 EI count=1 + UAV barrier", Issue::Indirect1, Bar::Legacy, false),
            ("B1 EI count=1 + enhanced", Issue::Indirect1, Bar::Enhanced, false),
            ("C  EI count=N, no barrier", Issue::IndirectN, Bar::None, false),
        ];
        let mut serial = 0.0;
        for (name, issue, bar, distinct) in cases {
            if bar == Bar::Enhanced && !enhanced {
                continue;
            }
            let clear = || {
                g.run(&g.direct, |l| unsafe {
                    l.CopyBufferRegion(&uav, 0, &zero, 0, SLOTS as u64 * 4);
                    Ok(())
                })
            };
            let (gpu, cpu) = g.time(q, clear, |l| unsafe {
                l.SetComputeRootSignature(rs);
                l.SetPipelineState(&pso);
                l.SetComputeRoot32BitConstant(0, iters, 0);
                let va = uav.GetGPUVirtualAddress();
                l.SetComputeRootUnorderedAccessView(1, va);
                if let Issue::IndirectN = issue {
                    l.ExecuteIndirect(&sig, N, &args, 0, None::<&ID3D12Resource>, 0);
                    return Ok(());
                }
                for i in 0..N as u64 {
                    if distinct {
                        l.SetComputeRootUnorderedAccessView(1, va + i * 4096);
                    }
                    match issue {
                        Issue::Direct => l.Dispatch(5, 1, 1),
                        _ => l.ExecuteIndirect(&sig, 1, &args, i * 12, None::<&ID3D12Resource>, 0),
                    }
                    match bar {
                        Bar::None => {}
                        Bar::Legacy => l.ResourceBarrier(&[uav_all()]),
                        Bar::Enhanced => enhanced_compute_barrier(l),
                    }
                }
                Ok(())
            })?;
            if bar == Bar::Legacy && matches!(issue, Issue::Direct) {
                serial = gpu;
            }
            let count = if distinct {
                "n/a".to_string()
            } else {
                g.run(&g.direct, |l| unsafe {
                    l.CopyBufferRegion(&rb, 0, &uav, 0, SLOTS as u64 * 4);
                    Ok(())
                })?;
                let v = read::<u32>(&rb, SLOTS as usize)?;
                format!("{}..{}", v.iter().min().unwrap(), v.iter().max().unwrap())
            };
            if bar != Bar::None {
                assert_eq!(count, format!("{N}..{N}"), "BARRIER DID NOT ORDER: {name}");
            }
            println!(
                "  {name:<30}{:>10.2}{:>10.3}{:>11.1}x{:>14}",
                gpu / N as f64,
                cpu / N as f64,
                serial / gpu,
                count
            );
        }
    }
    println!("  SHIP if B overlaps >=4x better than A at iters=64 AND B0/B1 count == {N}.");
    println!("  A final count == {N} and speed ~= A0 means the driver serializes direct Dispatch.");
    println!("  Batch with count=N only if C is >=20% under B.");
    Ok(())
}

// ---------------------------------------------------------------- probes 3, 4, 6
struct Raster {
    _rt: ID3D12Resource,
    rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
    _heap: ID3D12DescriptorHeap,
}

fn render_target(g: &Gpu) -> R<Raster> {
    unsafe {
        let hp = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut rt: Option<ID3D12Resource> = None;
        g.dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            None,
            &mut rt,
        )?;
        let rt = rt.unwrap();
        let heap: ID3D12DescriptorHeap = g.dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: 1,
            ..Default::default()
        })?;
        let rtv = heap.GetCPUDescriptorHandleForHeapStart();
        g.dev.CreateRenderTargetView(&rt, None, rtv);
        Ok(Raster { _rt: rt, rtv, _heap: heap })
    }
}

unsafe fn gfx_state(l: &List, rs: &ID3D12RootSignature, r: &Raster, uav: u64, iters: u32) {
    unsafe {
        l.SetGraphicsRootSignature(rs);
        l.SetGraphicsRoot32BitConstant(0, iters, 0);
        l.SetGraphicsRootUnorderedAccessView(1, uav);
        l.OMSetRenderTargets(1, Some(&r.rtv), false, None);
        l.RSSetViewports(&[D3D12_VIEWPORT { Width: 256.0, Height: 256.0, MaxDepth: 1.0, ..Default::default() }]);
        l.RSSetScissorRects(&[RECT { left: 0, top: 0, right: 256, bottom: 256 }]);
        l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    }
}

fn probe_draw(g: &Gpu, rs: &ID3D12RootSignature) -> R<()> {
    let r = render_target(g)?;
    let vs = dxc(GFX, "vs", "vs_6_0", &[]);
    let uav = g.buf(65536, D3D12_HEAP_TYPE_DEFAULT)?;
    let ib = g.upload(&[0u32, 1, 2])?;
    let ibv = D3D12_INDEX_BUFFER_VIEW {
        BufferLocation: unsafe { ib.GetGPUVirtualAddress() },
        SizeInBytes: 12,
        Format: DXGI_FORMAT_R32_UINT,
    };
    let args = g.upload(&vec![[3u32, 1, 0, 0, 0]; N as usize])?;
    let sig = signature(&g.dev, D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED, 20)?;
    for (label, defs, iters) in [("PS no UAV", &[][..], 0u32), ("PS with UAV", &["UAV"][..], 512)] {
        let pso = gfx(&g.dev, rs, &vs, &dxc(GFX, "ps", "ps_6_0", defs))?;
        println!("\n[probe 3] {N} indexed draws, {label}");
        let arms = [
            ("A0 direct+barrier", Issue::Direct, true),
            ("A direct", Issue::Direct, false),
            ("B EI count=1", Issue::Indirect1, false),
            ("C EI count=N", Issue::IndirectN, false),
        ];
        for (name, issue, bar) in arms {
            let (gpu, cpu) = g.time(
                &g.direct,
                || Ok(()),
                |l| unsafe {
                    gfx_state(l, rs, &r, uav.GetGPUVirtualAddress(), iters);
                    l.SetPipelineState(&pso);
                    l.IASetIndexBuffer(Some(&ibv));
                    match issue {
                        Issue::IndirectN => l.ExecuteIndirect(&sig, N, &args, 0, None::<&ID3D12Resource>, 0),
                        Issue::Direct => {
                            for _ in 0..N {
                                l.DrawIndexedInstanced(3, 1, 0, 0, 0);
                                if bar {
                                    l.ResourceBarrier(&[uav_all()]);
                                }
                            }
                        }
                        Issue::Indirect1 => {
                            for i in 0..N as u64 {
                                l.ExecuteIndirect(&sig, 1, &args, i * 20, None::<&ID3D12Resource>, 0);
                            }
                        }
                    }
                    Ok(())
                },
            )?;
            println!("  {name:<18} GPU {:>7.3} us/draw  CPU {:>6.3} us/draw", gpu / N as f64, cpu / N as f64);
        }
    }
    println!("  CHANGE only if A/B >= 2.0 (GPU) and A-B >= 1 us/draw (>=5 ms at 5,000 draws).");
    Ok(())
}

fn mesh_tier(g: &Gpu) -> bool {
    unsafe {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        g.dev
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                &mut o as *mut _ as _,
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS7>() as u32,
            )
            .is_ok()
            && o.MeshShaderTier.0 > 0
    }
}

fn probe_mesh_and_rest(g: &Gpu, rs: &ID3D12RootSignature) -> R<()> {
    if !mesh_tier(g) {
        println!("\n[probe 4/6] no mesh shaders, skipped");
        return Ok(());
    }
    let r = render_target(g)?;
    let ps = dxc(GFX, "ps", "ps_6_0", &[]);
    let mpso = mesh(&g.dev, rs, &dxc(GFX, "ms", "ms_6_5", &[]), &ps)?;
    let dummy = gfx(&g.dev, rs, &dxc(GFX, "vs", "vs_6_0", &[]), &ps)?;
    let cpso = cs(&g.dev, rs, &dxc(CS_CHAIN, "main", "cs_6_0", &[]))?;
    let uav = g.buf(65536, D3D12_HEAP_TYPE_DEFAULT)?;
    let sig = signature(&g.dev, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH, 12)?;
    let args = g.upload(&vec![[1u32, 1, 1]; N as usize])?;

    println!("\n[probe 4] {N} x DispatchMesh(1,1,1)");
    let ei = std::env::var_os("PROBE_MESH_EI").is_some();
    for indirect in [false, true] {
        if indirect && !ei {
            println!("  B skipped (set PROBE_MESH_EI=1; a fork reports page faults on Xe2)");
            continue;
        }
        let (gpu, cpu) = g.time(
            &g.direct,
            || Ok(()),
            |l| unsafe {
                gfx_state(l, rs, &r, uav.GetGPUVirtualAddress(), 0);
                l.SetPipelineState(&mpso);
                let l6: ID3D12GraphicsCommandList6 = l.cast()?;
                for i in 0..N as u64 {
                    if indirect {
                        l.ExecuteIndirect(&sig, 1, &args, i * 12, None::<&ID3D12Resource>, 0);
                    } else {
                        l6.DispatchMesh(1, 1, 1);
                    }
                }
                Ok(())
            },
        )?;
        println!(
            "  {} GPU {:>7.3} us/op  CPU {:>6.3} us/op",
            if indirect { "B EI " } else { "A dir" },
            gpu / N as f64,
            cpu / N as f64
        );
    }
    println!("  CHANGE only if B < 0.5 x A AND a 30-min soak with EI mesh is clean.");

    const M: u32 = 200;
    println!("\n[probe 6] {M} x (mesh draw -> compute dispatch), with/without dummy VS PSO between");
    let hang_ok = std::env::var_os("PROBE_ALLOW_HANG").is_some();
    for rest in [true, false] {
        if !rest && !hang_ok {
            println!("  no-rest arm skipped (set PROBE_ALLOW_HANG=1; #2246 hang risk)");
            continue;
        }
        let (gpu, cpu) = g.time(
            &g.direct,
            || Ok(()),
            |l| unsafe {
                gfx_state(l, rs, &r, uav.GetGPUVirtualAddress(), 0);
                l.SetComputeRootSignature(rs);
                l.SetComputeRoot32BitConstant(0, 8, 0);
                l.SetComputeRootUnorderedAccessView(1, uav.GetGPUVirtualAddress());
                let l6: ID3D12GraphicsCommandList6 = l.cast()?;
                for _ in 0..M {
                    l.SetPipelineState(&mpso);
                    l6.DispatchMesh(1, 1, 1);
                    if rest {
                        l.SetPipelineState(&dummy);
                    }
                    l.SetPipelineState(&cpso);
                    l.Dispatch(1, 1, 1);
                }
                Ok(())
            },
        )?;
        println!("  rest={rest:<5} GPU {:>8.2} us/batch  CPU {:>6.3} us/batch", gpu / M as f64, cpu / M as f64);
    }
    println!("  NARROW the rest (do not remove) if delta x transitions/frame >= 0.3 ms.");
    Ok(())
}

// ---------------------------------------------------------------- probe 5
fn probe_copy(g: &Gpu, rs: &ID3D12RootSignature) -> R<()> {
    const C: u32 = 6000;
    const LEN: u64 = 5120; // ~30 MB per "frame"
    const DST_BYTES: u64 = C as u64 * 8192;
    const ZERO_CHUNK: usize = 1024 * 1024;
    let data: Vec<u32> = (0..C as u64 * LEN / 4).map(|i| i as u32).collect();
    let src = g.upload(&data)?;
    let dst = g.buf(DST_BYTES, D3D12_HEAP_TYPE_DEFAULT)?;
    let zero = g.upload(&vec![0u8; ZERO_CHUNK])?;
    let rb = g.buf(256, D3D12_HEAP_TYPE_READBACK)?;
    // Scattered but non-overlapping destinations (4999 is coprime with 6000).
    let table: Vec<[u32; 2]> = (0..C).map(|i| [i * LEN as u32, (i * 4999 % C) * 8192]).collect();
    let tbl = g.upload(&table)?;
    let pso = cs(&g.dev, rs, &dxc(CS_SCATTER, "main", "cs_6_0", &[]))?;
    let clear_dst = || -> R<()> {
        g.run(&g.direct, |l| unsafe {
            let mut off = 0u64;
            while off < DST_BYTES {
                let n = (DST_BYTES - off).min(ZERO_CHUNK as u64);
                l.CopyBufferRegion(&dst, off, &zero, 0, n);
                off += n;
            }
            Ok(())
        })
    };
    let verify_scattered = |arm: &str| -> R<()> {
        for &idx in &[1usize, (C - 1) as usize] {
            let src_off = table[idx][0] as u64;
            let dst_off = table[idx][1] as u64;
            g.run(&g.direct, |l| unsafe {
                l.CopyBufferRegion(&rb, 0, &dst, dst_off, 16);
                l.CopyBufferRegion(&rb, 16, &dst, dst_off + LEN - 16, 16);
                Ok(())
            })?;
            let got = read::<u32>(&rb, 8)?;
            let want_first = (src_off / 4) as u32;
            let want_last = ((src_off + LEN - 4) / 4) as u32;
            assert_eq!(got[0], want_first, "{arm}: entry {idx} first dword mismatch");
            assert_eq!(got[7], want_last, "{arm}: entry {idx} last dword mismatch");
        }
        Ok(())
    };
    let copies = |l: &List| -> R<()> {
        for e in &table {
            unsafe { l.CopyBufferRegion(&dst, e[1] as u64, &src, e[0] as u64, LEN) };
        }
        Ok(())
    };
    println!("\n[probe 5] {C} x CopyBufferRegion({LEN} B)");
    let show = |n: &str, (gpu, cpu): (f64, f64)| println!("  {n:<26} GPU {:>8.0} us  CPU record {:>7.0} us", gpu, cpu);
    let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
    let copy_ts = unsafe {
        g.dev
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS3,
                &mut o as *mut _ as _,
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
            )
            .is_ok()
    } && o.CopyQueueTimestampQueriesSupported.as_bool();
    if copy_ts {
        show("A COPY queue", g.time(&g.copy, clear_dst, copies)?);
        verify_scattered("A COPY queue")?;
    }
    show("B DIRECT queue", g.time(&g.direct, clear_dst, copies)?);
    verify_scattered("B DIRECT queue")?;
    show(
        "C one compute scatter",
        g.time(&g.direct, clear_dst, |l| unsafe {
            l.SetComputeRootSignature(rs);
            l.SetPipelineState(&pso);
            l.SetComputeRootShaderResourceView(2, src.GetGPUVirtualAddress());
            l.SetComputeRootShaderResourceView(3, tbl.GetGPUVirtualAddress());
            l.SetComputeRootUnorderedAccessView(1, dst.GetGPUVirtualAddress());
            l.Dispatch(C, 1, 1);
            Ok(())
        })?,
    );
    verify_scattered("C one compute scatter")?;
    if copy_ts {
        show(
            "D 1 contiguous copy (floor)",
            g.time(&g.copy, clear_dst, |l| unsafe {
                l.CopyBufferRegion(&dst, 0, &src, 0, C as u64 * LEN);
                Ok(())
            })?,
        );
        g.run(&g.direct, |l| unsafe {
            l.CopyBufferRegion(&rb, 0, &dst, table[1][0] as u64, 16);
            Ok(())
        })?;
        assert_eq!(read::<u32>(&rb, 1)?[0], table[1][0] / 4, "D contiguous copy wrote the wrong bytes");
    }
    println!("  SWITCH to scatter if (A - C) GPU >= 1500 us AND in-game copy_wait >= 1 ms.");
    Ok(())
}

// ---------------------------------------------------------------- probe 7
fn probe_ecl(g: &Gpu, rs: &ID3D12RootSignature) -> R<()> {
    const L: usize = 32;
    let pso = cs(&g.dev, rs, &dxc(CS_CHAIN, "main", "cs_6_0", &[]))?;
    let uav = g.buf(65536, D3D12_HEAP_TYPE_DEFAULT)?;
    let mut heap: Option<ID3D12QueryHeap> = None;
    unsafe {
        g.dev.CreateQueryHeap(
            &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
            &mut heap,
        )?;
    }
    let heap = heap.unwrap();
    let rb = g.buf(256, D3D12_HEAP_TYPE_READBACK)?;
    let q = &g.direct;
    let mut allocs = Vec::new();
    let mut lists = Vec::new();
    for i in 0..L {
        let (a, l) = g.open(q)?;
        unsafe {
            if i == 0 {
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            }
            l.SetComputeRootSignature(rs);
            l.SetPipelineState(&pso);
            l.SetComputeRoot32BitConstant(0, 64, 0);
            l.SetComputeRootUnorderedAccessView(1, uav.GetGPUVirtualAddress());
            l.Dispatch(5, 1, 1);
            l.ResourceBarrier(&[uav_all()]);
            if i == L - 1 {
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                l.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &rb, 0);
            }
            l.Close()?;
            lists.push(Some(l.cast::<ID3D12CommandList>()?));
        }
        allocs.push(a);
    }
    println!("\n[probe 7] {L} closed lists");
    for (name, chunk, signal) in [
        ("A 1 list per ECL", 1, false),
        ("B 1 per ECL + Signal", 1, true),
        ("C one ECL of 32", L, false),
    ] {
        let (mut gpu, mut cpu) = (Vec::new(), Vec::new());
        for i in 0..=REPS {
            let t = Instant::now();
            for c in lists.chunks(chunk) {
                unsafe {
                    q.q.ExecuteCommandLists(c);
                    if signal {
                        let v = q.value.get() + 1;
                        q.value.set(v);
                        q.q.Signal(&q.fence, v)?;
                    }
                }
            }
            let cp = t.elapsed().as_secs_f64() * 1e6;
            g.wait(q)?;
            let ts = read::<u64>(&rb, 2)?;
            if i > 0 {
                gpu.push(ts[1].saturating_sub(ts[0]) as f64 * 1e6 / q.freq as f64);
                cpu.push(cp);
            }
        }
        gpu.sort_by(f64::total_cmp);
        cpu.sort_by(f64::total_cmp);
        println!("  {name:<22} GPU span {:>8.1} us  CPU submit {:>7.1} us", gpu[REPS / 2], cpu[REPS / 2]);
    }
    let _keep_allocs = allocs;
    println!("  BATCH if (A - C)/31 >= 20 us per boundary (x50 boundaries = >=1 ms/frame).");
    Ok(())
}

// ---------------------------------------------------------------- probe 8
fn probe_bytes_and_cliff(g: &Gpu, rs: &ID3D12RootSignature) -> R<()> {
    let pso = cs(&g.dev, rs, &dxc(CS_CHAIN, "main", "cs_6_0", &[]))?;
    let sig = signature(&g.dev, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12)?;
    let args = g.upload(&[[1u32, 1, 1]])?;
    let uav = g.buf(65536, D3D12_HEAP_TYPE_DEFAULT)?;
    let record = |l: &List, k: u32, indirect: bool, churn: bool| unsafe {
        l.SetComputeRootSignature(rs);
        l.SetPipelineState(&pso);
        l.SetComputeRootUnorderedAccessView(1, uav.GetGPUVirtualAddress());
        for i in 0..k {
            if churn {
                l.SetComputeRoot32BitConstants(0, 4, [1u32, i, i, i].as_ptr() as _, 0);
            }
            if indirect {
                l.ExecuteIndirect(&sig, 1, &args, 0, None::<&ID3D12Resource>, 0);
            } else {
                l.Dispatch(1, 1, 1);
            }
        }
    };
    println!("\n[probe 8a] driver memory per allocator vs ops recorded (128 fresh allocators per point)");
    for (name, indirect, churn) in [
        ("direct", false, false),
        ("EI", true, false),
        ("direct+consts", false, true),
        ("EI+consts", true, true),
    ] {
        let mut keep = Vec::new(); // never released, so the driver cannot recycle chunks between points
        print!("  {name:<14}");
        for k in [32u32, 128, 192, 256, 320, 384, 448, 512, 640, 768] {
            let before = g.mem();
            for _ in 0..128 {
                let (a, l) = g.open(&g.direct)?;
                record(&l, k, indirect, churn);
                unsafe { l.Close()? };
                keep.push((a, l));
            }
            let after = g.mem();
            let d = (after.0 as i64 - before.0 as i64) + (after.1 as i64 - before.1 as i64);
            print!(" {k}:{}K", d / 128 / 1024);
        }
        println!();
    }
    println!("  A step of ~64K between adjacent points marks a new chunk: bytes/op ~= 65536 / K_step.");
    println!("  LOWER the per-unit charge or unit cap if EI bytes/op > 340.");

    if std::env::var_os("PROBE_CLIFF").is_none() {
        println!("[probe 8b] skipped (set PROBE_CLIFF=1; may TDR). A pass would NOT prove safety.");
        return Ok(());
    }
    for release in [false, true] {
        let q = &g.direct;
        let mut ring: Vec<(ID3D12CommandAllocator, List)> = Vec::new();
        for _ in 0..3 {
            let (a, l) = g.open(q)?;
            unsafe { l.Close()? };
            ring.push((a, l));
        }
        let mut retire = [0u64; 3]; // fence value that frees each slot; two siblings stay in flight
        for it in 0..300 {
            let s = it % 3;
            unsafe {
                if q.fence.GetCompletedValue() < retire[s] {
                    q.fence.SetEventOnCompletion(retire[s], g.event)?;
                    let _ = WaitForSingleObject(g.event, 10_000);
                }
            }
            if release {
                let (a, l) = g.open(q)?;
                unsafe { l.Close()? };
                ring[s] = (a, l); // Release() of a fence-retired pair while siblings run
            }
            let (a, l) = &ring[s];
            unsafe {
                a.Reset()?;
                l.Reset(a, None)?;
            }
            record(l, if it % 2 == 0 { 2000 } else { 300 }, true, true);
            unsafe {
                l.Close()?;
                q.q.ExecuteCommandLists(&[Some(l.cast()?)]);
                let v = q.value.get() + 1;
                q.value.set(v);
                q.q.Signal(&q.fence, v)?;
                retire[s] = v;
                g.dev.GetDeviceRemovedReason()?;
            }
        }
        g.wait(q)?;
        println!(
            "  {} : 300 iterations, device OK",
            if release { "Release + recreate" } else { "Reset after fence" }
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- probe 9
fn probe_ccs_bandwidth(g: &Gpu, rs: &ID3D12RootSignature) -> R<()> {
    const W: u32 = 2048;
    const H: u32 = 2048;
    const PASSES: u32 = 32;
    const TEX_BYTES: f64 = (W as f64) * (H as f64) * 4.0; // 16 MiB RGBA8
    // Each pass writes `tex_a` (1x) then CopyResource `tex_a -> tex_b` (read 1x + write 1x) = 3x surface bytes.
    const LOGICAL_BYTES_PER_PASS: f64 = TEX_BYTES * 3.0;
    const TOTAL_LOGICAL_BYTES: f64 = LOGICAL_BYTES_PER_PASS * (PASSES as f64);

    let rt_pso = gfx(
        &g.dev,
        rs,
        &dxc(GFX_CCS, "vs", "vs_6_0", &[]),
        &dxc(GFX_CCS, "ps", "ps_6_0", &[]),
    )?;
    let uav_rs = root_sig_uav_table(&g.dev)?;
    let uav_pso = cs(&g.dev, &uav_rs, &dxc(CS_CCS_FILL, "main", "cs_6_0", &[]))?;
    let rb = g.buf(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT as u64, D3D12_HEAP_TYPE_READBACK)?;

    let make_tex = |flags: D3D12_RESOURCE_FLAGS, init_state: D3D12_RESOURCE_STATES| -> R<ID3D12Resource> {
        let hp = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: W as u64,
            Height: H,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
            ..Default::default()
        };
        let mut r: Option<ID3D12Resource> = None;
        unsafe { g.dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, init_state, None, &mut r)? };
        Ok(r.unwrap())
    };

    let verify_top_left = |tex_b: &ID3D12Resource, label: &str| -> R<()> {
        g.run(&g.direct, |l| unsafe {
            l.ResourceBarrier(&[transition(
                tex_b,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&rb),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: 1,
                            Height: 1,
                            Depth: 1,
                            RowPitch: D3D12_TEXTURE_DATA_PITCH_ALIGNMENT,
                        },
                    },
                },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(tex_b),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src_box = D3D12_BOX { left: 0, top: 0, front: 0, right: 1, bottom: 1, back: 1 };
            l.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, Some(&src_box));
            l.ResourceBarrier(&[transition(
                tex_b,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            Ok(())
        })?;
        // Final pass_idx = PASSES - 1 = 31 -> ((31 & 15) + 1) / 16 = 1.0 -> RGBA8 = [0, 0, 255, 255].
        let px = read::<u8>(&rb, 4)?;
        assert_eq!(&px[..4], &[0, 0, 255, 255], "probe 9 ({label}): top-left pixel mismatch");
        Ok(())
    };

    let base_flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    let modes = [
        ("without SIMULTANEOUS_ACCESS (CCS on)", base_flags),
        ("with    SIMULTANEOUS_ACCESS (CCS off)", base_flags | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS),
    ];

    println!(
        "\n[probe 9] Xe2 CCS bandwidth ({W}x{H} RGBA8, {PASSES} passes x {:.0} MiB logical/pass)",
        LOGICAL_BYTES_PER_PASS / (1024.0 * 1024.0)
    );

    // 9a: Render-Target draw fill + CopyResource
    println!("  [9a] RT fill + CopyResource");
    let mut rt_results = [(0.0f64, 0.0f64); 2];
    for (idx, (label, flags)) in modes.iter().enumerate() {
        let tex_a = make_tex(*flags, D3D12_RESOURCE_STATE_RENDER_TARGET)?;
        let tex_b = make_tex(*flags, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let rtv_heap: ID3D12DescriptorHeap = unsafe {
            g.dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })?
        };
        let rtv = unsafe { rtv_heap.GetCPUDescriptorHandleForHeapStart() };
        unsafe { g.dev.CreateRenderTargetView(&tex_a, None, rtv) };

        let (gpu_us, _cpu_us) = g.time(
            &g.direct,
            || Ok(()),
            |l| unsafe {
                l.SetGraphicsRootSignature(rs);
                l.SetPipelineState(&rt_pso);
                l.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: W as f32,
                    Height: H as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                l.RSSetScissorRects(&[RECT { left: 0, top: 0, right: W as i32, bottom: H as i32 }]);
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                for p in 0..PASSES {
                    l.OMSetRenderTargets(1, Some(&rtv), false, None);
                    l.SetGraphicsRoot32BitConstant(0, p, 0);
                    l.DrawInstanced(3, 1, 0, 0);
                    l.ResourceBarrier(&[transition(
                        &tex_a,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    l.CopyResource(&tex_b, &tex_a);
                    l.ResourceBarrier(&[transition(
                        &tex_a,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                    )]);
                }
                Ok(())
            },
        )?;
        verify_top_left(&tex_b, label)?;
        let us_per_pass = gpu_us / PASSES as f64;
        let gb_per_s = if gpu_us > 0.0 { TOTAL_LOGICAL_BYTES / (gpu_us * 1e3) } else { 0.0 };
        rt_results[idx] = (us_per_pass, gb_per_s);
        println!("    {label:<38} {:>7.1} us/pass  {:>7.1} GB/s", us_per_pass, gb_per_s);
    }
    let rt_us_delta = rt_results[1].0 - rt_results[0].0;
    let rt_gb_delta = rt_results[1].1 - rt_results[0].1;
    let rt_ratio = if rt_results[0].0 > 0.0 { rt_results[1].0 / rt_results[0].0 } else { 0.0 };
    println!(
        "    delta (with - without): {:>+7.1} us/pass  {:>+7.1} GB/s  ({:.2}x time)",
        rt_us_delta, rt_gb_delta, rt_ratio
    );

    // 9b: Compute UAV fill + CopyResource
    println!("  [9b] UAV compute fill + CopyResource");
    let mut uav_results = [(0.0f64, 0.0f64); 2];
    for (idx, (label, flags)) in modes.iter().enumerate() {
        let tex_a = make_tex(*flags, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        let tex_b = make_tex(*flags, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let uav_heap: ID3D12DescriptorHeap = unsafe {
            g.dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?
        };
        let uav_cpu = unsafe { uav_heap.GetCPUDescriptorHandleForHeapStart() };
        let uav_gpu = unsafe { uav_heap.GetGPUDescriptorHandleForHeapStart() };
        unsafe { g.dev.CreateUnorderedAccessView(&tex_a, None, None, uav_cpu) };

        let (gpu_us, _cpu_us) = g.time(
            &g.direct,
            || Ok(()),
            |l| unsafe {
                l.SetDescriptorHeaps(&[Some(uav_heap.clone())]);
                l.SetComputeRootSignature(&uav_rs);
                l.SetPipelineState(&uav_pso);
                l.SetComputeRootDescriptorTable(1, uav_gpu);
                for p in 0..PASSES {
                    l.SetComputeRoot32BitConstant(0, p, 0);
                    l.Dispatch(W / 8, H / 8, 1);
                    l.ResourceBarrier(&[transition(
                        &tex_a,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    l.CopyResource(&tex_b, &tex_a);
                    l.ResourceBarrier(&[transition(
                        &tex_a,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    )]);
                }
                Ok(())
            },
        )?;
        verify_top_left(&tex_b, label)?;
        let us_per_pass = gpu_us / PASSES as f64;
        let gb_per_s = if gpu_us > 0.0 { TOTAL_LOGICAL_BYTES / (gpu_us * 1e3) } else { 0.0 };
        uav_results[idx] = (us_per_pass, gb_per_s);
        println!("    {label:<38} {:>7.1} us/pass  {:>7.1} GB/s", us_per_pass, gb_per_s);
    }
    let uav_us_delta = uav_results[1].0 - uav_results[0].0;
    let uav_gb_delta = uav_results[1].1 - uav_results[0].1;
    let uav_ratio = if uav_results[0].0 > 0.0 { uav_results[1].0 / uav_results[0].0 } else { 0.0 };
    println!(
        "    delta (with - without): {:>+7.1} us/pass  {:>+7.1} GB/s  ({:.2}x time)",
        uav_us_delta, uav_gb_delta, uav_ratio
    );
    println!("  AVOID D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS on RT/UAV textures if CCS loss >= 15%.");
    Ok(())
}

#[test]
#[ignore = "needs a real Intel GPU and dxc.exe"]
fn intel_probes() -> R<()> {
    let t = Instant::now();
    let g = Gpu::new()?;
    println!("dxc: {}", find_dxc().display());
    let rs = root_sig(&g.dev)?;
    probe_dispatch(&g, &g.direct, "probe 1: DIRECT", &rs)?;
    probe_dispatch(&g, &g.compute, "probe 2: COMPUTE", &rs)?;
    probe_draw(&g, &rs)?;
    probe_mesh_and_rest(&g, &rs)?;
    probe_copy(&g, &rs)?;
    probe_ecl(&g, &rs)?;
    probe_bytes_and_cliff(&g, &rs)?;
    probe_ccs_bandwidth(&g, &rs)?;
    println!("\ntotal {:.1} s", t.elapsed().as_secs_f64());
    Ok(())
}
