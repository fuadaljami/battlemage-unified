//! Screen-space specular reflection fallback for `LARP_RT=gi` (`Mode::LiteGi`).
//!
//! When hardware RT reflections (`RaytraceVBuffer_*`) are skipped under `Mode::LiteGi`,
//! this module captures the prior frame's screen-space radiance (`CS_CacheScreenSpaceRadiance*`)
//! and synthesizes directional + sky-dome specular reflections after `CS_RayMiss_<8hex>_*`
//! using tuned built-in defaults (`share = 0.4`, `sky = 0.05`, zero extra `LARP_*` env vars).
//!
//! Under default `Mode::Hardware`, [`on`] returns `false` immediately with zero GPU work
//! and zero PSO compilation overhead (`Cache: NONE`).

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};
use crate::hostmem::Pool;

/// Tuned built-in reflection blend defaults (`AlchemistVI`).
pub(crate) const DEFAULT_SHARE: f32 = 0.4;
pub(crate) const DEFAULT_SKY: f32 = 0.05;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    /// `CS_CacheScreenSpaceRadiance*`: visible-surface radiance cache from the prior frame.
    Radiance,
    /// `CS_RayMiss_<8hex>_*`: specular reflection miss sky-fill pass.
    Miss,
}

pub(crate) fn role(container: &[u8]) -> Option<Role> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if has(b"CS_CacheScreenSpaceRadiance") {
        Some(Role::Radiance)
    } else if is_miss(container) {
        Some(Role::Miss)
    } else {
        None
    }
}

fn is_miss(container: &[u8]) -> bool {
    const NAME: &[u8] = b"CS_RayMiss_";
    container.windows(NAME.len() + 9).any(|w| {
        w.starts_with(NAME)
            && w[NAME.len()..NAME.len() + 8].iter().all(u8::is_ascii_hexdigit)
            && w[NAME.len() + 8] == b'_'
    })
}

/// Known console root-table locations `(root_param, dword_offset)` for each pass.
pub(crate) const RADIANCE: (u8, u32) = (1, 16);
pub(crate) const MISS_LIGHT: (u8, u32) = (1, 104);
pub(crate) const MISS_DEPTH: (u8, u32) = (0, 1000);
pub(crate) const MISS_OPAQUE: u32 = 0;
pub(crate) const MISS_ALPHA: u32 = 1;

pub(crate) fn on(role: Role) -> bool {
    runs_for(role, crate::rt::is_lite_gi(), crate::rt::reflections_active())
}

fn runs_for(role: Role, lite_gi: bool, refl_on: bool) -> bool {
    lite_gi && !refl_on && matches!(role, Role::Miss | Role::Radiance)
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=7, b0), DescriptorTable(SRV(t0, flags=DESCRIPTORS_VOLATILE)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
cbuffer Set : register(b0) {
    float level;
    float sky;
    float near;
    float tan_y;
    uint width;
    uint height;
    float follow;
};
Texture2D<float> depth : register(t0);
RWStructuredBuffer<float4> cells : register(u1);
RWStructuredBuffer<float4> points : register(u2);
#define POINTS_READY (PX * PY * 3)
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);
static const float MEAN_SHARE = 0.2;

float3 seen(int2 p, float2 size) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), int2(size) - 1), 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    float3 sum = 0;
    for (uint y = 0; y < 5; y++) for (uint x = 0; x < 5; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = max(radiance[p], 0.0);
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : c;
        c /= max(1.0, dot(c, LUMA) / 20.0);
        sum += c;
    }
    cells[at.y * CX + at.x] = float4(sum / 25.0, 1.0);
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void mean() {
    float3 sum = 0;
    for (uint i = 0; i < CELLS; i++) sum += cells[i].rgb;
    float4 was = cells[CELLS];
    float3 now = sum / CELLS;
    cells[CELLS] = float4(was.a > 0.0 ? lerp(was.rgb, now, follow) : now, 1.0);
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(CX, CY)), size);
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, p.z * p.z);
}
#endif

