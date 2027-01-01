//! The display planes of a present, drawn into the window's back buffer.
//!
//! The title hands the display one or two planes with each present
//! (`frame_end`): its back buffer, and, where its video settings ask for a
//! user interface of its own size (its Series S preset does), a second
//! back buffer that its HUD phase draws the whole interface into: start
//! screen, menus, map, HUD (`pass_rphase_hud_postfx_q`; with one plane it
//! draws the interface into a target of its own and lays that over its
//! back buffer itself). Each plane covers the whole screen (the placement
//! it passes is the constant 0, 0, 1, 1) whatever its size, and the
//! console's display lays them over each other.
//!
//! Here the window's back buffer is the screen: every plane is drawn over
//! all of it, stretched if it is of another size, the base plane as it is
//! and each other one, in the order the title gives them, blended over what
//! is there by its alpha. The blend takes the plane's colours as already
//! weighted by its alpha (one, one minus alpha): that is what blending
//! interface elements into a cleared target leaves in it.
//!
//! The base is the first plane, except under an HDR output mode with two
//! planes: there `frame_end` gives the interface first (sRGB, 8 bits) and
//! the scene second (HDR10 colour space, 10 bits), and the scene is the
//! base, the interface blended over it (`queue::base_plane`).
//!
//! Not read in the title: the blend its own one-plane path uses for the
//! same picture.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const SOURCE: &str = r#"
Texture2D<float4> plane : register(t0);
SamplerState stretch : register(s0);
cbuffer Params : register(b0) {
    float exposure_mul;
    float paper_white_nits;
    uint flags;
    float bar_u_scale;
    float bar_v_scale;
};
struct Corner {
    float4 at : SV_Position;
    float2 uv : TEXCOORD0;
};
Corner corner(uint i : SV_VertexID) {
    Corner c;
    c.uv = float2(float(i & 1), float(i >> 1)) * 2.0;
    c.at = float4(c.uv.x * 2.0 - 1.0, 1.0 - c.uv.y * 2.0, 0.0, 1.0);
    return c;
}
float3 pq_to_linear(float3 pq) {
    float3 p = pow(max(pq, 0.0), 1.0 / 78.84375);
    float3 num = max(p - 0.8359375, 0.0);
    float3 den = max(18.8515625 - 18.6875 * p, 1e-6);
    return pow(num / den, 1.0 / 0.1593017578125) * 10000.0;
}
float3 linear_to_pq(float3 nits) {
    float3 y = saturate(nits / 10000.0);
    float3 p = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}