#ifdef GATHER
[RootSignature(RS)]
[numthreads(8, 2, 1)]
void gather(uint3 at : SV_DispatchThreadID) {
    if (cells[CELLS].a == 0.0) return;
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size);
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    for (uint i = 0; i < CELLS; i++) {
        float4 c = cells[CELLS + 1 + i];
        float3 L = cells[i].rgb;
        float3 d = c.xyz - p;
        float dd = dot(d, d);
        float w = c.w / (dd + r2);
        float3 dir = d / sqrt(dd + 0.25 * r2);
        whole += w;
        toward += w * dir;
        light += w * L;
        red += w * L.r * dir;
        green += w * L.g * dir;
        blue += w * L.b * dir;
    }
    whole = max(whole, 1e-6);
    light /= whole;
    toward /= whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red / whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green / whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue / whole - light.b * toward, light.b);
    if (at0 == 0) points[POINTS_READY] = float4(1, 0, 0, 0);
}
#endif

#ifdef REFLECT
RWTexture2D<float3> reflected : register(u0);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void reflect_light(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    if (cells[CELLS].a == 0.0 || points[POINTS_READY].x == 0.0) return;
    float2 size = float2(width, height);
    int2 p = int2((float2(at.xy) + 0.5) * size / float2(w, h));
    float3 c = seen(p, size);
    if (c.z >= 999.0) return;
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    float3 v = normalize(c);
    float3 ray = v - 2.0 * dot(v, n) * n;
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float wgt = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += wgt * points[at0];
        sg += wgt * points[at0 + 1];
        sb += wgt * points[at0 + 2];
        sum += wgt;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    float3 found = all + 1.8 * float3(dot(sr.xyz, ray), dot(sg.xyz, ray), dot(sb.xyz, ray)) / sum;
    found = clamp(found, 0.35 * all, 2.8 * all);
    // Sky-dome reflection fill for upward reflection vectors (car paint, glass, water) so backlit
    // vehicles do not collapse into black silhouettes while dark nights stay unwashed.
    float sky_up = saturate(ray.y * 0.65 + 0.35);
    found = max(found, cells[CELLS].rgb * lerp(0.25, 0.85, sky_up * sky_up));
    found = lerp(found, cells[CELLS].rgb, MEAN_SHARE) * level;
    found = any(isnan(found)) || any(isinf(found)) ? 0.0 : max(found, 0.0);
    float3 was = reflected[at.xy];
    was = any(isnan(was)) || any(isinf(was)) ? 0.0 : max(was, 0.0);
    float has = dot(was, LUMA);
    was *= min(1.0, dot(found, LUMA) / max(has, 1e-6));
    reflected[at.xy] = lerp(found, was, sky);
}
#endif
"#;

const WORDS: usize = 7;
const CELLS: u64 = 64 * 36;
const CELL_BYTES: u64 = (2 * CELLS + 1) * 16;
const POINT_BYTES: u64 = (160 * 90 * 3 + 1) * 16;

struct Pass {
    root: ID3D12RootSignature,
    keep: ID3D12PipelineState,
    mean: ID3D12PipelineState,
    place: ID3D12PipelineState,
    gather: ID3D12PipelineState,
    reflect: ID3D12PipelineState,
    cells: ID3D12Resource,
    points: ID3D12Resource,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn make(device: &ID3D12Device, buffer: impl Fn(u64) -> Option<ID3D12Resource>) -> windows::core::Result<Pass> {
    let mut root: Option<ID3D12RootSignature> = None;
    let mut pipeline = |part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
        let code = crate::host::compile(&format!("#define {part}\n{SOURCE}"), entry, s!("cs_5_1"))?;
        // SAFETY: root signature is embedded in the shader bytecode; plain PSO creation.
        unsafe {
            if root.is_none() {
                root = Some(crate::root::make_host(device, &code)?);
            }
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            };
            device.CreateComputePipelineState(&desc)
        }
    };
    let keep = pipeline("KEEP", s!("keep"))?;
    let mean = pipeline("KEEP", s!("mean"))?;
    let place = pipeline("PLACE", s!("place"))?;
    let gather = pipeline("GATHER", s!("gather"))?;
    let reflect = pipeline("REFLECT", s!("reflect_light"))?;
    let made = |bytes| buffer(bytes).ok_or_else(windows::core::Error::empty);
    Ok(Pass {
        root: root.ok_or_else(windows::core::Error::empty)?,
        keep,
        mean,
        place,
        gather,
        reflect,
        cells: made(CELL_BYTES)?,
        points: made(POINT_BYTES)?,
    })
}