float bar_edge_alpha(float2 first_uv, float2 second_uv) {
    float4 e0 = plane.SampleLevel(stretch, first_uv, 0);
    float4 e1 = plane.SampleLevel(stretch, second_uv, 0);
    float a = min(e0.a, e1.a);
    float m = max(max(e0.r, max(e0.g, e0.b)), max(e1.r, max(e1.g, e1.b)));
    return (a >= 0.90 && m <= 0.03) ? a : -1.0;
}
float4 texel(Corner c) : SV_Target {
    // bar_u_scale != 0: a 16:9 interface plane over a wider native output
    // (21:9, 32:9), drawn over the whole width with its 16:9 area in the
    // middle: past it only the rows that are opaque black at both of the
    // plane's left and right edges (a cinematic's bars) go on, so the bars
    // span the output (issue #1266).
    // bar_v_scale != 0: over a taller native output (16:10, 4:3), the whole
    // 16:9 plane fits the full width centred vertically so no HUD edges are
    // cropped: above and below it only the columns that are opaque black at
    // both of the plane's top and bottom edges go on, so letterbox bars reach
    // the output edges. In both directions an edge that is black on one side
    // only is discarded, so a dark HUD element at one edge cannot paint a
    // streak across the strip.
    float2 uv = c.uv;
    if (bar_u_scale != 0.0) {
        uv.x = (uv.x - 0.5) * bar_u_scale + 0.5;
    }
    if (bar_v_scale != 0.0) {
        uv.y = (uv.y - 0.5) * bar_v_scale + 0.5;
    }
    float4 col = plane.Sample(stretch, saturate(uv));
    if (uv.x < 0.0 || uv.x > 1.0) {
        float a = bar_edge_alpha(float2(0.0, saturate(uv.y)), float2(1.0, saturate(uv.y)));
        if (a < 0.0) {
            discard;
        }
        col = float4(0.0, 0.0, 0.0, a);
    }
    if (uv.y < 0.0 || uv.y > 1.0) {
        float a = bar_edge_alpha(float2(saturate(uv.x), 0.0), float2(saturate(uv.x), 1.0));
        if (a < 0.0) {
            discard;
        }
        col = float4(0.0, 0.0, 0.0, a);
    }
    // flags & 2: SDR UI plane over HDR10 PQ back buffer
    if ((flags & 2u) != 0u) {
        // The UI stores premultiplied RGB. Convert the straight colour,
        // then weight it in PQ for the ONE / INV_SRC_ALPHA blend.
        float3 straight = saturate(col.rgb / max(col.a, 1e-6));
        float3 lin709 = pow(straight, 2.2);
        float3 lin2020 = float3(
            0.6274039 * lin709.r + 0.3292830 * lin709.g + 0.0433131 * lin709.b,
            0.0690973 * lin709.r + 0.9195404 * lin709.g + 0.0113623 * lin709.b,
            0.0163914 * lin709.r + 0.0880133 * lin709.g + 0.8955953 * lin709.b
        );
        col.rgb = linear_to_pq(lin2020 * paper_white_nits) * col.a;
        return col;
    }
    if (exposure_mul != 1.0) {
        if ((flags & 1u) != 0u) {
            col.rgb = linear_to_pq(pq_to_linear(col.rgb) * exposure_mul);
        } else {
            float3 lin = pow(max(col.rgb, 0.0), 2.2) * exposure_mul;
            col.rgb = pow(saturate(lin), 1.0 / 2.2);
        }
    }
    return col;
}
"#;

/// How a presented plane's pixels are encoded, from its `PresentX` color space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaneSpace {
    Unknown,
    Sdr,
    Pq,
}

impl PlaneSpace {
    pub(crate) fn from_dxgi(raw: u32) -> Self {
        let Ok(value) = i32::try_from(raw) else {
            return Self::Unknown;
        };
        match DXGI_COLOR_SPACE_TYPE(value) {
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            | DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P709 => Self::Sdr,
            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            | DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020 => Self::Pq,
            _ => Self::Unknown,
        }
    }
}

/// Logical back-to-front ordering of `PresentX` planes after normalizing Xbox Series X|S
/// hardware overlay ordering:
/// - SDR: plane 0 = scene/world (bottom), plane 1 = UI/HUD (top).
/// - HDR: plane 0 = UI/HUD (top), plane 1 = HDR scene/world (bottom).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrderedPlanes<T> {
    pub(crate) world: Option<(T, u32)>,
    pub(crate) overlays: Vec<(T, u32)>,
    pub(crate) hdr_swapped: bool,
}

#[inline]
fn is_hdr_color_space(raw: u32) -> bool {
    PlaneSpace::from_dxgi(raw) == PlaneSpace::Pq
        || raw == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709.0 as u32
}

/// Determines whether a two-plane `PresentX` submission uses Xbox Series X|S HDR ordering
/// (`plane[0] = UI`, `plane[1] = HDR scene`) and must be unswapped into `[world, ui]`.
pub(crate) fn hdr_planes_swapped<T>(
    plane0: (Option<T>, u32),
    plane1: (Option<T>, u32),
    title_hdr_enabled: bool,
) -> bool {
    let p0_hdr = plane0.0.is_some() && is_hdr_color_space(plane0.1);
    let p1_hdr = plane1.0.is_some() && is_hdr_color_space(plane1.1);
    if p1_hdr && !p0_hdr {
        return true;
    }
    if p0_hdr && !p1_hdr {
        return false;
    }
    title_hdr_enabled && plane1.0.is_some()
}

/// Normalizes raw `PresentX` `(resource, color_space)` entries into logical back-to-front order.
pub(crate) fn classify_planes<T: Copy>(
    raw: &[(Option<T>, u32)],
    title_hdr_enabled: bool,
) -> OrderedPlanes<T> {
    match raw {
        [] => OrderedPlanes {
            world: None,
            overlays: Vec::new(),
            hdr_swapped: false,
        },
        [(res, cs)] => OrderedPlanes {
            world: res.map(|r| (r, *cs)),
            overlays: Vec::new(),
            hdr_swapped: false,
        },
        [p0, p1, rest @ ..] => {
            let hdr_swapped = hdr_planes_swapped(*p0, *p1, title_hdr_enabled);
            let (world_raw, first_overlay_raw) = if hdr_swapped { (*p1, *p0) } else { (*p0, *p1) };
            let mut overlays = Vec::with_capacity(1 + rest.len());
            if let (Some(res), cs) = first_overlay_raw {
                overlays.push((res, cs));
            }
            for &(res, cs) in rest {
                if let Some(res) = res {
                    overlays.push((res, cs));
                }
            }
            OrderedPlanes {
                world: world_raw.0.map(|r| (r, world_raw.1)),
                overlays,
                hdr_swapped,
            }
        }
    }
}

/// Live exposure offset in EV (`LARP_EXPOSURE`, -2.0 to +2.0, 0.0 = off), stored as f32 bits.
static EXPOSURE_EV: AtomicU32 = AtomicU32::new(0);

/// Sets the live exposure offset in EV (clamped to `-2.0..=2.0`, 0.0 = off).
pub fn ask_exposure(ev: f64) {
    let clamped = if ev.is_finite() { (ev as f32).clamp(-2.0, 2.0) } else { 0.0 };
    EXPOSURE_EV.store(clamped.to_bits(), Ordering::Relaxed);
}

/// Current exposure offset in EV.
pub fn exposure_ev() -> f32 {
    f32::from_bits(EXPOSURE_EV.load(Ordering::Relaxed))
}

/// Whether a non-zero exposure offset is currently active.
pub(crate) fn exposure_active() -> bool {
    exposure_ev().abs() > 1e-4
}

/// Status string for the F10 settings menu.
pub fn exposure_status() -> String {
    let ev = exposure_ev();
    if ev.abs() <= 1e-4 {
        String::new()
    } else {
        let sign_ev = format!("{ev:+.2}");
        let mul = format!("{:.2}", ev.exp2());
        larp_core::i18n::format("status.exposure_active", &[&sign_ev, &mul])
    }
}

/// Views of planes, in a heap of ours used as a ring: a view lasts until
/// its list has run, and a present records one for each plane it draws.
const VIEWS: u32 = 64;

/// Number of 32-bit root constants in `cbuffer Params` (exposure, paper white, flags, u/v scales).
const ROOT_CONSTANTS: usize = 5;