static PASS: OnceLock<Option<Pass>> = OnceLock::new();

fn pass() -> Option<&'static Pass> {
    PASS.get_or_init(|| {
        let host = host()?;
        make(&host.device, |bytes| host.uav_buffer(Pool::Bind, bytes))
            .inspect_err(|e| tracing::warn!(error = %e, "ambient: could not create specular fallback passes"))
            .ok()
    })
    .as_ref()
}

/// Orders UAV writes -> subsequent compute UAV reads/writes (or all shading reads/writes when
/// `finish` is true). Uses Enhanced Barriers when supported and falls back to legacy UAV barrier.
fn uav_barrier(list: &HostList, finish: bool) {
    list.noted_barrier();
    if crate::host::enhanced_barriers_supported() {
        let global = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            SyncAfter: if finish {
                D3D12_BARRIER_SYNC_ALL_SHADING
            } else {
                D3D12_BARRIER_SYNC_COMPUTE_SHADING
            },
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            AccessAfter: if finish {
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
            } else {
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
            },
        };
        let group = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &global },
        };
        // SAFETY: `list.list7()` is open and `global` lives through the call.
        unsafe { list.list7().Barrier(&[group]) };
    } else {
        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        // SAFETY: `list.list()` is open and `barrier` lives through the call.
        unsafe { list.list().ResourceBarrier(&[barrier]) };
    }
}

pub(crate) struct Views {
    pub(crate) image: D3D12_GPU_DESCRIPTOR_HANDLE,
    pub(crate) depth: D3D12_GPU_DESCRIPTOR_HANDLE,
    pub(crate) size: [u32; 2],
    pub(crate) depth_size: [u32; 2],
    /// When true (water reflection layer), force `sky = 0.0` so stale frozen RT reflection pixels
    /// are completely overwritten with live dynamic reflections.
    pub(crate) overwrite: bool,
}

struct Said {
    ran: AtomicU64,
    frames: AtomicU64,
    not_ready: AtomicU64,
    last_frame: AtomicU64,
    layers: AtomicU64,
}