/// What the planes are drawn with: the heap of their views, the root
/// signature, and a pipeline for each back buffer format, blending or not
/// (`None`: the host refused).
struct Pass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    made: Mutex<Vec<(i32, bool, Option<ID3D12PipelineState>)>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| match Pass::new(device) {
        Ok(pass) => Some(pass),
        Err(e) => {
            tracing::warn!(error = %e, "present planes: nothing to draw them with, only the first is shown, if it has the window's size");
            None
        }
    })
    .as_ref()
}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
        };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: ROOT_CONSTANTS as u32,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        // SAFETY: the description points at the live parameter, range and
        // sampler; the blob's bytes are used before it is dropped; plain
        // heap creation and queries.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature = crate::root::make_host(device, bytes)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            Ok(Pass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                root,
                made: Mutex::default(),
            })
        }
    }

    /// The pipeline that draws into a target of `format`, blending over it
    /// (`blend`) or not.
    fn pipeline(&self, device: &ID3D12Device, format: DXGI_FORMAT, blend: bool) -> Option<ID3D12PipelineState> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (format.0, blend)) {
            return pipeline.clone();
        }
        let pipeline = match self.make(device, format, blend) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(error = %e, format = format.0, blend, "present planes: no pipeline to draw one, it is not shown");
                None
            }
        };
        made.push((format.0, blend, pipeline.clone()));
        pipeline
    }

    /// Return the cached value, retrying initialization after an error.
    fn cached_try_init<'a, T, E>(
        cache: &'a OnceLock<T>,
        init_lock: &Mutex<()>,
        init: impl FnOnce() -> Result<T, E>,
    ) -> Result<&'a T, E> {
        if let Some(value) = cache.get() {
            return Ok(value);
        }
        let _guard = init_lock.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(value) = cache.get() {
            return Ok(value);
        }
        let value = init()?;
        let _ = cache.set(value);
        Ok(cache.get().expect("successful initializer sets the cache"))
    }

    /// The bytecode does not depend on the target format or blend state. Compile
    /// each entry point once (`host::compile` uses flags `0, 0`) and borrow the
    /// same bytes for every plane PSO (#460).
    fn shader_bytecode() -> windows::core::Result<&'static (Vec<u8>, Vec<u8>)> {
        static BYTECODE: OnceLock<(Vec<u8>, Vec<u8>)> = OnceLock::new();
        static BYTECODE_INIT: Mutex<()> = Mutex::new(());

        Self::cached_try_init(&BYTECODE, &BYTECODE_INIT, || {
            let vertex = crate::host::compile(
                SOURCE,
                windows::core::s!("corner"),
                windows::core::s!("vs_5_1"),
            )
            .map_err(|error| error.code())?;
            let pixel = crate::host::compile(
                SOURCE,
                windows::core::s!("texel"),
                windows::core::s!("ps_5_1"),
            )
            .map_err(|error| error.code())?;
            Ok((vertex, pixel))
        })
        .map_err(|code| windows::core::Error::new(code, "plane shader bytecode compilation failed"))
    }

    fn make(&self, device: &ID3D12Device, format: DXGI_FORMAT, blend: bool) -> windows::core::Result<ID3D12PipelineState> {
        let (vs, ps) = Self::shader_bytecode()?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
        let mut blending = D3D12_BLEND_DESC::default();
        blending.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: blend.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let mut targets = [DXGI_FORMAT_UNKNOWN; 8];
        targets[0] = format;
        // SAFETY: the description points at live data through the call.
        unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                BlendState: blending,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: targets,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState(&desc)
        }
    }
}

/// Records into `list`, a list of the layer's own, the draw of `plane`
/// over all of `back`: `back` a render target of `size` and `format`,
/// `plane` readable by pixel shaders and viewed as `viewed`; blended over
/// what `back` holds (`blend`) or in place of it. The draw sets the list's
/// descriptor heap, root signature, pipeline, target, viewport, scissor
/// and topology and puts none of them back. False if nothing was drawn.
/// Computes an aspect-preserving viewport inside `buf` (`[buf_w, buf_h]`) for a window
/// client size `win` (`[win_w, win_h]`) so DWM's stretch onto 16:10 (`1920x1200`),
/// 21:9 (`3440x1440`), or 32:9 (`5120x1440`) monitors produces unstretched square pixels
/// with black letterbox/pillarbox bars (Issue #22). Returns `None` when the aspect ratio
/// already matches within 1% (all 16:9 monitors) or when `LARP_STRETCH=1` is set.
fn aspect_viewport_for(buf: [u32; 2], win: [u32; 2]) -> Option<D3D12_VIEWPORT> {
    if buf[0] == 0 || buf[1] == 0 || win[0] == 0 || win[1] == 0 {
        return None;
    }
    let buf_ar = buf[0] as f32 / buf[1] as f32;
    let win_ar = win[0] as f32 / win[1] as f32;
    if (win_ar - buf_ar).abs() / buf_ar < 0.01 {
        return None;
    }
    let (bw, bh) = (buf[0] as f32, buf[1] as f32);
    let (x, y, w, h) = if win_ar < buf_ar {
        // Taller monitor (e.g. 1920x1200 16:10): letterbox top & bottom.
        let h = bh * (win_ar / buf_ar);
        (0.0, (bh - h) * 0.5, bw, h)
    } else {
        // Wider monitor (e.g. 3440x1440 21:9, 5120x1440 32:9): pillarbox left & right.
        let w = bw * (buf_ar / win_ar);
        ((bw - w) * 0.5, 0.0, w, bh)
    };
    Some(D3D12_VIEWPORT {
        TopLeftX: x,
        TopLeftY: y,
        Width: w,
        Height: h,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    })
}

fn stretch() -> bool {
    static STRETCH: OnceLock<bool> = OnceLock::new();
    *STRETCH.get_or_init(|| larp_core::switch::on("LARP_STRETCH"))
}

/// Where a picture of size `buf` shows in a window of client size `client`, as
/// `[left, top, width, height]` shares of it: all of it, or what the bars of
/// [`aspect_viewport`] leave.
pub fn picture_area(client: [u32; 2], buf: (u32, u32)) -> [f32; 4] {
    picture_area_for(client, buf, stretch())
}

fn picture_area_for(client: [u32; 2], buf: (u32, u32), stretch: bool) -> [f32; 4] {
    let (bw, bh) = (buf.0 as f32, buf.1 as f32);
    match (!stretch).then(|| aspect_viewport_for([buf.0, buf.1], client)).flatten() {
        Some(v) => [v.TopLeftX / bw, v.TopLeftY / bh, v.Width / bw, v.Height / bh],
        None => [0.0, 0.0, 1.0, 1.0],
    }
}

/// Where the title's interface shows in that window with a native `output`:
/// the picture and, in it, the centred 16:9 when the title lays its interface
/// out on a 16:9 `stage`.
pub fn interface_area(client: [u32; 2], output: (u32, u32), stage: (u32, u32)) -> [f32; 4] {
    interface_area_for(client, output, stage, stretch())
}

fn interface_area_for(client: [u32; 2], output: (u32, u32), stage: (u32, u32), stretch: bool) -> [f32; 4] {
    let mut area = picture_area_for(client, output, stretch);
    if output.1 == 0 || u64::from(stage.0) * 9 != u64::from(stage.1) * 16 {
        return area;
    }
    // The 16:9 interface's width over the output's: under 1 on ultrawide
    // (bars beside it), over 1 on 16:10 (bars above and below).
    let share = output.1 as f32 * 16.0 / 9.0 / output.0 as f32;
    if share < 1.0 {
        area[0] += area[2] * (1.0 - share) * 0.5;
        area[2] *= share;
    } else if share > 1.0 {
        area[1] += area[3] * (1.0 - 1.0 / share) * 0.5;
        area[3] /= share;
    }
    area
}

pub(crate) fn aspect_viewport(buf: [u32; 2]) -> Option<D3D12_VIEWPORT> {
    if stretch() {
        return None;
    }
    let win = crate::host::shown_client_size()?;
    aspect_viewport_for(buf, win)
}

/// For a 16:9 interface plane (`plane`, its size) blended over a native
/// output of `size`: the `[u, v]` factors the pass's shader maps the plane's
/// texture coordinates with.
///
/// On a wider output (21:9, 32:9, 32:10), `u > 1` (`v == 0`): the 16:9
/// interface stays centred horizontally and only its opaque black rows (a
/// cinematic's bars) go on to the sides (issue #1266).
///
/// On a taller output (16:10, 4:3), `v > 1` (`u == 0`): the whole 16:9
/// interface fits the full width centred vertically so no HUD edges are
/// cropped, and only columns opaque black at both top and bottom edges extend to the output's
/// top and bottom edges.
///
/// Returns `[0.0, 0.0]` (the plane over the whole target) for a 16:9 output,
/// a plane that is not 16:9, or an empty size.
fn interface_scales(size: [u32; 2], plane: [u64; 2]) -> [f32; 2] {
    if size[0] == 0
        || size[1] == 0
        || plane[1] == 0
        || u128::from(plane[0]) * 9 != u128::from(plane[1]) * 16
    {
        return [0.0; 2];
    }
    let (wide, tall) = (u64::from(size[0]) * 9, u64::from(size[1]) * 16);
    if wide > tall {
        [size[0] as f32 / (size[1] as f32 * 16.0 / 9.0), 0.0]
    } else if wide < tall {
        [0.0, size[1] as f32 / (size[0] as f32 * 9.0 / 16.0)]
    } else {
        [0.0; 2]
    }
}