static SAID_MISS: Said = Said {
    ran: AtomicU64::new(0),
    frames: AtomicU64::new(0),
    not_ready: AtomicU64::new(0),
    last_frame: AtomicU64::new(u64::MAX),
    layers: AtomicU64::new(0),
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum MissNote {
    Ran(u32),
    NotReady,
}

pub(crate) fn note_miss(note: MissNote) {
    use AtomicOrdering::Relaxed;
    let s = &SAID_MISS;
    match note {
        MissNote::Ran(layer) => {
            s.ran.fetch_add(1, Relaxed);
            s.layers.fetch_or(1 << layer.min(3), Relaxed);
            let frame = crate::queue::presented();
            if s.last_frame.swap(frame, Relaxed) != frame {
                s.frames.fetch_add(1, Relaxed);
            }
        }
        MissNote::NotReady => {
            s.not_ready.fetch_add(1, Relaxed);
        }
    }
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let Some(since) = *last else {
        *last = Some(now);
        return;
    };
    if now.duration_since(since).as_secs_f32() < 10.0 {
        return;
    }
    *last = Some(now);
    let layers = s.layers.swap(0, Relaxed);
    let named: Vec<&str> = [(1, "opaque"), (2, "alpha"), (4, "water"), (8, "other")]
        .iter()
        .filter(|(bit, _)| layers & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    tracing::info!(
        "ambient reflections (LiteGi specular={DEFAULT_SHARE},{DEFAULT_SKY}) in {:.0} s: \
         {} frames, {} directional ({}); {} skipped",
        now.duration_since(since).as_secs_f32(),
        s.frames.swap(0, Relaxed),
        s.ran.swap(0, Relaxed),
        if named.is_empty() { "none".to_owned() } else { named.join(", ") },
        s.not_ready.swap(0, Relaxed),
    );
}

pub(crate) fn after(list: &HostList, role: Role, views: &Views) -> bool {
    if !on(role) {
        return false;
    }
    let Some(pass) = pass() else {
        return false;
    };
    let (level, sky) = match role {
        Role::Miss => (DEFAULT_SHARE, if views.overwrite { 0.0 } else { DEFAULT_SKY }),
        Role::Radiance => (0.0, 0.0),
    };
    static SAID: Mutex<u32> = Mutex::new(0);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if *said < 4 {
            *said += 1;
            tracing::info!(?role, size = ?views.size, level, sky, "ambient LiteGi specular fallback active");
        }
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    let words: [u32; WORDS] = [
        level.to_bits(),
        sky.to_bits(),
        0.1f32.to_bits(),
        0.45f32.to_bits(),
        views.depth_size[0],
        views.depth_size[1],
        0.04f32.to_bits(),
    ];
    let l = list.list();
    crate::cardzones::own(list, "layer: ambient LiteGi fallback");
    uav_barrier(list, false);
    // SAFETY: open list with bound view heap; title just wrote `views.image` as UAV and `views.depth`
    // is shader-readable; `cells`/`points` are kept alive by `list`.
    unsafe {
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, WORDS as u32, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, views.depth);
        l.SetComputeRootDescriptorTable(2, views.image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        let run = |pso: &ID3D12PipelineState, x, y, z, finish: bool| {
            l.SetPipelineState(pso);
            l.Dispatch(x, y, z);
            uav_barrier(list, finish);
        };
        match role {
            Role::Radiance => {
                run(&pass.keep, 8, 9, 1, false);
                run(&pass.mean, 1, 1, 1, true);
            }
            Role::Miss => {
                run(&pass.place, 8, 9, 1, false);
                run(&pass.gather, 20, 45, 1, false);
                run(&pass.reflect, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1, true);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_passes_compile() {
        let passes = [
            ("KEEP", s!("keep")),
            ("KEEP", s!("mean")),
            ("PLACE", s!("place")),
            ("GATHER", s!("gather")),
            ("REFLECT", s!("reflect_light")),
        ];
        for (part, entry) in passes {
            let code = crate::host::compile(&format!("#define {part}\n{SOURCE}"), entry, s!("cs_5_1"));
            assert!(code.is_ok(), "{part}: {:?}", code.err());
        }
    }

    #[test]
    fn roles_and_defaults() {
        assert_eq!(DEFAULT_SHARE, 0.4);
        assert_eq!(DEFAULT_SKY, 0.05);
        assert_eq!(role(b"..CS_CacheScreenSpaceRadiance_eed2fc35.."), Some(Role::Radiance));
        assert_eq!(role(b"..CS_RayMiss_de6b91a6_Wrapped.."), Some(Role::Miss));
        assert_eq!(role(b"..CS_RayMiss_Volumetrics_3c5d8c00_Wrapped.."), None);
        assert_eq!(role(b"..CS_ScreenProbe_RayMiss_80a88544_Wrapped.."), None);
        assert_eq!(role(b"..CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped.."), None);
    }

    #[test]
    fn constants_layout_matches_cbuffer() {
        assert!(SOURCE.contains(&format!("RootConstants(num32BitConstants={WORDS}, b0)")));
        let start = SOURCE.find("cbuffer Set").expect("cbuffer Set");
        let block = &SOURCE[start..start + SOURCE[start..].find("};").expect("cbuffer end")];
        let block = &block[block.find('{').expect("cbuffer open") + 1..];
        let names: Vec<&str> = block
            .split(';')
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| d.rsplit(' ').next().unwrap_or(d))
            .collect();
        assert_eq!(names, ["level", "sky", "near", "tan_y", "width", "height", "follow"]);
    }

    #[test]
    fn runs_only_for_lite_gi_when_reflections_off() {
        for r in [Role::Radiance, Role::Miss] {
            // Mode::Hardware (lite_gi = false): never runs, regardless of reflections_active.
            assert!(!runs_for(r, false, true));
            assert!(!runs_for(r, false, false));
            // Mode::LiteGi (lite_gi = true, refl_on = false): runs for both roles.
            assert!(runs_for(r, true, false));
            // Defensive: if reflections are active, never runs.
            assert!(!runs_for(r, true, true));
        }
    }
}