/// Whether the interface plane is mapped with [`interface_scales`]: a
/// blended (interface) plane, no HUD layout of the user's, and the back
/// buffer at the native output size larp chose (`LARP_RESOLUTION`), with stretch disabled.
fn maps_interface(
    blend: bool,
    hud_layout: bool,
    native: Option<(u32, u32)>,
    size: [u32; 2],
    stretch: bool,
) -> bool {
    !stretch && blend && !hud_layout && native == Some((size[0], size[1]))
}

pub(crate) fn record(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    plane: &ID3D12Resource,
    viewed: DXGI_FORMAT,
    blend: bool,
) -> bool {
    let Some(pass) = pass(&host.device) else { return false };
    let Some(pipeline) = pass.pipeline(&host.device, format, blend) else { return false };
    let slot = pass.next.fetch_add(1, Ordering::Relaxed) % VIEWS;
    let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: viewed,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pass.cpu + (slot * pass.step) as usize };
    let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: pass.gpu + u64::from(slot * pass.step) };
    let target = host.rtv(0, Some(back), None);
    // SAFETY: an open list; a slot of our heap; live resources and objects
    // (the pass's own live as long as the process).
    unsafe {
        host.device.CreateShaderResourceView(plane, Some(&view), cpu);
        crate::shows::wrote(cpu, Some(plane), "as a pass's view of a plane");
        list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        list.SetGraphicsRootSignature(&pass.root);
        list.SetPipelineState(&pipeline);
        list.SetGraphicsRootDescriptorTable(0, gpu);
        let hdr = crate::hdr::hdr_active();
        let exposure_mul = if blend { 1.0f32 } else { exposure_ev().exp2() };
        let paper_white = crate::hdr::paper_white();
        let flags: u32 = if hdr && blend {
            2
        } else if hdr {
            1
        } else {
            0
        };
        let window_viewport = aspect_viewport(size);
        let vp = window_viewport.unwrap_or(D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: size[0] as f32,
            Height: size[1] as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        });
        let mut scales = [0.0f32; 2];
        if maps_interface(
            blend,
            crate::hud_layout::active(),
            larp_core::NATIVE_OUTPUT.get().copied(),
            size,
            stretch(),
        ) {
            let source = plane.GetDesc();
            scales = interface_scales(size, [source.Width, u64::from(source.Height)]);
        }
        let constants: [u32; ROOT_CONSTANTS] = [
            exposure_mul.to_bits(),
            paper_white.to_bits(),
            flags,
            scales[0].to_bits(),
            scales[1].to_bits(),
        ];
        list.SetGraphicsRoot32BitConstants(1, constants.len() as u32, constants.as_ptr().cast(), 0);
        if !blend && window_viewport.is_some() {
            list.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0], None);
        }
        list.OMSetRenderTargets(1, Some(&target), false, None);
        list.RSSetViewports(&[vp]);
        list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size[0] as i32, bottom: size[1] as i32 }]);
        list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4));
        list.DrawInstanced(3, 1, 0, 0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: [f32; 4], b: [f32; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5)
    }

    #[test]
    fn hdr10_two_plane_compositing_order_and_bounds() {
        let srgb = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709.0 as u32;
        let pq = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 as u32;
        let scrgb = DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709.0 as u32;

        // Xbox HDR order: plane 0 = UI (sRGB), plane 1 = scene (HDR10 PQ) -> unswapped back-to-front.
        let hdr_two = classify_planes(&[(Some("ui"), srgb), (Some("world"), pq)], true);
        assert_eq!(hdr_two.world, Some(("world", pq)));
        assert_eq!(hdr_two.overlays, vec![("ui", srgb)]);
        assert!(hdr_two.hdr_swapped);

        // scRGB HDR scene in plane 1 also normalizes back-to-front even before hdr flag flips.
        let scrgb_two = classify_planes(&[(Some("ui"), srgb), (Some("world"), scrgb)], false);
        assert_eq!(scrgb_two.world, Some(("world", scrgb)));
        assert_eq!(scrgb_two.overlays, vec![("ui", srgb)]);
        assert!(scrgb_two.hdr_swapped);

        // Already back-to-front [world(PQ), ui(sRGB)] keeps its order.
        let ordered = classify_planes(&[(Some("world"), pq), (Some("ui"), srgb)], true);
        assert_eq!(ordered.world, Some(("world", pq)));
        assert_eq!(ordered.overlays, vec![("ui", srgb)]);
        assert!(!ordered.hdr_swapped);

        // SDR [world(sRGB), ui(sRGB)] stays unswapped; undeclared two-plane with HDR active swaps.
        let sdr = classify_planes(&[(Some("world"), srgb), (Some("ui"), srgb)], false);
        assert_eq!(sdr.world, Some(("world", srgb)));
        assert_eq!(sdr.overlays, vec![("ui", srgb)]);
        assert!(!sdr.hdr_swapped);

        let hdr_undeclared = classify_planes(&[(Some("ui"), srgb), (Some("world"), srgb)], true);
        assert_eq!(hdr_undeclared.world, Some(("world", srgb)));
        assert_eq!(hdr_undeclared.overlays, vec![("ui", srgb)]);
        assert!(hdr_undeclared.hdr_swapped);

        // Empty plane 1 must never steal `world` from a valid plane 0.
        let missing_world = classify_planes(&[(Some("ui"), srgb), (None, pq)], true);
        assert_eq!(missing_world.world, Some(("ui", srgb)));
        assert!(missing_world.overlays.is_empty());
        assert!(!missing_world.hdr_swapped);

        // Premultiplied SDR UI over HDR10 PQ: unpremultiply before gamma/PQ and re-weight by alpha.
        let channel = |sample: f64, alpha: f64| {
            let straight = (sample / alpha.max(1e-6)).clamp(0.0, 1.0);
            let p = (150.0 * straight.powf(2.2) / 10000.0).powf(0.1593017578125);
            alpha * ((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p)).powf(78.84375)
        };
        for a in [0.0, 0.2, 0.5, 1.0] {
            assert!((channel(a, a) - a * 0.549302).abs() < 1e-6, "white at {a}");
            assert!((channel(0.5 * a, a) - a * 0.400554).abs() < 1e-6, "grey at {a}");
        }
        assert_eq!(channel(1.0, 0.0), 0.0);
        assert!(SOURCE.contains("float3 straight = saturate(col.rgb / max(col.a, 1e-6));"));
        assert!(SOURCE.contains("col.rgb = linear_to_pq(lin2020 * paper_white_nits) * col.a;"));

        // Area & scale bounds stay inside [0, 1] and preserve 16:9 HUD without cropping.
        let centred = (3840, 2160);
        assert!(near(interface_area_for([5120, 1440], (5120, 1440), centred, false), [0.25, 0.0, 0.5, 1.0]));
        assert!(near(interface_area_for([1920, 1200], (1920, 1200), centred, false), [0.0, 0.05, 1.0, 0.9]));
        assert!(near(picture_area_for([5120, 1440], centred, false), [0.25, 0.0, 0.5, 1.0]));
        assert!(near(picture_area_for([5120, 1440], centred, true), [0.0, 0.0, 1.0, 1.0]));
    }

    #[test]
    fn interface_scales_fit_taller_outputs_whole_and_widen_ultrawide() {
        assert_eq!(interface_scales([5120, 1440], [3840, 2160]), [2.0, 0.0]);
        let [u, v] = interface_scales([3440, 1440], [3840, 2160]);
        assert!((u - 3440.0 / 2560.0).abs() < 1e-6 && v == 0.0);
        for size in [[1920, 1080], [2560, 1440], [3840, 2160]] {
            assert_eq!(interface_scales(size, [3840, 2160]), [0.0; 2], "{size:?}");
        }
        for size in [[1280, 800], [1920, 1200], [2560, 1600]] {
            let [u, v] = interface_scales(size, [3840, 2160]);
            assert!(u == 0.0 && (v - 10.0 / 9.0).abs() < 1e-5, "{size:?}");
        }
        for size in [[1024, 768], [1600, 1200]] {
            let [u, v] = interface_scales(size, [3840, 2160]);
            assert!(u == 0.0 && (v - 4.0 / 3.0).abs() < 1e-5, "{size:?}");
        }
        assert_eq!(interface_scales([5120, 1440], [5120, 1440]), [0.0; 2]);
        assert_eq!(interface_scales([5120, 1440], [0, 0]), [0.0; 2]);
        assert_eq!(interface_scales([0, 0], [3840, 2160]), [0.0; 2]);
    }

    #[test]
    fn maps_interface_only_for_the_blended_plane_at_the_native_output() {
        let native = Some((5120, 1440));
        assert!(maps_interface(true, false, native, [5120, 1440], false));
        assert!(!maps_interface(true, false, native, [5120, 1440], true));
        // the scene plane, a HUD layout of the user's, no native output, or
        // a back buffer of another size (a resize in flight) is left alone
        assert!(!maps_interface(false, false, native, [5120, 1440], false));
        assert!(!maps_interface(true, true, native, [5120, 1440], false));
        assert!(!maps_interface(true, false, None, [5120, 1440], false));
        assert!(!maps_interface(true, false, native, [3440, 1440], false));
    }

    #[test]
    fn aspect_viewport_matches_16_9_and_letterboxes_16_10_and_21_9() {
        assert!(aspect_viewport_for([3840, 2160], [1920, 1080]).is_none());
        assert!(aspect_viewport_for([3840, 2160], [2560, 1440]).is_none());
        // 1920x1200 (16:10): letterboxed vertically so displayed image is 1920x1080
        let vp = aspect_viewport_for([3840, 2160], [1920, 1200]).unwrap();
        assert_eq!(vp.TopLeftX, 0.0);
        assert!((vp.Height - 1944.0).abs() < 0.5);
        assert!((vp.TopLeftY - 108.0).abs() < 0.5);
        // 3440x1440 (21:9): pillarboxed horizontally so displayed image is 2560x1440
        let uw = aspect_viewport_for([3840, 2160], [3440, 1440]).unwrap();
        assert_eq!(uw.TopLeftY, 0.0);
        assert!((uw.Width - 2857.67).abs() < 1.0);
    }

    #[test]
    fn aspect_viewport_fills_a_native_32_10_window() {
        assert!(aspect_viewport_for([3840, 1200], [3840, 1200]).is_none());
    }

    #[test]
    fn bytecode_cache_retries_after_failed_initialization() {
        let cache = OnceLock::new();
        let init_lock = Mutex::new(());
        let attempts = std::cell::Cell::new(0);

        let first: Result<&u32, &str> = Pass::cached_try_init(&cache, &init_lock, || {
            attempts.set(attempts.get() + 1);
            Err("transient compile failure")
        });
        assert_eq!(first, Err("transient compile failure"));

        let second: Result<&u32, &str> = Pass::cached_try_init(&cache, &init_lock, || {
            attempts.set(attempts.get() + 1);
            Ok(42)
        });
        assert_eq!(second, Ok(&42));

        let third: Result<&u32, &str> = Pass::cached_try_init(&cache, &init_lock, || {
            panic!("a successful bytecode cache must not compile again")
        });
        assert_eq!(third, Ok(&42));
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn plane_shaders_compile_and_are_cached() {
        let first = Pass::shader_bytecode().expect("plane shaders");
        let second = Pass::shader_bytecode().expect("cached plane shaders");
        assert!(std::ptr::eq(first.0.as_ptr(), second.0.as_ptr()));
        assert!(std::ptr::eq(first.1.as_ptr(), second.1.as_ptr()));
    }
}
