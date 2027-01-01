//! Host pipelines for title pipelines (decision 0007, step 3): the
//! title's graphics state with the translated shaders, under a root
//! signature of our own that the translated shaders' bindings define
//! (`larp_shader::emit`): per stage one block of root constants for the
//! user data, root views for the title's root views, static samplers for
//! the immediate samplers, and directly indexed heaps.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::sync::{Arc, LazyLock, OnceLock, RwLock};

use larp_shader::emit::{ROOT_CBV_SPACE, SAMPLER_SPACE, USER_DATA_SPACE};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::blobs::CreateOutcome;
use super::{Shader, Translated};
use crate::host::host;

#[cfg(test)]
#[path = "host/tests.rs"]
mod tests;

/// Root-descriptor flags for a non-tabled root parameter (`larpcity/larp` #5497):
/// read-only layer metadata root SRVs (`SLOT_STRIDES`, `SLOT_SHIFTS`) use
/// `DATA_STATIC_WHILE_SET_AT_EXECUTE`, letting drivers cache metadata loads
/// without volatile coherence overhead; all other descriptors stay `DATA_VOLATILE`.
fn root_descriptor_flags(
    kind: D3D12_ROOT_PARAMETER_TYPE,
    slot: u8,
) -> D3D12_ROOT_DESCRIPTOR_FLAGS {
    match kind {
        D3D12_ROOT_PARAMETER_TYPE_SRV
            if matches!(slot, larp_shader::emit::SLOT_STRIDES | larp_shader::emit::SLOT_SHIFTS) =>
        {
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE
        }
        _ => D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
    }
}

/// A stream's graphics state, owned (the title's stream lives only for the
/// creation call). Subobjects the stream leaves out keep D3D12's defaults.
pub(crate) struct GraphicsState {
    blend: D3D12_BLEND_DESC,
    sample_mask: u32,
    rasterizer: D3D12_RASTERIZER_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC,
    depth_bounds: bool,
    /// Input elements, their names pointing into `names`.
    inputs: Vec<D3D12_INPUT_ELEMENT_DESC>,
    names: Vec<CString>,
    strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE,
    pub(crate) topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE,
    pub(crate) targets: D3D12_RT_FORMAT_ARRAY,
    depth_format: DXGI_FORMAT,
    /// True when the console stream requested 16-bit depth (`118`, mapped to
    /// 24-bit D24 `45` on PC), so `DepthBias` scales by 256 regardless of
    /// subobject order.
    title_depth_118: bool,
    samples: DXGI_SAMPLE_DESC,
}

// SAFETY: `inputs`'s `SemanticName` pointers reference the `CString` heap buffers owned by
// `names`; after construction the state is only read.
unsafe impl Send for GraphicsState {}
// SAFETY: as above.
unsafe impl Sync for GraphicsState {}

impl Default for GraphicsState {
    fn default() -> Self {
        let target = D3D12_RENDER_TARGET_BLEND_DESC {
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ZERO,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let keep = D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        };
        GraphicsState {
            blend: D3D12_BLEND_DESC {
                RenderTarget: [target; 8],
                ..Default::default()
            },
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_BACK,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            depth: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_LESS,
                StencilReadMask: 0xff,
                StencilWriteMask: 0xff,
                FrontFace: keep,
                BackFace: keep,
                ..Default::default()
            },
            depth_bounds: false,
            inputs: Vec::new(),
            names: Vec::new(),
            strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE_DISABLED,
            topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE_UNDEFINED,
            targets: D3D12_RT_FORMAT_ARRAY::default(),
            depth_format: DXGI_FORMAT_UNKNOWN,
            title_depth_118: false,
            samples: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
        }
    }
}

/// Integer render target formats: D3D12 cannot blend into them.
fn integer_format(f: DXGI_FORMAT) -> bool {
    matches!(
        f,
        DXGI_FORMAT_R32G32B32A32_UINT
            | DXGI_FORMAT_R32G32B32A32_SINT
            | DXGI_FORMAT_R32G32B32_UINT
            | DXGI_FORMAT_R32G32B32_SINT
            | DXGI_FORMAT_R16G16B16A16_UINT
            | DXGI_FORMAT_R16G16B16A16_SINT
            | DXGI_FORMAT_R32G32_UINT
            | DXGI_FORMAT_R32G32_SINT
            | DXGI_FORMAT_R10G10B10A2_UINT
            | DXGI_FORMAT_R8G8B8A8_UINT
            | DXGI_FORMAT_R8G8B8A8_SINT
            | DXGI_FORMAT_R16G16_UINT
            | DXGI_FORMAT_R16G16_SINT
            | DXGI_FORMAT_R32_UINT
            | DXGI_FORMAT_R32_SINT
            | DXGI_FORMAT_R8G8_UINT
            | DXGI_FORMAT_R8G8_SINT
            | DXGI_FORMAT_R16_UINT
            | DXGI_FORMAT_R16_SINT
            | DXGI_FORMAT_R8_UINT
            | DXGI_FORMAT_R8_SINT
    )
}

/// The title's blend state as the host takes it: blending off on integer
/// render targets. The console ignores blending there, and titles leave it
/// on (the world sets it on an `R8_UINT` target), but D3D12 does not allow
/// it: vkd3d-proton refuses such a pipeline with `E_INVALIDARG` ("using
/// integer format is not supported"), and its draws are lost. With one
/// description for every target, each target gets its own copy so the
/// others keep theirs.
///
/// On an Intel card under Windows ([`crate::host::is_intel`]) a target that
/// is no integer one and has write mask 0 also gets a blend that writes what
/// is there ([`host_blend_for`]).
fn host_blend(blend: &D3D12_BLEND_DESC, targets: &D3D12_RT_FORMAT_ARRAY) -> D3D12_BLEND_DESC {
    host_blend_for(blend, targets, crate::host::is_intel())
}

/// [`host_blend`] for a host that is (`intel`) or is not an Intel card under
/// Windows. Not Intel, the description is what it was before the flag: the
/// title's, or that with blending off on integer targets.
///
/// Intel's Windows compiler (`igc-default64.dll`, driver 32.0.101.9175 on an
/// Arc B580; #2246, #3990) reads a null pointer (`+0x79341f`, `+0xb354f5`; or
/// ends with `0xc0000409`) compiling a pixel shader with a discard into a
/// pipeline where a target that is no integer one has
/// `RenderTargetWriteMask == 0`: it drops the masked `SV_Target` output while
/// compiling and then reads it. Such a target gets all channels written with
/// `0 * source + 1 * destination` instead, which keeps the output and leaves
/// the target's pixels as they are (found and written by Zum0DePapaya, #3990).
fn host_blend_for(blend: &D3D12_BLEND_DESC, targets: &D3D12_RT_FORMAT_ARRAY, intel: bool) -> D3D12_BLEND_DESC {
    let count = (targets.NumRenderTargets as usize).min(8);
    let per_target = blend.IndependentBlendEnable.as_bool();
    // (By value: the title's description of target `i`.)
    let of = |i: usize| blend.RenderTarget[if per_target { i } else { 0 }];
    let integer_blend = (0..count).any(|i| integer_format(targets.RTFormats[i]) && of(i).BlendEnable.as_bool());
    let masked =
        intel && (0..count).any(|i| !integer_format(targets.RTFormats[i]) && of(i).RenderTargetWriteMask == 0);
    if !integer_blend && !masked {
        return *blend;
    }
    let mut host = *blend;
    if !per_target {
        host.IndependentBlendEnable = true.into();
        host.RenderTarget = [blend.RenderTarget[0]; 8];
    }
    if integer_blend {
        for i in 0..count {
            if integer_format(targets.RTFormats[i]) {
                host.RenderTarget[i].BlendEnable = false.into();
            }
        }
    }
    if masked {
        for i in 0..count {
            if !integer_format(targets.RTFormats[i]) && host.RenderTarget[i].RenderTargetWriteMask == 0 {
                host.RenderTarget[i] = D3D12_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: true.into(),
                    LogicOpEnable: false.into(),
                    SrcBlend: D3D12_BLEND_ZERO,
                    DestBlend: D3D12_BLEND_ONE,
                    BlendOp: D3D12_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D12_BLEND_ZERO,
                    DestBlendAlpha: D3D12_BLEND_ONE,
                    BlendOpAlpha: D3D12_BLEND_OP_ADD,
                    LogicOp: D3D12_LOGIC_OP_NOOP,
                    RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
                };
            }
        }
    }
    host
}

/// The cable mesh program (`MSNC_VS_Cable`) and its dithered cross-fade pixel
/// program: AMD's Windows driver hangs RDNA 3 cards in this pipeline's draws
/// when conservative rasterization is enabled (#772).
const CABLE_MESH: &str = "38ad582f523fd7cf";
const CABLE_PIXEL: &str = "d42a2d8a9d2c954a";

/// Whether `(vendor, device_id, on_wine)` is a native Windows AMD RDNA 3 GPU
/// (Navi 31 `0x7440..=0x745f`, Navi 32 `0x7460..=0x747f`, Navi 33 `0x7480..=0x749f`).
fn is_windows_rdna3(vendor: u32, device_id: u32, on_wine: bool) -> bool {
    !on_wine && vendor == 0x1002 && (0x7440..=0x749f).contains(&device_id)
}

/// Whether a mesh pipeline drops conservative rasterization to avoid the
/// Windows RDNA 3 cable-mesh hang (#772): strictly Windows RDNA 3 + cable mesh
/// `38ad582f523fd7cf` + pixel `d42a2d8a9d2c954a`. Zero impact on Intel, NVIDIA,
/// Wine/Proton, other AMD generations, or other shaders.
fn leave_out_mesh_conservative_raster(
    vendor: u32,
    device_id: u32,
    on_wine: bool,
    mesh_hash: &str,
    pixel_hash: Option<&str>,
) -> bool {
    is_windows_rdna3(vendor, device_id, on_wine)
        && mesh_hash.eq_ignore_ascii_case(CABLE_MESH)
        && pixel_hash.is_some_and(|ps| ps.eq_ignore_ascii_case(CABLE_PIXEL))
}

/// The rasterizer state of a mesh pipeline and the state text its blob is named by: with
/// `leave_out`, conservative rasterization off where `raster` has it on, and the text saying
/// so, so that the two pipelines never share a blob. Everything else, and a pipeline that does
/// not ask for it, keeps both as they are.
fn mesh_raster(
    mut raster: D3D12_RASTERIZER_DESC,
    mut state: String,
    leave_out: bool,
) -> (D3D12_RASTERIZER_DESC, String, bool) {
    let changed = leave_out && raster.ConservativeRaster == D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON;
    if changed {
        raster.ConservativeRaster = D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF;
        state.push_str(" conservative off");
    }
    (raster, state, changed)
}

/// Front-glass read-only mesh pixel shaders whose depth test compares against a
/// PS-interpolated `SV_Position.z` prepass copied into `D32_FLOAT_S8X24_UINT`.
/// On native Windows Intel Xe2-HPG, fixed-function HW depth differs from PS
/// `SV_Position.z` by `{-1, 0, +1}` ULP, causing pixel holes under `GREATER_EQUAL`
/// (`1af4`) and `EQUAL` (`c720`).
const INTEL_GLASS_SHADE_PIXEL: &str = "1af4a50c7fb40c97";
const INTEL_GLASS_REFRACT_PIXEL: &str = "c720c39d47924869";
const INTEL_GLASS_DEPTH_BIAS: i32 = 2;

/// Tolerates the `+/-1` ULP Intel Xe2-HPG fixed-function vs PS `SV_Position.z`
/// depth interpolator mismatch on read-only front-glass mesh passes, appending
/// a distinct suffix to `state` so mutated Intel PSO blobs never collide with
/// unmutated cached blobs.
fn mesh_intel_glass_depth(
    is_intel: bool,
    pixel_hash: Option<&str>,
    depth_format: DXGI_FORMAT,
    mut raster: D3D12_RASTERIZER_DESC,
    mut depth: D3D12_DEPTH_STENCIL_DESC,
    mut state: String,
) -> (D3D12_RASTERIZER_DESC, D3D12_DEPTH_STENCIL_DESC, String, bool) {
    if !is_intel
        || !matches!(
            depth_format,
            DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_D32_FLOAT
        )
        || !depth.DepthEnable.as_bool()
        || depth.DepthWriteMask != D3D12_DEPTH_WRITE_MASK_ZERO
        || raster.DepthBias != 0
    {
        return (raster, depth, state, false);
    }
    match pixel_hash {
        Some(ps)
            if ps.eq_ignore_ascii_case(INTEL_GLASS_SHADE_PIXEL)
                && depth.DepthFunc == D3D12_COMPARISON_FUNC_GREATER_EQUAL =>
        {
            raster.DepthBias = INTEL_GLASS_DEPTH_BIAS;
            raster.DepthBiasClamp = 0.0;
            state.push_str(" intel glass depth bias +2");
            (raster, depth, state, true)
        }
        Some(ps)
            if ps.eq_ignore_ascii_case(INTEL_GLASS_REFRACT_PIXEL)
                && depth.DepthFunc == D3D12_COMPARISON_FUNC_EQUAL =>
        {
            depth.DepthFunc = D3D12_COMPARISON_FUNC_GREATER_EQUAL;
            raster.DepthBias = INTEL_GLASS_DEPTH_BIAS;
            raster.DepthBiasClamp = 0.0;
            state.push_str(" intel glass depth ge bias +2");
            (raster, depth, state, true)
        }
        _ => (raster, depth, state, false),
    }
}

fn depth_stencil1(d: &D3D12_DEPTH_STENCIL_DESC, depth_bounds: bool) -> D3D12_DEPTH_STENCIL_DESC1 {
    D3D12_DEPTH_STENCIL_DESC1 {
        DepthEnable: d.DepthEnable,
        DepthWriteMask: d.DepthWriteMask,
        DepthFunc: d.DepthFunc,
        StencilEnable: d.StencilEnable,
        StencilReadMask: d.StencilReadMask,
        StencilWriteMask: d.StencilWriteMask,
        FrontFace: d.FrontFace,
        BackFace: d.BackFace,
        DepthBoundsTestEnable: depth_bounds.into(),
    }
}

impl GraphicsState {
    /// Whether a draw can set the quad sample mask with this pipeline (the
    /// title's dithered fade-in, `super::quad_pipeline`): depth-tested,
    /// depth format 20, triangles, one sample. Every quad mask variant seen
    /// in a catalog was of such a pipeline, but most pipelines of that kind
    /// never get one asked for.
    pub(crate) fn takes_quad_mask(&self) -> bool {
        self.depth.DepthEnable.as_bool() && self.depth_format.0 == 20 && self.topology.0 == 3 && self.samples.Count == 1
    }

    /// Takes in one subobject of a stream: its type, then its data at +4
    /// (+8 for those holding pointers). Whether it took anything from it.
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`.
    pub(crate) unsafe fn read(&mut self, kind: u32, at: *const u8) -> bool {
        // SAFETY: the caller passes a whole subobject.
        unsafe {
            let data = at.add(4);
            match kind {
                8 => self.blend = data.cast::<D3D12_BLEND_DESC>().read_unaligned(),
                9 => self.sample_mask = data.cast::<u32>().read_unaligned(),
                10 => self.rasterizer = data.cast::<D3D12_RASTERIZER_DESC>().read_unaligned(),
                11 => {
                    self.depth = data.cast::<D3D12_DEPTH_STENCIL_DESC>().read_unaligned();
                    self.depth_bounds = false;
                }
                21 => {
                    let d = data.cast::<D3D12_DEPTH_STENCIL_DESC1>().read_unaligned();
                    self.depth_bounds = d.DepthBoundsTestEnable.as_bool();
                    self.depth = D3D12_DEPTH_STENCIL_DESC {
                        DepthEnable: d.DepthEnable,
                        DepthWriteMask: d.DepthWriteMask,
                        DepthFunc: d.DepthFunc,
                        StencilEnable: d.StencilEnable,
                        StencilReadMask: d.StencilReadMask,
                        StencilWriteMask: d.StencilWriteMask,
                        FrontFace: d.FrontFace,
                        BackFace: d.BackFace,
                    };
                }
                12 => {
                    let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                    if layout.pInputElementDescs.is_null() {
                        return false;
                    }
                    let elements = std::slice::from_raw_parts(
                        layout.pInputElementDescs,
                        layout.NumElements as usize,
                    );
                    self.names = elements
                        .iter()
                        .map(|e| CStr::from_ptr(e.SemanticName.0.cast()).to_owned())
                        .collect();
                    self.inputs = elements
                        .iter()
                        .zip(&self.names)
                        .map(|(e, name)| D3D12_INPUT_ELEMENT_DESC {
                            SemanticName: PCSTR(name.as_ptr().cast()),
                            Format: DXGI_FORMAT(
                                crate::resource::pc_format(e.Format.0 as u32) as i32
                            ),
                            ..*e
                        })
                        .collect();
                }
                13 => {
                    self.strip_cut =
                        D3D12_INDEX_BUFFER_STRIP_CUT_VALUE(data.cast::<i32>().read_unaligned())
                }
                14 => {
                    self.topology =
                        D3D12_PRIMITIVE_TOPOLOGY_TYPE(data.cast::<i32>().read_unaligned())
                }
                15 => {
                    self.targets = data.cast::<D3D12_RT_FORMAT_ARRAY>().read_unaligned();
                    for f in &mut self.targets.RTFormats {
                        f.0 = crate::resource::target_format(crate::resource::pc_format(
                            f.0 as u32,
                        )) as i32;
                    }
                }
                16 => {
                    let f = data.cast::<u32>().read_unaligned();
                    self.title_depth_118 = f == 118;
                    self.depth_format = DXGI_FORMAT(crate::resource::pc_format(f) as i32);
                }
                17 => self.samples = data.cast::<DXGI_SAMPLE_DESC>().read_unaligned(),
                _ => return false,
            }
        }
        true
    }

    /// Installs input layout elements directly from owned semantic names and
    /// `[semantic_index, format, input_slot, aligned_byte_offset, input_slot_class, instance_data_step_rate]`
    /// records (matching `read(12, ...)` without an intermediate copy).
    pub(crate) fn set_input_layout(
        &mut self,
        names: Vec<CString>,
        fields: impl IntoIterator<Item = [u32; 6]>,
    ) {
        self.names = names;
        self.inputs = self
            .names
            .iter()
            .zip(fields)
            .map(|(name, f)| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                SemanticIndex: f[0],
                Format: DXGI_FORMAT(crate::resource::pc_format(f[1]) as i32),
                InputSlot: f[2],
                AlignedByteOffset: f[3],
                InputSlotClass: D3D12_INPUT_CLASSIFICATION(f[4] as i32),
                InstanceDataStepRate: f[5],
            })
            .collect();
    }

    /// Host rasterizer state: when the console requested 16-bit depth (`118`,
    /// mapped to 24-bit D24 `45` on PC), scale non-zero `DepthBias` by 256
    /// (saturating) so lamp/headlight shadow bias matches console depth steps
    /// regardless of subobject order.
    pub(crate) fn host_rasterizer(&self) -> D3D12_RASTERIZER_DESC {
        let mut r = self.rasterizer;
        if self.title_depth_118 && r.DepthBias != 0 {
            r.DepthBias = r.DepthBias.saturating_mul(256);
        }
        r
    }

    /// Everything the state holds, as text: part of a pipeline's name in
    /// its blob on disk and of the key a title pipeline has across runs.
    pub(crate) fn describe(&self) -> String {
        let inputs: Vec<String> = self
            .inputs
            .iter()
            .zip(&self.names)
            .map(|(e, name)| {
                format!(
                    "{name:?} {} {} {} {} {} {}",
                    e.SemanticIndex, e.Format.0, e.InputSlot, e.AlignedByteOffset, e.InputSlotClass.0, e.InstanceDataStepRate
                )
            })
            .collect();
        let bounds = if self.depth_bounds {
            " depth-bounds"
        } else {
            ""
        };
        format!(
            "{:?} {} {:?} {:?}{bounds} {inputs:?} {} {} {:?} {} {:?}",
            self.blend,
            self.sample_mask,
            self.host_rasterizer(),
            self.depth,
            self.strip_cut.0,
            self.topology.0,
            self.targets,
            self.depth_format.0,
            self.samples
        )
    }

    fn depth1(&self) -> D3D12_DEPTH_STENCIL_DESC1 {
        depth_stencil1(&self.depth, self.depth_bounds)
    }

    /// The vertex buffer slots the input layout reads.
    fn slots(&self) -> u32 {
        self.inputs
            .iter()
            .fold(0, |m, e| m | 1 << e.InputSlot.min(31))
    }

    /// The input elements with their byte offsets worked out.
    fn elements(&self) -> Vec<Input> {
        let mut next = [0u32; 32];
        self.inputs
            .iter()
            .map(|e| {
                let slot = e.InputSlot.min(31) as usize;
                let format = e.Format.0 as u32;
                let offset = if e.AlignedByteOffset == D3D12_APPEND_ALIGNED_ELEMENT {
                    next[slot]
                } else {
                    e.AlignedByteOffset
                };
                let bytes = crate::resource::element(format).map_or(0, |(b, _)| b as u32);
                // Saturating: a catalog record can name an offset near
                // u32::MAX, which wrapped (or panicked in debug) here.
                next[slot] = offset.saturating_add(bytes);
                Input {
                    slot: slot as u32,
                    offset,
                    format,
                    per_instance: e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                }
            })
            .collect()
    }
}

/// One input element: vertex buffer slot, byte offset, format.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Input {
    pub(crate) slot: u32,
    pub(crate) offset: u32,
    pub(crate) format: u32,
    pub(crate) per_instance: bool,
}

/// The console's own primitive topology types.
const RECTANGLES: i32 = 19;
const QUADS: i32 = 32;

/// One stage of a host pipeline and where its bindings go.
pub(crate) struct Stage {
    pub(crate) shader: Arc<Shader>,
    /// The root parameter of its user data, and its size in dwords.
    pub(crate) user_data: Option<(u32, u32)>,
    /// Root parameters of its root views: (title root parameter, ours).
    pub(crate) root_cbvs: Vec<(u8, u32)>,
    pub(crate) root_srvs: Vec<(u8, u32)>,
    /// Root UAVs: one-view tables.
    pub(crate) root_uavs: Vec<(u8, u32)>,
    /// The program walks structures by the sites table
    /// (`larp_shader::emit::sites::listed`) and binds no host structure
    /// view: what `crate::rt::walks_bound` is told of at each bind.
    pub(crate) walks_listed: bool,
    /// Its replacement picks structures from the view heap
    /// (`crate::shader_replace::heap_structures`): each bind keeps what the
    /// heap's structure slots show (`crate::rt::heap_structures`).
    pub(crate) heap_structures: bool,
    /// The stage runs its program's quad mask variant (`Shader::quad_translated`).
    pub(crate) quad: bool,
    /// The stage fell back once from a rejected `GC_7` replacement PSO to its
    /// preserved original translated shader and interface (`Translated::fallback`).
    pub(crate) fallback: bool,
    /// What a bind reads of the stage's program ([`Plan`]).
    pub(crate) plan: Plan,
}

/// What a bind of a stage reads of its program alone, laid out once when
/// the host pipeline is made (`crate::draw`'s `bind` and `table_lists`).
pub(crate) struct Plan {
    /// It reads its view tables through lists (`t<SLOT_TABLES>`).
    pub(crate) lists: bool,
    /// It reads title memory by address (`t<SLOT_MEMORY>`); it traces a
    /// host structure (a structure view's root SRV).
    pub(crate) memory: bool,
    pub(crate) structures: bool,
    /// The root SRV slots whose raw view's early bytes the shader adds
    /// (`USER_VIEW_BIAS`), one bit per slot.
    pub(crate) biased: [u64; 4],
    /// The user-data entry that holds structure view k's title address:
    /// (root parameter, dword).
    pub(crate) structure_user: [Option<(u8, u32)>; larp_shader::emit::sites::RTAS_VIEWS as usize],
    /// The used-resource entries read through tables.
    pub(crate) table_used: Vec<larp_shader::UsedResource>,
    /// The tables whose user-data dword the stage reads or whose entries it
    /// names, by root parameter in order.
    pub(crate) tables: Vec<TablePlan>,
}

/// One table of a [`Plan`].
pub(crate) struct TablePlan {
    pub(crate) slot: u8,
    /// Its used-resource entries.
    pub(crate) used: Vec<larp_shader::UsedResource>,
    /// The kind the stage names entry k as (its first used-resource entry
    /// there), for k up to the highest entry it names.
    pub(crate) named: Vec<Option<larp_shader::ResourceType>>,
    /// The entries it names, a bit each (entry k: bit k % 64 of word
    /// k / 64): what a bind tests a list's owed entries against.
    pub(crate) named_bits: Vec<u64>,
    /// The views it picks by a root constant (`root_indexed_views`).
    pub(crate) indexed: Vec<larp_shader::resource::RootIndexedView>,
    /// The entries the shader moves halves through (`half_views`), in order,
    /// each once; and their dwords as the shader gives them.
    pub(crate) halves: Vec<u32>,
    pub(crate) half_dwords: Vec<u32>,
    /// The entries whose dword the shader takes as a view's slot alone
    /// (`slot_views`), as bits (entry k is bit k % 64 of word k / 64);
    /// `every_slot`: every entry of the table. At the others a buffer
    /// view's bytes may be named by their place.
    pub(crate) slot_bits: Vec<u64>,
    pub(crate) every_slot: bool,
    /// The constant views in the table the shader reads (`constant_reads`):
    /// dword of the view, end of its reads at fixed offsets, reads at
    /// computed ones. Diagnostics builds.
    #[cfg(feature = "diagnostics")]
    pub(crate) constant_reads: Vec<(u32, u32, u32)>,
}

impl Plan {
    fn of(t: &Translated) -> Plan {
        use larp_shader::RootType;
        use larp_shader::emit::{SLOT_MEMORY, SLOT_TABLES, USER_VIEW_BIAS, sites};
        let host = &t.host;
        let mut biased = [0u64; 4];
        for u in host.user_data.iter().filter(|u| u.root == RootType::Other(USER_VIEW_BIAS)) {
            biased[usize::from(u.slot / 64)] |= 1 << (u.slot % 64);
        }
        let mut structure_user = [None; sites::RTAS_VIEWS as usize];
        for (k, user) in structure_user.iter_mut().enumerate() {
            *user = host
                .user_data
                .iter()
                .find(|u| u.root == RootType::Other(sites::USER_RTAS + k as u32))
                .map(|u| (u.slot, u.dword));
        }
        let table_used: Vec<_> = t.used.iter().filter(|u| u.root == RootType::Table).copied().collect();
        let mut slots: Vec<u8> = host
            .user_data
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| u.slot)
            .chain(table_used.iter().map(|u| u.slot))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let tables = slots
            .into_iter()
            .map(|slot| {
                let used: Vec<_> = table_used.iter().filter(|u| u.slot == slot).copied().collect();
                let mut named = Vec::new();
                for u in &used {
                    let k = (u.table_offset_dwords / 8) as usize;
                    if named.len() <= k {
                        named.resize(k + 1, None);
                    }
                    named[k].get_or_insert(u.kind);
                }
                let mut named_bits = vec![0u64; named.len().div_ceil(64)];
                for (k, _) in named.iter().enumerate().filter(|(_, kind)| kind.is_some()) {
                    named_bits[k / 64] |= 1 << (k % 64);
                }
                let half_dwords: Vec<u32> = host.half_views.iter().filter(|h| h.0 == slot).map(|h| h.1).collect();
                let mut halves: Vec<u32> = half_dwords.iter().map(|d| d / 8).collect();
                halves.sort_unstable();
                halves.dedup();
                TablePlan {
                    slot,
                    used,
                    named,
                    named_bits,
                    indexed: host.root_indexed_views.iter().filter(|v| v.table_slot == slot).copied().collect(),
                    halves,
                    half_dwords,
                    slot_bits: {
                        let mut bits = Vec::new();
                        for v in host.slot_views.iter().filter(|v| v.0 == slot && v.1 != larp_shader::emit::EVERY_ENTRY) {
                            let at = v.1 as usize / 64;
                            if bits.len() <= at {
                                bits.resize(at + 1, 0u64);
                            }
                            bits[at] |= 1 << (v.1 % 64);
                        }
                        bits
                    },
                    every_slot: host.slot_views.contains(&(slot, larp_shader::emit::EVERY_ENTRY)),
                    #[cfg(feature = "diagnostics")]
                    constant_reads: host
                        .constant_reads
                        .iter()
                        .filter(|r| r.0 == slot)
                        .map(|&(_, dword, end, computed)| (dword, end, computed))
                        .collect(),
                }
            })
            .collect();
        Plan {
            lists: host.root_srvs.contains(&SLOT_TABLES),
            memory: host.root_srvs.contains(&SLOT_MEMORY),
            structures: host.root_srvs.iter().any(|&s| sites::is_rtas_slot(s)),
            biased,
            structure_user,
            table_used,
            tables,
        }
    }

    /// Whether the shader adds the early bytes of root SRV `slot`'s raw view.
    pub(crate) fn biased(&self, slot: u8) -> bool {
        self.biased[usize::from(slot / 64)] & 1 << (slot % 64) != 0
    }
}

/// Whether a pipeline stage should inherit replacement-only `heap_structures`
/// tracking: true only when the bound variant actually came from a shader
/// replacement (`translated.replaced`), never for translated fallbacks such as
/// quad-masked pixel variants.
pub(super) fn stage_heap_structures(translated: &Translated, hash: &str) -> bool {
    translated.replaced && crate::shader_replace::heap_structures(hash)
}

impl Stage {
    pub(crate) fn translated(&self) -> &Translated {
        let t = if self.quad { self.shader.quad_translated() } else { self.shader.translated() }
            .expect("host pipelines are made from translated shaders");
        if self.fallback {
            t.fallback.as_deref().unwrap_or(t)
        } else {
            t
        }
    }
}

/// Executes a single scoped fallback retry ONLY when a primary compute PSO call
/// returns `CreateOutcome::OtherError` and a preserved original `GC_7` fallback
/// exists. Never retries on `Ok`, `PassedOver`, `Cancelled`, `OutOfMemory`,
/// or `DeviceRemoved`, and never recurses.
fn gc7_retry_compute_pso<T, F>(
    has_fallback: bool,
    primary: CreateOutcome<T>,
    retry_once: F,
) -> (CreateOutcome<T>, bool)
where
    F: FnOnce() -> CreateOutcome<T>,
{
    match primary {
        CreateOutcome::OtherError(_) if has_fallback => (retry_once(), true),
        other => (other, false),
    }
}

/// Rebuilds a single compute stage + root signature + serialized root blob from
/// a preserved original translated `Translated` fallback (never reusing replaced
/// root/code or `heap_structures`).
fn build_compute_fallback_root(
    shader: &Arc<Shader>,
    translated: &Translated,
    host: &crate::host::Host,
    is_amd: bool,
) -> Result<(Stage, ID3D12RootSignature, Vec<u8>), CreateOutcome<ID3D12PipelineState>> {
    let t = &translated.host;
    let visibility = D3D12_SHADER_VISIBILITY_ALL;
    let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
    let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
    let mut samplers = Vec::new();
    let mut stage = Stage {
        shader: shader.clone(),
        user_data: None,
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        walks_listed: !t.root_srvs.iter().any(|&s| larp_shader::emit::sites::is_rtas_slot(s))
            && u64::from_str_radix(&shader.hash, 16).is_ok_and(larp_shader::emit::sites::listed),
        heap_structures: false,
        quad: false,
        fallback: true,
        plan: Plan::of(translated),
    };
    let dwords = t.user_data_dwords();
    if dwords > 0 {
        stage.user_data = Some((params.len() as u32, dwords));
        params.push(user_data_param(dwords, visibility));
    }
    for (slots, kind, out) in [
        (&t.root_cbvs, D3D12_ROOT_PARAMETER_TYPE_CBV, &mut stage.root_cbvs),
        (&t.root_srvs, D3D12_ROOT_PARAMETER_TYPE_SRV, &mut stage.root_srvs),
        (&t.root_uavs, D3D12_ROOT_PARAMETER_TYPE_UAV, &mut stage.root_uavs),
    ] {
        for &slot in slots {
            let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
            let tabled = if uav {
                !(slot == larp_shader::emit::SLOT_FAULTS
                    || slot == larp_shader::emit::sites::SLOT_RT_COUNTS
                    || crate::rt::is_positions_slot(slot))
            } else {
                kind == D3D12_ROOT_PARAMETER_TYPE_SRV && slot == larp_shader::emit::SLOT_TABLES
            };
            if tabled {
                ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                    RangeType: if uav {
                        D3D12_DESCRIPTOR_RANGE_TYPE_UAV
                    } else {
                        D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                    },
                    NumDescriptors: 1,
                    BaseShaderRegister: u32::from(slot),
                    RegisterSpace: ROOT_CBV_SPACE,
                    Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                        | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                    OffsetInDescriptorsFromTableStart: 0,
                }));
                let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last().expect("pushed range");
                out.push((slot, params.len() as u32));
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: range,
                        },
                    },
                    ShaderVisibility: visibility,
                });
                continue;
            }
            out.push((slot, params.len() as u32));
            params.push(D3D12_ROOT_PARAMETER1 {
                ParameterType: kind,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: u32::from(slot),
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: root_descriptor_flags(kind, slot),
                    },
                },
                ShaderVisibility: visibility,
            });
        }
    }
    let places = super::samplers::places(&host.device, &t.static_samplers);
    for (n, s) in t.static_samplers.iter().enumerate() {
        samplers.push(D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER(s.filter as i32),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
            AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
            AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
            MipLODBias: s.mip_lod_bias,
            MaxAnisotropy: s.max_anisotropy,
            ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
            BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
            MinLOD: s.min_lod,
            MaxLOD: s.max_lod,
            ShaderRegister: n as u32,
            RegisterSpace: SAMPLER_SPACE,
            ShaderVisibility: visibility,
        });
    }
    if is_amd {
        note_root_cost(&params);
    }
    let (root, mut root_blob) =
        root_signature(&host.device, &params, &samplers, true, D3D12_ROOT_SIGNATURE_FLAG_NONE)
            .map_err(|e| {
                // SAFETY: plain query on a live D3D12 device.
                super::blobs::classify_create_error::<ID3D12PipelineState>(e, || unsafe {
                    host.device.GetDeviceRemovedReason()
                })
            })?;
    root_blob.extend(places);
    Ok((stage, root, root_blob))
}

fn depth_stencil_writes(d: &D3D12_DEPTH_STENCIL_DESC) -> bool {
    (d.DepthEnable.as_bool() && d.DepthWriteMask == D3D12_DEPTH_WRITE_MASK_ALL)
        || (d.StencilEnable.as_bool() && d.StencilWriteMask != 0)
}

/// Safe holder for a host pipeline's D3D12 PSO.
/// Battlemage (Xe2), NVIDIA, and AMD always use [`PsoSlot::Static`] (zero locks,
/// zero overhead). Small-card Alchemist (`< 10 GiB`) under `LARP_PIPELINE_TRIM`
/// uses [`PsoSlot::Trimmable`].
pub(crate) enum PsoSlot {
    Static(ID3D12PipelineState),
    Trimmable(std::sync::RwLock<Option<ID3D12PipelineState>>),
}

/// Borrowed static PSO or cloned COM handle from a trimmable slot.
pub(crate) enum PsoRef<'a> {
    Static(&'a ID3D12PipelineState),
    Owned(ID3D12PipelineState),
}

impl std::ops::Deref for PsoRef<'_> {
    type Target = ID3D12PipelineState;

    #[inline]
    fn deref(&self) -> &ID3D12PipelineState {
        match self {
            PsoRef::Static(p) => p,
            PsoRef::Owned(p) => p,
        }
    }
}

impl PsoSlot {
    #[inline]
    pub(crate) fn new(pso: ID3D12PipelineState, trimmable: bool) -> Self {
        if trimmable {
            PsoSlot::Trimmable(std::sync::RwLock::new(Some(pso)))
        } else {
            PsoSlot::Static(pso)
        }
    }

    #[inline]
    pub(crate) fn get(&self) -> Option<PsoRef<'_>> {
        match self {
            PsoSlot::Static(p) => Some(PsoRef::Static(p)),
            PsoSlot::Trimmable(lock) => lock
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .map(PsoRef::Owned),
        }
    }

    #[inline]
    pub(crate) fn raw_ptr(&self) -> Option<usize> {
        use windows::core::Interface;
        match self {
            PsoSlot::Static(p) => Some(p.as_raw() as usize),
            PsoSlot::Trimmable(lock) => lock
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|p| p.as_raw() as usize),
        }
    }

    #[inline]
    pub(crate) fn is_present(&self) -> bool {
        match self {
            PsoSlot::Static(_) => true,
            PsoSlot::Trimmable(lock) => lock.read().unwrap_or_else(|e| e.into_inner()).is_some(),
        }
    }

    #[inline]
    pub(crate) fn take(&self) -> Option<ID3D12PipelineState> {
        match self {
            PsoSlot::Static(_) => None,
            PsoSlot::Trimmable(lock) => lock.write().unwrap_or_else(|e| e.into_inner()).take(),
        }
    }

    #[inline]
    pub(crate) fn into_pso(self) -> ID3D12PipelineState {
        match self {
            PsoSlot::Static(p) => p,
            PsoSlot::Trimmable(lock) => lock
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("freshly created trimmable pipeline slot must hold a PSO"),
        }
    }

    #[inline]
    pub(crate) fn put(&self, pso: ID3D12PipelineState) {
        if let PsoSlot::Trimmable(lock) = self {
            *lock.write().unwrap_or_else(|e| e.into_inner()) = Some(pso);
        }
    }
}

pub(crate) struct HostPipeline {
    /// A compute pipeline (else graphics).
    pub(crate) compute: bool,
    /// A mesh pipeline (graphics without vertex input).
    pub(crate) mesh: bool,
    /// A hair resolve compute pipeline (`crate::hairtables`).
    pub(crate) hair_resolve: bool,
    /// Whether the pipeline has a bound depth-stencil target (`DSVFormat != UNKNOWN`).
    pub(crate) has_depth: bool,
    /// Whether the pipeline can write depth or stencil.
    pub(crate) depth_writes: bool,
    pub(crate) pso: PsoSlot,
    pub(crate) root: ID3D12RootSignature,
    /// Vertex, then pixel stage, or the compute stage.
    pub(crate) stages: Vec<Stage>,
    /// The vertex buffer slots it reads (bit per slot).
    pub(crate) slots: u32,
    pub(crate) inputs: Vec<Input>,
    /// Has the geometry stage that completes the console's rectangles
    /// (`larp_shader::emit::rect_list_gs`): its rectangle draws go out
    /// as the title gives them, three vertices a rectangle.
    pub(crate) rects: bool,
    /// Its shaders, for reports of slow submissions.
    pub(crate) name: String,
    /// Its depth, stencil, cull and blend state in short, for the frame
    /// listing (empty for compute).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) state: String,
    /// The title's sample count and sample mask for it (1 and all enabled for
    /// compute): what the quad sample mask is compared with
    /// (`crate::draw::State::quad_class`).
    pub(crate) samples: u32,
    pub(crate) sample_mask: u32,
    /// A quad mask variant (`super::quad_pipeline`) of a title pipeline with
    /// no pixel stage, which it was given (`super::quad_mask_stage`).
    pub(crate) quad_stage: bool,
    /// What the card's time spent in it goes under (`crate::cardzones::pipeline`): made at its
    /// first mark and kept for the run.
    pub(crate) card_name: std::sync::OnceLock<&'static str>,
}

/// Typed outcome of building a [`HostPipeline`], preserving `Cancelled`,
/// `DeviceRemoved`, `OutOfMemory`, and transient evicted-DXIL reload failures
/// instead of collapsing them to generic refusal.
pub(crate) enum HostCreateOutcome {
    Made(HostPipeline),
    PassedOver,
    Cancelled,
    TransientReload(String),
    DeviceRemoved(windows::core::Error),
    OutOfMemory(windows::core::Error),
    OtherError,
}

/// How [`with_rect_fallback`] ended.
#[derive(Debug)]
enum Fallback<T> {
    /// Made, with the rectangle geometry stage if the `bool`.
    Made(T, bool),
    /// Its blob is on disk: not made now (`super::blobs::unless_on_disk`),
    /// and not refused.
    PassedOver,
    /// Creation was cancelled (offline warm cancel, shutdown, or device loss):
    /// never fall back or count refusal.
    Cancelled,
    /// The host device was lost/removed: never fall back.
    DeviceRemoved(windows::core::Error),
    /// The host hit OOM after its bounded reclaim/retry: never fall back.
    OutOfMemory(windows::core::Error),
    /// The host refused it.
    Refused(windows::core::Error),
}

/// A graphics pipeline by `make(with_gs)`: with the rectangle geometry stage
/// if `gs`, once more without it (after `retrying`) ONLY when the host refused
/// it with a non-OOM, non-device-loss, non-cancelled error. `PassedOver`,
/// `Cancelled`, `DeviceRemoved`, and `OutOfMemory` short-circuit immediately
/// without fallback retries.
fn with_rect_fallback_outcome<T>(
    gs: bool,
    mut make: impl FnMut(bool) -> CreateOutcome<T>,
    retrying: impl FnOnce(),
) -> Fallback<T> {
    let first = make(gs);
    let (second, with_gs) = match first {
        CreateOutcome::Ok(pso) => return Fallback::Made(pso, gs),
        CreateOutcome::PassedOver => return Fallback::PassedOver,
        CreateOutcome::Cancelled => return Fallback::Cancelled,
        CreateOutcome::DeviceRemoved(e) => return Fallback::DeviceRemoved(e),
        CreateOutcome::OutOfMemory(e) => return Fallback::OutOfMemory(e),
        CreateOutcome::OtherError(_) if gs => {
            retrying();
            (make(false), false)
        }
        CreateOutcome::OtherError(e) => return Fallback::Refused(e),
    };
    match second {
        CreateOutcome::Ok(pso) => Fallback::Made(pso, with_gs),
        CreateOutcome::PassedOver => Fallback::PassedOver,
        CreateOutcome::Cancelled => Fallback::Cancelled,
        CreateOutcome::DeviceRemoved(e) => Fallback::DeviceRemoved(e),
        CreateOutcome::OutOfMemory(e) => Fallback::OutOfMemory(e),
        CreateOutcome::OtherError(e) => Fallback::Refused(e),
    }
}

#[cfg(test)]
fn with_rect_fallback<T>(
    gs: bool,
    mut make: impl FnMut(bool) -> windows::core::Result<T>,
    passed_over: impl Fn() -> bool,
    retrying: impl FnOnce(),
) -> Fallback<T> {
    with_rect_fallback_outcome(
        gs,
        |with_gs| match make(with_gs) {
            Ok(pso) => CreateOutcome::Ok(pso),
            Err(_) if passed_over() => CreateOutcome::PassedOver,
            Err(e) => CreateOutcome::OtherError(e),
        },
        retrying,
    )
}

fn should_clear_gs(has_rect_gs: bool, with_gs: bool) -> bool {
    has_rect_gs && !with_gs
}

/// Whether a triangle-mode retranslation (`made`) keeps the exact host bind
/// layout that the pipeline's root signature and draw-time bind plan were built
/// from (`own`).
fn bound_alike(
    made: &larp_shader::emit::HostShader,
    own: &larp_shader::emit::HostShader,
) -> bool {
    made.user_data == own.user_data
        && made.static_samplers == own.static_samplers
        && made.root_cbvs == own.root_cbvs
        && made.root_srvs == own.root_srvs
        && made.root_uavs == own.root_uavs
        && made.root_indexed_views == own.root_indexed_views
        && made.half_views == own.half_views
        && made.slot_views == own.slot_views
}

/// Validates a triangle-mode retranslation candidate against the stage's
/// original translation: rejects replacement stages (`t.replaced`) and
/// discards any candidate whose host bindings diverge from `own.host`.
fn accept_triangle_variant(
    own: Option<&Translated>,
    candidate: impl FnOnce() -> Option<larp_shader::emit::HostShader>,
    on_mismatch: impl FnOnce(),
) -> Option<larp_shader::emit::HostShader> {
    let own = own.filter(|t| !t.replaced)?;
    let made = candidate()?;
    if !bound_alike(&made, &own.host) {
        on_mismatch();
        return None;
    }
    Some(made)
}

/// Resolves triangle pairing when `!host_barycentrics()` and the pixel stage
/// requests triangle inputs: accepts a compatible producer (`tri_ms` / `tri_gs`),
/// else a compatible mode-2 stand-in (`tri_ps`), and returns `Err(())` so the
/// caller refuses the pipeline cleanly instead of creating an unpaired PSO.
fn resolve_triangle_pairing<P, S>(
    producer: Option<P>,
    standin: impl FnOnce() -> Option<S>,
) -> Result<(Option<P>, Option<S>), ()> {
    if producer.is_some() {
        return Ok((producer, None));
    }
    match standin() {
        Some(ps) => Ok((None, Some(ps))),
        None => Err(()),
    }
}

fn with_tri_gs_standin_fallback_outcome<T, S>(
    made: Fallback<T>,
    has_tri_gs: bool,
    translate_standin: impl FnOnce() -> Option<S>,
    mut make_standin: impl FnMut(&S) -> CreateOutcome<T>,
    retrying: impl FnOnce(&windows::core::Error),
) -> Fallback<T> {
    let e = match made {
        Fallback::Refused(e) if has_tri_gs => e,
        other => return other,
    };
    if super::blobs::create_cancelled() {
        return Fallback::Cancelled;
    }
    let Some(standin) = translate_standin() else {
        return Fallback::Refused(e);
    };
    if super::blobs::create_cancelled() {
        return Fallback::Cancelled;
    }
    retrying(&e);
    match make_standin(&standin) {
        CreateOutcome::Ok(pso) => Fallback::Made(pso, false),
        CreateOutcome::PassedOver => Fallback::PassedOver,
        CreateOutcome::Cancelled => Fallback::Cancelled,
        CreateOutcome::DeviceRemoved(e2) => Fallback::DeviceRemoved(e2),
        CreateOutcome::OutOfMemory(e2) => Fallback::OutOfMemory(e2),
        CreateOutcome::OtherError(e2) => Fallback::Refused(e2),
    }
}

#[cfg(test)]
fn with_tri_gs_standin_fallback<T, S>(
    made: Fallback<T>,
    has_tri_gs: bool,
    translate_standin: impl FnOnce() -> Option<S>,
    mut make_standin: impl FnMut(&S) -> windows::core::Result<T>,
    passed_over: impl Fn() -> bool,
    retrying: impl FnOnce(&windows::core::Error),
) -> Fallback<T> {
    with_tri_gs_standin_fallback_outcome(
        made,
        has_tri_gs,
        translate_standin,
        |standin| match make_standin(standin) {
            Ok(pso) => CreateOutcome::Ok(pso),
            Err(_) if passed_over() => CreateOutcome::PassedOver,
            Err(e) => CreateOutcome::OtherError(e),
        },
        retrying,
    )
}

/// Logs a pipeline that gets no host pipeline, once per reason.
fn refuse(reason: &'static str, shaders: &[Arc<Shader>]) -> HostCreateOutcome {
    static SEEN: std::sync::Mutex<Vec<&str>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&reason) {
        seen.push(reason);
        tracing::warn!(?shaders, "host pipeline: none for this pipeline, {reason}");
    }
    HostCreateOutcome::OtherError
}

thread_local! {
    /// Set when the current thread's most recent `HostPipeline::create` failed
    /// due to a D3D12 driver/device refusal (root signature or PSO creation
    /// `Err`) rather than an untranslatable shader or unsupported stage.
    static TRANSIENT_DRIVER_REFUSAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns and clears whether the last `HostPipeline::create` on this thread
/// ended in a D3D12 driver refusal eligible for bounded backoff retry.
pub(super) fn take_transient_driver_refusal() -> bool {
    TRANSIENT_DRIVER_REFUSAL.replace(false)
}

impl HostPipeline {
    /// Whether a pipeline with `compute` and first stage hash `first_hash` is
    /// one of the hair resolve compute pipelines (`crate::hairtables`).
    pub(crate) fn is_hair_resolve_hash(compute: bool, first_hash: Option<&str>) -> bool {
        compute && first_hash.is_some_and(crate::hairtables::resolves)
    }

    /// Convenience wrapper returning `Option<HostPipeline>` for callers that do
    /// not distinguish OOM/device-loss from refusal (e.g. offline warm).
    pub(crate) fn new(shaders: &[Arc<Shader>], g: Option<&GraphicsState>, quad: bool) -> Option<HostPipeline> {
        match Self::create(shaders, g, quad) {
            HostCreateOutcome::Made(pso) => Some(pso),
            _ => None,
        }
    }

    /// Builds a host pipeline carrying typed outcomes (`Made` / `PassedOver` /
    /// `DeviceRemoved` / `OutOfMemory` / `OtherError`) with at most one shared
    /// emergency OOM reclaim + retry per creation request.
    pub(crate) fn create(shaders: &[Arc<Shader>], g: Option<&GraphicsState>, quad: bool) -> HostCreateOutcome {
        TRANSIENT_DRIVER_REFUSAL.set(false);
        if super::blobs::create_cancelled() {
            return HostCreateOutcome::Cancelled;
        }
        let _desc = super::make::stage(super::make::Stage::Desc);
        let _zone = larp_tracy::zone!("host pipeline", "{shaders:?}");
        // For the report when the host device is removed: what this thread
        // has on disk from here on.
        super::blobs::label(format!("{shaders:?}"));
        let find = |stage| shaders.iter().find(|s| s.stage == stage);
        let compute = match shaders {
            [cs] if cs.stage == "compute" => Some(cs),
            _ => None,
        };
        if compute.is_none()
            && shaders
                .iter()
                .any(|s| !matches!(s.stage, "vertex" | "pixel" | "mesh"))
        {
            return refuse(
                "only vertex, mesh, pixel and compute stages are translated",
                shaders,
            );
        }
        let mesh = find("mesh");
        if quad && compute.is_some() {
            return refuse("a quad mask variant of a compute pipeline", shaders);
        }
        // The variant's pixel stage where the pipeline has none.
        let quad_stage = match (quad, find("pixel"), mesh.or(find("vertex"))) {
            (true, None, Some(first)) => match super::quad_mask_stage(first) {
                super::QuadMaskStage::Made(stage) => Some(stage),
                super::QuadMaskStage::Unavailable => return HostCreateOutcome::OtherError,
                super::QuadMaskStage::TransientReload(err) => {
                    return HostCreateOutcome::TransientReload(err);
                }
            },
            _ => None,
        };
        // Each stage, and whether it runs its program's quad mask variant.
        let stages = if let Some(cs) = compute {
            vec![(cs, D3D12_SHADER_VISIBILITY_ALL, false)]
        } else {
            let first = match (mesh, find("vertex")) {
                (Some(ms), _) => (ms, D3D12_SHADER_VISIBILITY_MESH, false),
                (None, Some(vs)) => (vs, D3D12_SHADER_VISIBILITY_VERTEX, false),
                (None, None) => return refuse("no vertex or mesh shader", shaders),
            };
            let mut stages = vec![first];
            stages.extend(find("pixel").map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL, quad)));
            stages.extend(quad_stage.as_ref().map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL, false)));
            stages
        };
        let Some(host) = host() else {
            return HostCreateOutcome::OtherError;
        };
        if mesh.is_some() && !host.mesh_shaders() {
            return refuse("the host GPU has no mesh shaders (or no shader model 6.6)", shaders);
        }
        fn translation(s: &Shader, quad: bool) -> Option<&Translated> {
            if quad { s.quad_translated() } else { s.translated() }
        }
        // Acquire owned Arc<[u8]> DXIL leases for every stage up front so
        // concurrent eviction cannot invalidate pointers or hashes during
        // creation/fallback, and transient reload errors stay retryable.
        let mut stage_dxil: Vec<Arc<[u8]>> = Vec::with_capacity(stages.len());
        for &(s, _, quad) in &stages {
            let Some(t) = translation(s, quad) else {
                return HostCreateOutcome::OtherError;
            };
            match s.dxil(t, quad) {
                Ok(bytes) => stage_dxil.push(bytes),
                Err(err) => return HostCreateOutcome::TransientReload(err),
            }
        }
        // The adapter does not change for the process: ask DXGI once, not
        // once per pipeline.
        static IS_AMD: OnceLock<bool> = OnceLock::new();
        let is_amd = *IS_AMD.get_or_init(|| host.is_amd());

        // The root signature the translated shaders' bindings define.
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        // The ranges table parameters point at, alive until the root
        // signature is made.
        let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
        let mut samplers = Vec::new();
        let mut bound = Vec::new();
        // Where the driver keeps the static samplers (`super::samplers`).
        let mut places = Vec::new();
        // On AMD, place every stage's user-data root constants ahead of all
        // root views so hot per-draw constants stay in the first user-data
        // SGPRs instead of spilling behind another stage's descriptors.
        let user_data = if constants_first(is_amd) {
            let Some(wanted) = stages
                .iter()
                .map(|&(shader, visibility, quad)| Some((translation(shader, quad)?.host.user_data_dwords(), visibility)))
                .collect::<Option<Vec<_>>>()
            else {
                return HostCreateOutcome::OtherError;
            };
            hoist_user_data(&mut params, &wanted)
        } else {
            vec![None; stages.len()]
        };
        for (k, &(shader, visibility, quad)) in stages.iter().enumerate() {
            let Some(translated) = translation(shader, quad) else {
                return HostCreateOutcome::OtherError;
            };
            let t = &translated.host;
            let mut stage = Stage {
                shader: shader.clone(),
                user_data: user_data[k],
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                walks_listed: !t.root_srvs.iter().any(|&s| larp_shader::emit::sites::is_rtas_slot(s))
                    && u64::from_str_radix(&shader.hash, 16).is_ok_and(larp_shader::emit::sites::listed),
                heap_structures: stage_heap_structures(translated, &shader.hash),
                quad,
                fallback: false,
                plan: Plan::of(translated),
            };
            let dwords = t.user_data_dwords();
            if dwords > 0 && stage.user_data.is_none() {
                stage.user_data = Some((params.len() as u32, dwords));
                params.push(user_data_param(dwords, visibility));
            }
            for (slots, kind, out) in [
                (
                    &t.root_cbvs,
                    D3D12_ROOT_PARAMETER_TYPE_CBV,
                    &mut stage.root_cbvs,
                ),
                (
                    &t.root_srvs,
                    D3D12_ROOT_PARAMETER_TYPE_SRV,
                    &mut stage.root_srvs,
                ),
                (
                    &t.root_uavs,
                    D3D12_ROOT_PARAMETER_TYPE_UAV,
                    &mut stage.root_uavs,
                ),
            ] {
                for &slot in slots {
                    let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
                    // A one-view table: the title's root UAVs, a view of
                    // the buffer's host copy whose size bounds the shader's
                    // writes, and our table lists (`SLOT_TABLES`), which the
                    // view of the scratch chunk bounds. Everything else is a
                    // root descriptor: the title's root SRVs and constant
                    // views, at their bytes in the host copy
                    // (`crate::draw`), and ours (the tables of strides and
                    // of raw view shifts, the directory of title memory by
                    // address and its fault notes, ray tracing's).
                    let tabled = if uav {
                        !(slot == larp_shader::emit::SLOT_FAULTS
                            || slot == larp_shader::emit::sites::SLOT_RT_COUNTS
                            || crate::rt::is_positions_slot(slot))
                    } else {
                        kind == D3D12_ROOT_PARAMETER_TYPE_SRV && slot == larp_shader::emit::SLOT_TABLES
                    };
                    if tabled {
                        ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                            RangeType: if uav {
                                D3D12_DESCRIPTOR_RANGE_TYPE_UAV
                            } else {
                                D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                            },
                            NumDescriptors: 1,
                            BaseShaderRegister: u32::from(slot),
                            RegisterSpace: ROOT_CBV_SPACE,
                            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                                | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                            OffsetInDescriptorsFromTableStart: 0,
                        }));
                        let Some(last_range) = ranges.last() else {
                            return HostCreateOutcome::OtherError;
                        };
                        let range: *const D3D12_DESCRIPTOR_RANGE1 = &**last_range;
                        out.push((slot, params.len() as u32));
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                    NumDescriptorRanges: 1,
                                    pDescriptorRanges: range,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                        continue;
                    }
                    out.push((slot, params.len() as u32));
                    params.push(D3D12_ROOT_PARAMETER1 {
                        ParameterType: kind,
                        Anonymous: D3D12_ROOT_PARAMETER1_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                ShaderRegister: u32::from(slot),
                                RegisterSpace: ROOT_CBV_SPACE,
                                Flags: root_descriptor_flags(kind, slot),
                            },
                        },
                        ShaderVisibility: visibility,
                    });
                }
            }
            places.extend(super::samplers::places(&host.device, &t.static_samplers));
            for (n, s) in t.static_samplers.iter().enumerate() {
                samplers.push(D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER(s.filter as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                    MipLODBias: s.mip_lod_bias,
                    MaxAnisotropy: s.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                    BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                    MinLOD: s.min_lod,
                    MaxLOD: s.max_lod,
                    ShaderRegister: n as u32,
                    RegisterSpace: SAMPLER_SPACE,
                    ShaderVisibility: visibility,
                });
            }
            bound.push(stage);
        }
        if is_amd {
            note_root_cost(&params);
        }
        let visible: Vec<D3D12_SHADER_VISIBILITY> = stages.iter().map(|&(_, v, _)| v).collect();
        let deny = if compute.is_some() || !deny_unused_stages(is_amd) {
            D3D12_ROOT_SIGNATURE_FLAG_NONE
        } else {
            denied_stages(&visible)
        };
        let root_time = super::make::stage(super::make::Stage::Root);
        if super::blobs::create_cancelled() {
            return HostCreateOutcome::Cancelled;
        }
        let (root, mut root_blob) = match root_signature(&host.device, &params, &samplers, compute.is_some(), deny) {
            Ok(root) => root,
            Err(e) => {
                // SAFETY: plain query on a live D3D12 device.
                let classified = super::blobs::classify_create_error::<()>(e, || unsafe {
                    host.device.GetDeviceRemovedReason()
                });
                return match classified {
                    CreateOutcome::DeviceRemoved(err) => {
                        tracing::warn!(error = %err, ?shaders, "host root signature: device removed");
                        HostCreateOutcome::DeviceRemoved(err)
                    }
                    CreateOutcome::OutOfMemory(err) => {
                        tracing::warn!(error = %err, ?shaders, "host root signature: out of memory");
                        HostCreateOutcome::OutOfMemory(err)
                    }
                    CreateOutcome::OtherError(err) => {
                        if super::blobs::create_cancelled() {
                            return HostCreateOutcome::Cancelled;
                        }
                        TRANSIENT_DRIVER_REFUSAL.set(true);
                        tracing::warn!(error = %err, ?shaders, "host root signature: refused");
                        HostCreateOutcome::OtherError
                    }
                    CreateOutcome::Ok(_) | CreateOutcome::PassedOver | CreateOutcome::Cancelled => unreachable!(),
                };
            }
        };
        drop(root_time);
        // Only names the cached blobs from here on.
        root_blob.extend(places);
        // Shared across every creation call in this request (at most 1× reclaim+retry).
        let mut reclaimed = false;
        let code = |i: usize| {
            stage_dxil.get(i).map_or(
                D3D12_SHADER_BYTECODE::default(),
                |bytes| D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
            )
        };
        // The same leased code as bytes for the pipeline's name on disk,
        // backed by the owned `stage_dxil` Arcs alive across this function.
        let dxil = |i: usize| code_slice(stage_dxil.get(i).map(|bytes| &bytes[..]));
        if let Some(cs) = compute {
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: a borrowed pointer the description never releases.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: code(0),
                ..Default::default()
            };
            let name = super::blobs::name("compute", &root_blob, &[dxil(0)], "");
            // Before the host compiles it: a crash in the driver's compiler
            // leaves this line without the "made" line after it.
            tracing::trace!(?shaders, "host pipeline: creating");
            let made = super::blobs::pipeline_outcome(
                &name,
                "compute",
                &host.device,
                &mut reclaimed,
                // SAFETY: the description points at live data; the cached
                // blob outlives the call.
                |cached| unsafe {
                    host.device.CreateComputePipelineState(&*with_cached(&desc, cached, |d, c| d.CachedPSO = c))
                },
            );
            let gc7_fallback = crate::shader_replace::is_gc7_compute(&cs.hash, cs.stage)
                .then(|| cs.translated().and_then(|t| t.fallback.as_deref()))
                .flatten();
            let mut active_root = root;
            let mut active_stages = bound;
            let made = if matches!(made, CreateOutcome::OtherError(_)) && super::blobs::create_cancelled() {
                CreateOutcome::Cancelled
            } else {
                made
            };
            let (final_made, retried_gc7) = gc7_retry_compute_pso(gc7_fallback.is_some(), made, || {
                if super::blobs::create_cancelled() {
                    return CreateOutcome::Cancelled;
                }
                let fallback_t = gc7_fallback.expect("has_fallback verified");
                let Some(fallback_dxil) = fallback_t.code.resident() else {
                    tracing::warn!(?shaders, "host pipeline: GC_7 fallback code missing");
                    return CreateOutcome::OtherError(windows::core::Error::from(
                        windows::Win32::Foundation::E_FAIL,
                    ));
                };
                tracing::warn!(
                    ?shaders,
                    "host pipeline: GC_7 replacement refused (OtherError); retrying once with original translated shader and interface"
                );
                host.log_messages();
                let _ = super::samplers::take_run_own();
                let (fb_stage, fb_root, fb_root_blob) =
                    match build_compute_fallback_root(cs, fallback_t, host, is_amd) {
                        Ok(built) => built,
                        Err(err_outcome) => return err_outcome,
                    };
                let fb_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    // SAFETY: borrowed pointer outlived by `fb_root` / `active_root`.
                    pRootSignature: unsafe { std::mem::transmute_copy(&fb_root) },
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: fallback_dxil.as_ptr().cast(),
                        BytecodeLength: fallback_dxil.len(),
                    },
                    ..Default::default()
                };
                let fb_name = super::blobs::name("compute", &fb_root_blob, &[&fallback_dxil[..]], "");
                let fb_made = super::blobs::pipeline_outcome(
                    &fb_name,
                    "compute",
                    &host.device,
                    &mut reclaimed,
                    // SAFETY: description points at live `fb_root` and `fallback_dxil`.
                    |cached| unsafe {
                        host.device
                            .CreateComputePipelineState(&*with_cached(&fb_desc, cached, |d, c| d.CachedPSO = c))
                    },
                );
                if matches!(fb_made, CreateOutcome::Ok(_)) {
                    active_root = fb_root;
                    active_stages = vec![fb_stage];
                }
                fb_made
            });
            let pso = match final_made {
                CreateOutcome::Ok(pso) => {
                    if retried_gc7 {
                        tracing::info!(?shaders, "host pipeline: GC_7 fallback PSO succeeded");
                    }
                    pso
                }
                CreateOutcome::PassedOver => return HostCreateOutcome::PassedOver,
                CreateOutcome::Cancelled => return HostCreateOutcome::Cancelled,
                CreateOutcome::DeviceRemoved(e) => {
                    tracing::warn!(error = %e, ?shaders, "host pipeline: device removed");
                    host.log_messages();
                    return HostCreateOutcome::DeviceRemoved(e);
                }
                CreateOutcome::OutOfMemory(e) => {
                    tracing::warn!(error = %e, ?shaders, "host pipeline: out of memory after bounded reclaim");
                    host.log_messages();
                    return HostCreateOutcome::OutOfMemory(e);
                }
                CreateOutcome::OtherError(e) => {
                    TRANSIENT_DRIVER_REFUSAL.set(true);
                    tracing::warn!(error = %e, ?shaders, retried_gc7, "host pipeline: refused");
                    host.log_messages();
                    return HostCreateOutcome::OtherError;
                }
            };
            tracing::trace!(?shaders, "host pipeline: made");
            crate::host::name(&pso, || format!("{shaders:?}"));
            let hair_resolve = Self::is_hair_resolve_hash(true, active_stages.first().map(|s| s.shader.hash.as_str()));
            return HostCreateOutcome::Made(HostPipeline {
                compute: true,
                mesh: false,
                hair_resolve,
                has_depth: false,
                depth_writes: false,
                pso: PsoSlot::new(pso, false),
                root: active_root,
                stages: active_stages,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
                samples: 1,
                sample_mask: u32::MAX,
                quad_stage: false,
                card_name: std::sync::OnceLock::new(),
            });
        }
        let Some(g) = g else {
            return refuse("graphics state not kept (plain description)", shaders);
        };
        let depth_bounds = if g.depth_bounds {
            if host.depth_bounds() {
                true
            } else {
                static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    tracing::warn!(
                        "depth bounds test: a pipeline enables it and the host GPU does not support it, its draws pass \
                         at every depth"
                    );
                }
                false
            }
        } else {
            false
        };
        // The variant's sample mask: all enabled, the quad mask in its place.
        let sample_mask = if quad { u32::MAX } else { g.sample_mask };
        let state = if quad { format!("{} quad mask", g.describe()) } else { g.describe() };
        if mesh.is_some() {
            let leave_out = stages.first().is_some_and(|&(ms, _, _)| {
                let ps_hash = stages.get(1).map(|&(ps, _, _)| ps.hash.as_str());
                leave_out_mesh_conservative_raster(
                    crate::host::host_vendor(),
                    crate::host::host_device_id(),
                    crate::host::on_wine(),
                    &ms.hash,
                    ps_hash,
                )
            });
            let (raster, state, changed) = mesh_raster(g.host_rasterizer(), state, leave_out);
            if changed {
                tracing::info!(
                    ?shaders,
                    "host mesh pipeline: made without conservative rasterization on Windows RDNA 3 (#772)"
                );
            }
            let ps_hash = stages.get(1).map(|&(ps, _, _)| ps.hash.as_str());
            let (raster, depth, state, glass_depth_changed) = mesh_intel_glass_depth(
                crate::host::is_intel(),
                ps_hash,
                g.depth_format,
                raster,
                g.depth,
                state,
            );
            if glass_depth_changed {
                tracing::info!(
                    ?shaders,
                    depth_bias = raster.DepthBias,
                    depth_func = depth.DepthFunc.0,
                    "host mesh pipeline: Intel glass depth tolerance applied"
                );
            }
            let bc = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytes.as_ptr().cast(),
                BytecodeLength: bytes.len(),
            };
            let mut tri_ms = None;
            let mut tri_ps = None;
            if !larp_shader::emit::host_barycentrics()
                && stages.len() > 1
                && larp_shader::emit::wants_triangle(dxil(1))
            {
                let candidate_ms = accept_triangle_variant(
                    translation(stages[0].0, stages[0].2),
                    || {
                        super::translated_with_triangles(stages[0].0, stages[0].2, 1)
                            .filter(|t| larp_shader::emit::gives_triangle(&t.dxil))
                    },
                    || {
                        tracing::warn!(
                            ?shaders,
                            mode = 1u8,
                            "barycentrics triangle variant changed mesh bindings; discarding"
                        );
                    },
                );
                let Ok((ms, ps)) = resolve_triangle_pairing(candidate_ms, || {
                    tracing::info!(?shaders, "mesh program without room for the triangle: pixel program uses stand-in barycentrics");
                    accept_triangle_variant(
                        translation(stages[1].0, stages[1].2),
                        || super::translated_with_triangles(stages[1].0, stages[1].2, 2),
                        || {
                            tracing::warn!(
                                ?shaders,
                                mode = 2u8,
                                "barycentrics stand-in variant changed pixel bindings; discarding"
                            );
                        },
                    )
                }) else {
                    tracing::warn!(
                        ?shaders,
                        "host mesh pipeline: refused unpaired triangle pixel shader (no compatible mesh producer or stand-in)"
                    );
                    return HostCreateOutcome::OtherError;
                };
                tri_ms = ms;
                tri_ps = ps;
            }
            let empty_ps = stages.len() == 1 && depth_only_pixel_stage(g.depth_format);
            let mesh_code = tri_ms.as_ref().map_or_else(|| code(0), |t| bc(&t.dxil));
            let pixel_code = if empty_ps {
                bc(EMPTY_PS)
            } else {
                tri_ps.as_ref().map_or_else(|| code(1), |t| bc(&t.dxil))
            };
            let ms_bytes: &[u8] = tri_ms.as_ref().map_or_else(|| dxil(0), |t| &t.dxil[..]);
            let ps_bytes: &[u8] = if empty_ps {
                EMPTY_PS
            } else {
                tri_ps.as_ref().map_or_else(|| dxil(1), |t| &t.dxil[..])
            };
            // "triangles": the stream names its topology (`mesh_pipeline`).
            let name = super::blobs::name("mesh triangles", &root_blob, &[ms_bytes, ps_bytes], &state);
            // Before the host compiles it: a crash in the driver's compiler
            // leaves this line without the "made" line after it.
            tracing::trace!(?shaders, "host pipeline: creating");
            let pso = match mesh_pipeline(
                &host.device,
                &root,
                mesh_code,
                pixel_code,
                g,
                raster,
                depth,
                sample_mask,
                depth_bounds,
                &name,
                &mut reclaimed,
            ) {
                CreateOutcome::Ok(pso) => pso,
                // Its blob is on disk: not made now (`super::blobs::unless_on_disk`).
                CreateOutcome::PassedOver => return HostCreateOutcome::PassedOver,
                CreateOutcome::Cancelled => return HostCreateOutcome::Cancelled,
                CreateOutcome::DeviceRemoved(e) => {
                    tracing::warn!(error = %e, ?shaders, "host mesh pipeline: device removed");
                    host.log_messages();
                    return HostCreateOutcome::DeviceRemoved(e);
                }
                CreateOutcome::OutOfMemory(e) => {
                    tracing::warn!(error = %e, ?shaders, "host mesh pipeline: out of memory after bounded reclaim");
                    host.log_messages();
                    return HostCreateOutcome::OutOfMemory(e);
                }
                CreateOutcome::OtherError(e) => {
                    TRANSIENT_DRIVER_REFUSAL.set(true);
                    tracing::warn!(error = %e, ?shaders, "host mesh pipeline: refused");
                    host.log_messages();
                    return HostCreateOutcome::OtherError;
                }
            };
            tracing::trace!(?shaders, "host mesh pipeline: made");
            crate::host::name(&pso, || format!("{shaders:?}"));
            return HostCreateOutcome::Made(HostPipeline {
                compute: false,
                mesh: true,
                hair_resolve: false,
                has_depth: g.depth_format.0 != 0,
                depth_writes: depth_stencil_writes(&depth),
                pso: PsoSlot::new(pso, super::make::trim_on()),
                root,
                stages: bound,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
                samples: g.samples.Count.max(1),
                sample_mask: g.sample_mask,
                quad_stage: quad_stage.is_some(),
                card_name: std::sync::OnceLock::new(),
            });
        }

        // A pipeline the title makes for rectangles gets a geometry stage
        // that completes each one from the three vertices the vertex
        // shader made. Without it (refused here or by the host) the draws
        // fall back on what `draw` does for rectangles.
        let mut rect_gs = None;
        if g.topology.0 == RECTANGLES {
            let Some(vs) = stage_dxil.first().map(|bytes| &bytes[..]) else {
                return HostCreateOutcome::OtherError;
            };
            let ps = stage_dxil.get(1).map(|bytes| &bytes[..]);
            match larp_shader::emit::rect_list_gs(vs, ps) {
                Ok(gs) => rect_gs = Some(gs),
                Err(e) => tracing::warn!(error = %e, ?shaders, "rectangle geometry stage: not made, the draws fall back"),
            }
        }
        let mut tri_gs: Option<Vec<u8>> = None;
        let mut tri_ps = None;
        if !larp_shader::emit::host_barycentrics()
            && stages.len() > 1
            && larp_shader::emit::wants_triangle(dxil(1))
        {
            let mut candidate_gs: Option<Vec<u8>> = None;
            if rect_gs.is_none() && g.topology == D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE {
                match larp_shader::emit::bary_gs(dxil(0), dxil(1)) {
                    Ok(gs) => candidate_gs = gs,
                    Err(e) => tracing::warn!(error = %e, ?shaders, "no barycentrics geometry stage"),
                }
            }
            let Ok((gs, ps)) = resolve_triangle_pairing(candidate_gs, || {
                accept_triangle_variant(
                    translation(stages[1].0, stages[1].2),
                    || super::translated_with_triangles(stages[1].0, stages[1].2, 2),
                    || {
                        tracing::warn!(
                            ?shaders,
                            mode = 2u8,
                            "barycentrics stand-in variant changed pixel bindings; discarding"
                        );
                    },
                )
            }) else {
                tracing::warn!(
                    ?shaders,
                    "host graphics pipeline: refused unpaired triangle pixel shader (no compatible geometry producer or stand-in)"
                );
                return HostCreateOutcome::OtherError;
            };
            tri_gs = gs;
            tri_ps = ps;
        }
        let code1 = match &tri_ps {
            Some(p) => D3D12_SHADER_BYTECODE {
                pShaderBytecode: p.dxil.as_ptr().cast(),
                BytecodeLength: p.dxil.len(),
            },
            None => code(1),
        };
        let ps_bytes: &[u8] = tri_ps.as_ref().map_or_else(|| dxil(1), |t| &t.dxil[..]);
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: code(0),
            PS: code1,
            GS: rect_gs.as_ref().or(tri_gs.as_ref()).map_or(D3D12_SHADER_BYTECODE::default(), |gs| {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: gs.as_ptr().cast(),
                    BytecodeLength: gs.len(),
                }
            }),
            BlendState: host_blend(&g.blend, &g.targets),
            SampleMask: sample_mask,
            RasterizerState: g.host_rasterizer(),
            DepthStencilState: g.depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: g.inputs.as_ptr(),
                NumElements: g.inputs.len() as u32,
            },
            IBStripCutValue: g.strip_cut,
            // The console's rectangle and quad types draw as triangles on
            // the host (see `draw`).
            PrimitiveTopologyType: match g.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => g.topology,
            },
            NumRenderTargets: g.targets.NumRenderTargets,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        // A pipeline with the geometry stage has a name of its own on
        // disk; the others keep theirs.
        let name = |gs: Option<&Vec<u8>>| match gs {
            Some(gs) => super::blobs::name("graphics rectangles", &root_blob, &[dxil(0), ps_bytes, &gs[..]], &state),
            None => match &tri_gs {
                Some(tgs) => super::blobs::name("graphics barycentrics", &root_blob, &[dxil(0), ps_bytes, &tgs[..]], &state),
                None if tri_ps.is_some() => super::blobs::name("graphics barycentrics standin", &root_blob, &[dxil(0), ps_bytes], &state),
                None => super::blobs::name("graphics", &root_blob, &[dxil(0), dxil(1)], &state),
            },
        };
        let mut make = |desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC, name: &str| {
            if depth_bounds {
                return graphics_depth_bounds_pipeline(&host.device, &root, desc, g.depth1(), name, &mut reclaimed);
            }
            super::blobs::pipeline_outcome(
                name,
                "graphics",
                &host.device,
                &mut reclaimed,
                // SAFETY: the description points at live data; the cached
                // blob outlives the call.
                |cached| unsafe {
                    host.device.CreateGraphicsPipelineState(&*with_cached(desc, cached, |d, c| d.CachedPSO = c))
                },
            )
        };
        // Before the host compiles it: a crash in the driver's compiler
        // leaves this line without the "made" line after it.
        tracing::trace!(?shaders, "host pipeline: creating");
        let made = with_rect_fallback_outcome(
            rect_gs.is_some(),
            |with_gs| {
                if should_clear_gs(rect_gs.is_some(), with_gs) {
                    desc.GS = D3D12_SHADER_BYTECODE::default();
                }
                make(&desc, &name(rect_gs.as_ref().filter(|_| with_gs)))
            },
            || {
                if !super::blobs::create_cancelled() {
                    tracing::warn!(?shaders, "host pipeline: refused with the rectangle geometry stage, made again without it");
                    host.log_messages();
                }
            },
        );
        let made = if matches!(made, Fallback::Refused(_)) && super::blobs::create_cancelled() {
            Fallback::Cancelled
        } else {
            made
        };
        let made = with_tri_gs_standin_fallback_outcome(
            made,
            rect_gs.is_none() && tri_gs.is_some(),
            || {
                accept_triangle_variant(
                    translation(stages[1].0, stages[1].2),
                    || super::translated_with_triangles(stages[1].0, stages[1].2, 2),
                    || {
                        tracing::warn!(
                            ?shaders,
                            mode = 2u8,
                            "barycentrics stand-in fallback changed pixel bindings; discarding"
                        );
                    },
                )
            },
            |standin| {
                desc.GS = D3D12_SHADER_BYTECODE::default();
                desc.PS = D3D12_SHADER_BYTECODE {
                    pShaderBytecode: standin.dxil.as_ptr().cast(),
                    BytecodeLength: standin.dxil.len(),
                };
                let standin_name = super::blobs::name(
                    "graphics barycentrics standin",
                    &root_blob,
                    &[dxil(0), &standin.dxil],
                    &state,
                );
                make(&desc, &standin_name)
            },
            |e| {
                tracing::warn!(error = %e, ?shaders, "host pipeline: refused with barycentrics geometry stage, retrying with stand-in pixel shader");
                host.log_messages();
            },
        );
        let pso = match made {
            Fallback::Made(pso, with_gs) => {
                if !with_gs {
                    rect_gs = None;
                }
                pso
            }
            // Its blob is on disk: not made now (`super::blobs::unless_on_disk`).
            Fallback::PassedOver => return HostCreateOutcome::PassedOver,
            Fallback::Cancelled => return HostCreateOutcome::Cancelled,
            Fallback::DeviceRemoved(e) => {
                tracing::warn!(error = %e, ?shaders, "host pipeline: device removed");
                host.log_messages();
                return HostCreateOutcome::DeviceRemoved(e);
            }
            Fallback::OutOfMemory(e) => {
                tracing::warn!(error = %e, ?shaders, "host pipeline: out of memory after bounded reclaim");
                host.log_messages();
                return HostCreateOutcome::OutOfMemory(e);
            }
            Fallback::Refused(e) => {
                TRANSIENT_DRIVER_REFUSAL.set(true);
                tracing::warn!(error = %e, ?shaders, "host pipeline: refused");
                host.log_messages();
                return HostCreateOutcome::OtherError;
            }
        };
        tracing::trace!(?shaders, "host pipeline: made");
        crate::host::name(&pso, || format!("{shaders:?}"));
        tracing::trace!(
            ?shaders,
            depth = ?g.depth,
            depth_bounds,
            dsv = g.depth_format.0,
            targets = ?&g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize],
            blend = ?g.blend.RenderTarget[0],
            cull = g.rasterizer.CullMode.0,
            "host pipeline: graphics state"
        );
        HostCreateOutcome::Made(HostPipeline {
            compute: false,
            mesh: false,
            hair_resolve: false,
            has_depth: g.depth_format.0 != 0,
            depth_writes: depth_stencil_writes(&g.depth),
            pso: PsoSlot::new(pso, super::make::trim_on()),
            root,
            stages: bound,
            name: format!("{shaders:?}"),
            slots: g.slots(),
            inputs: g.elements(),
            rects: rect_gs.is_some(),
            samples: g.samples.Count.max(1),
            sample_mask: g.sample_mask,
            quad_stage: quad_stage.is_some(),
            card_name: std::sync::OnceLock::new(),
            state: {
                let (d, r, b) = (&g.depth, &g.rasterizer, &g.blend.RenderTarget[0]);
                let face = |f: &D3D12_DEPTH_STENCILOP_DESC| {
                    format!(
                        "fail {} depth-fail {} pass {} func {}",
                        f.StencilFailOp.0, f.StencilDepthFailOp.0, f.StencilPassOp.0, f.StencilFunc.0
                    )
                };
                let bounds = if depth_bounds { " bounds true" } else { "" };
                format!(
                    "depth {} write {} func {}{bounds}; stencil {} read {:#x} write {:#x} front [{}] back [{}]; cull {} front-ccw {}; blend {} src {} dst {} op {} mask {:#x}",
                    d.DepthEnable.as_bool(),
                    d.DepthWriteMask.0,
                    d.DepthFunc.0,
                    d.StencilEnable.as_bool(),
                    d.StencilReadMask,
                    d.StencilWriteMask,
                    face(&d.FrontFace),
                    face(&d.BackFace),
                    r.CullMode.0,
                    r.FrontCounterClockwise.as_bool(),
                    b.BlendEnable.as_bool(),
                    b.SrcBlend.0,
                    b.DestBlend.0,
                    b.BlendOp.0,
                    b.RenderTargetWriteMask
                )
            },
        })
    }
}

/// The host's cached pipeline in `cached` (none: an empty one), as a
/// description or a stream gives it at creation (`pipeline::blobs`).
fn cached_pso(cached: Option<&[u8]>) -> D3D12_CACHED_PIPELINE_STATE {
    cached.map_or(D3D12_CACHED_PIPELINE_STATE::default(), |bytes| D3D12_CACHED_PIPELINE_STATE {
        pCachedBlob: bytes.as_ptr().cast(),
        CachedBlobSizeInBytes: bytes.len(),
    })
}

/// A copy of `desc` with `cached` set in it by `set` (`pipeline::blobs`).
/// Bit for bit, and never dropped: the description's root signature is a
/// borrowed pointer that neither copy releases.
fn with_cached<D>(
    desc: &D,
    cached: Option<&[u8]>,
    set: impl FnOnce(&mut D, D3D12_CACHED_PIPELINE_STATE),
) -> std::mem::ManuallyDrop<D> {
    // SAFETY: a plain description; the copy is never dropped (above).
    let mut copy = std::mem::ManuallyDrop::new(unsafe { std::ptr::read(desc) });
    set(&mut copy, cached_pso(cached));
    copy
}

/// A stream subobject: its type, then its description, pointer-aligned.
#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

fn stream_pipeline<S>(
    device: &ID3D12Device,
    stream: &mut S,
    name: &str,
    kind: &str,
    reclaimed: &mut bool,
) -> CreateOutcome<ID3D12PipelineState> {
    use windows::core::Interface;
    /// The stream with a cached pipeline after its subobjects
    /// (`pipeline::blobs`).
    #[repr(C)]
    struct Cached<S> {
        stream: std::mem::ManuallyDrop<S>,
        cached: Sub<D3D12_CACHED_PIPELINE_STATE>,
    }
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<S>(),
        pPipelineStateSubobjectStream: std::ptr::from_mut(stream).cast(),
    };
    let cast;
    let dev2 = match device2(device) {
        Some(device2) => device2,
        None => match device.cast::<ID3D12Device2>() {
            Ok(d) => {
                cast = d;
                &cast
            }
            Err(e) => {
                // SAFETY: plain query on a live D3D12 device.
                return super::blobs::classify_create_error(e, || unsafe { device.GetDeviceRemovedReason() });
            }
        },
    };
    super::blobs::pipeline_outcome(
        name,
        kind,
        device,
        reclaimed,
        |cached| match cached {
            // SAFETY: the stream holds whole subobjects pointing at live data.
            None => unsafe { dev2.CreatePipelineState(&desc) },
            Some(_) => {
                let mut with = Cached {
                    // SAFETY: subobjects of plain data and borrowed
                    // pointers, copied bit for bit and never dropped.
                    stream: std::mem::ManuallyDrop::new(unsafe { std::ptr::read(&*stream) }),
                    cached: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO, cached_pso(cached)),
                };
                let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
                    SizeInBytes: size_of::<Cached<S>>(),
                    pPipelineStateSubobjectStream: std::ptr::from_mut(&mut with).cast(),
                };
                // SAFETY: as above; the cached blob outlives the call.
                unsafe { dev2.CreatePipelineState(&desc) }
            }
        },
    )
}

/// The host device's `ID3D12Device2`, asked of it once rather than at each
/// stream pipeline (mesh pipelines and those with the depth bounds test).
/// Shared between threads: D3D12 devices are free-threaded (as `make`'s
/// `Pending` relies on), and the binding marks the interface `Send + Sync`.
struct Device2(ID3D12Device2);

/// The `ID3D12Device2` of `device` if it is the device the first stream
/// pipeline was made on and has one; `None` for any other (a test's second
/// device), whose caller asks it afresh. The kept interface holds a
/// reference on that device, so its address is never reused by another.
fn device2(device: &ID3D12Device) -> Option<&'static ID3D12Device2> {
    use windows::core::Interface;
    static DEVICE2: OnceLock<(usize, Option<Device2>)> = OnceLock::new();
    let raw = device.as_raw() as usize;
    let (saved, device2) = DEVICE2.get_or_init(|| (raw, device.cast::<ID3D12Device2>().ok().map(Device2)));
    if *saved == raw { device2.as_ref().map(|d| &d.0) } else { None }
}

/// A graphics pipeline enabling the depth bounds test: `D3D12_GRAPHICS_PIPELINE_STATE_DESC`
/// has no field for `DepthBoundsTestEnable`, so it is created and loaded as a
/// pipeline-state stream with `DEPTH_STENCIL1`.
fn graphics_depth_bounds_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC1,
    name: &str,
    reclaimed: &mut bool,
) -> CreateOutcome<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream {
        root: Sub<*mut std::ffi::c_void>,
        vs: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D3D12_DEPTH_STENCIL_DESC1>,
        input: Sub<D3D12_INPUT_LAYOUT_DESC>,
        strip_cut: Sub<D3D12_INDEX_BUFFER_STRIP_CUT_VALUE>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
    }
    #[repr(C)]
    struct StreamGs {
        base: Stream,
        gs: Sub<D3D12_SHADER_BYTECODE>,
    }
    let targets = D3D12_RT_FORMAT_ARRAY {
        RTFormats: d.RTVFormats,
        NumRenderTargets: d.NumRenderTargets,
    };
    let base = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        vs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, d.VS),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, d.PS),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, d.BlendState),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, d.SampleMask),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, d.RasterizerState),
        depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, depth),
        input: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT, d.InputLayout),
        strip_cut: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE, d.IBStripCutValue),
        topology: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, d.PrimitiveTopologyType),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, d.DSVFormat),
        samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, d.SampleDesc),
    };
    if d.GS.pShaderBytecode.is_null() {
        let mut stream = base;
        stream_pipeline(device, &mut stream, name, "graphics", reclaimed)
    } else {
        let mut stream = StreamGs {
            base,
            gs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, d.GS),
        };
        stream_pipeline(device, &mut stream, name, "graphics", reclaimed)
    }
}

/// An empty pixel program (`empty_ps.hlsl`, DXC `ps_6_5`, signed): reads
/// nothing, writes nothing.
const EMPTY_PS: &[u8] = include_bytes!("empty_ps.dxil");

/// Whether a mesh pipeline with no pixel stage and depth format `depth` is
/// given [`EMPTY_PS`]: on native Windows Intel Arc Alchemist
/// (`is_intel_alchemist()` — `is_intel() && barycentrics_supported(device) ==
/// Some(false)`) and discrete Battlemage (`is_native_discrete_battlemage()`,
/// `0xe2xx`: B580 `0xe20b`, B570 `0xe20c`, Pro B50/B60 `0xe211`/`0xe212`,
/// `UMA == FALSE`), unless `LARP_DEPTH_ONLY_PS=0`/`off`. Off by default on
/// Intel UMA (`0x7dxx`, `0x64a0`, `0xb080`, `uma=Some(true)` or `None`),
/// NVIDIA, AMD, and Wine/Proton so their PSOs and blob keys remain unchanged.
///
/// (Arc A750, driver 32.0.101.9261) A captured world frame's sun shadow map
/// held only the draws with a pixel program (foliage): its 1,360 depth-only
/// mesh draws (buildings, walls, ground) left no depth in it, so the sun
/// went through walls and nothing else cast a shadow. Extending default-on to
/// discrete Battlemage (`0xe2xx`) fixes missing overpass shadows on B570/B580
/// (Gitea `#8`).
fn depth_only_pixel_stage(depth: DXGI_FORMAT) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| {
        let on = parse_depth_only_ps(
            std::env::var("LARP_DEPTH_ONLY_PS").ok().as_deref(),
            crate::host::is_intel_alchemist() || crate::host::is_native_discrete_battlemage(),
        );
        if on {
            tracing::info!(
                "pipelines: depth-only mesh pipelines take an empty pixel stage (LARP_DEPTH_ONLY_PS=0: off)"
            );
        }
        on
    });
    on && depth != DXGI_FORMAT_UNKNOWN
}

/// `LARP_DEPTH_ONLY_PS`: "0"/"off" off, "1"/"on" on, else `default_on`
/// (native Windows Intel Arc Alchemist and discrete Battlemage `0xe2xx`).
fn parse_depth_only_ps(value: Option<&str>, default_on: bool) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off") => false,
        Some("1" | "on") => true,
        _ => default_on,
    }
}

#[cfg(test)]
mod depth_only_ps_tests {
    use super::*;

    #[test]
    fn empty_ps_is_a_signed_container() {
        assert_eq!(&EMPTY_PS[..4], b"DXBC");
        assert!(EMPTY_PS[4..20].iter().any(|&b| b != 0), "DXC's validator signs it");
    }

    #[test]
    fn switch_defaults_to_alchemist_and_discrete_battlemage() {
        // Explicit `default_on` handling (covers Alchemist `is_intel_alchemist()` path)
        // and `LARP_DEPTH_ONLY_PS` overrides.
        assert!(!parse_depth_only_ps(None, false));
        assert!(parse_depth_only_ps(None, true));
        assert!(!parse_depth_only_ps(Some("0"), true));
        assert!(!parse_depth_only_ps(Some("off"), true));
        assert!(!parse_depth_only_ps(Some("OFF"), true));
        assert!(parse_depth_only_ps(Some("1"), false));
        assert!(parse_depth_only_ps(Some("on"), false));
        assert!(parse_depth_only_ps(Some("ON"), false));
        assert!(parse_depth_only_ps(Some("unknown"), true));
        assert!(!parse_depth_only_ps(Some("unknown"), false));

        // Discrete Battlemage (`0xe2xx`, native Windows, `uma=Some(false)`) -> default ON.
        for dev in [0xe20b, 0xe20c, 0xe211, 0xe212] {
            let default_on = crate::host::native_discrete_battlemage_for(
                true,
                crate::host::INTEL,
                dev,
                Some(false),
            );
            assert!(default_on, "expected default ON for discrete Battlemage {dev:#x}");
            assert!(parse_depth_only_ps(None, default_on));
            assert!(!parse_depth_only_ps(Some("0"), default_on));
            assert!(!parse_depth_only_ps(Some("off"), default_on));
            assert!(!parse_depth_only_ps(Some("OFF"), default_on));
        }

        // Intel UMA (`0x7d55`, `0x64a0`, `0xb080`, and `0xe20b` with `uma=Some(true)`/`None`),
        // NVIDIA, AMD, and Wine (`is_intel_native=false`) -> default OFF.
        let off_cases = [
            (true, crate::host::INTEL, 0x7d55, Some(true)),
            (true, crate::host::INTEL, 0x7d55, Some(false)),
            (true, crate::host::INTEL, 0x64a0, Some(true)),
            (true, crate::host::INTEL, 0x64a0, Some(false)),
            (true, crate::host::INTEL, 0xb080, Some(true)),
            (true, crate::host::INTEL, 0xb080, Some(false)),
            (true, crate::host::INTEL, 0xe20b, Some(true)),
            (true, crate::host::INTEL, 0xe20b, None),
            (false, 0x10de, 0x2c05, Some(false)),
            (false, crate::host::AMD, 0x744c, Some(false)),
            (false, crate::host::INTEL, 0xe20b, Some(false)),
            (false, crate::host::INTEL, 0xe20c, Some(false)),
        ];
        for (is_intel_native, vendor, dev, uma) in off_cases {
            let default_on = crate::host::native_discrete_battlemage_for(
                is_intel_native,
                vendor,
                dev,
                uma,
            );
            assert!(
                !default_on,
                "expected default OFF for (native={is_intel_native}, vendor={vendor:#x}, dev={dev:#x}, uma={uma:?})"
            );
            assert!(!parse_depth_only_ps(None, default_on));
            assert!(parse_depth_only_ps(Some("1"), default_on));
            assert!(parse_depth_only_ps(Some("on"), default_on));
            assert!(parse_depth_only_ps(Some("ON"), default_on));
        }
    }
}

/// A mesh pipeline from the title's graphics state: the pipeline-state
/// stream form (no input layout).
///
/// The stream names a triangle topology, which D3D12 does not need for a
/// mesh shader but the debug layer wants to agree with the shader (1323).
/// The translation makes triangle mesh shaders only (`mesh_prologue`
/// refuses others). `raster` and `depth` stand for the state's own
/// ([`mesh_raster`], [`mesh_intel_glass_depth`]).
#[allow(clippy::too_many_arguments)]
fn mesh_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    ms: D3D12_SHADER_BYTECODE,
    ps: D3D12_SHADER_BYTECODE,
    g: &GraphicsState,
    raster: D3D12_RASTERIZER_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC,
    sample_mask: u32,
    depth_bounds: bool,
    name: &str,
    reclaimed: &mut bool,
) -> CreateOutcome<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream<D> {
        root: Sub<*mut std::ffi::c_void>,
        ms: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
    }
    let build = |depth: Sub<_>, reclaimed: &mut bool| {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster),
            depth,
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, "mesh", reclaimed)
    };
    if depth_bounds {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster),
            depth: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1,
                depth_stencil1(&depth, true),
            ),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, "mesh", reclaimed)
    } else {
        build(Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, depth), reclaimed)
    }
}

/// The bytes of a stage's shader code, borrowed from its leased bytecode (none
/// for an absent stage): what [`HostPipeline::create`]'s `code` points the
/// description at.
fn code_slice(bytes: Option<&[u8]>) -> &[u8] {
    bytes.unwrap_or(&[])
}

fn user_data_param(dwords: u32, visibility: D3D12_SHADER_VISIBILITY) -> D3D12_ROOT_PARAMETER1 {
    D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: USER_DATA_SPACE,
                Num32BitValues: dwords,
            },
        },
        ShaderVisibility: visibility,
    }
}

/// Pushes one user-data root constants parameter per stage of `stages`
/// (`(dwords, visibility)`, none where `dwords == 0`) onto `params`, before
/// any root view, and returns each stage's `(root index, dwords)`.
pub(crate) fn hoist_user_data(
    params: &mut Vec<D3D12_ROOT_PARAMETER1>,
    stages: &[(u32, D3D12_SHADER_VISIBILITY)],
) -> Vec<Option<(u32, u32)>> {
    stages
        .iter()
        .map(|&(dwords, visibility)| {
            (dwords > 0).then(|| {
                let at = params.len() as u32;
                params.push(user_data_param(dwords, visibility));
                (at, dwords)
            })
        })
        .collect()
}

/// On AMD (`is_amd()`), place every stage's user-data root constants ahead of
/// any stage's root views. Temporary A/B kill-switch `LARP_ROOT_CONSTANTS_FIRST=0`
/// disables this for comparison; remove the env var once RX 9070 XT A/B confirms
/// the win. Never enabled when `!is_amd`.
fn constants_first(is_amd: bool) -> bool {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    is_amd && !*DISABLED.get_or_init(|| std::env::var_os("LARP_ROOT_CONSTANTS_FIRST").is_some_and(|v| v == "0"))
}

/// On AMD (`is_amd()`), set `D3D12_ROOT_SIGNATURE_FLAG_DENY_*_SHADER_ROOT_ACCESS`
/// for graphics stages absent from the pipeline. Temporary A/B kill-switch
/// `LARP_ROOT_DENY_UNUSED=0` disables this for comparison; remove the env var
/// once RX 9070 XT A/B confirms the win. Never enabled when `!is_amd`.
fn deny_unused_stages(is_amd: bool) -> bool {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    is_amd && !*DISABLED.get_or_init(|| std::env::var_os("LARP_ROOT_DENY_UNUSED").is_some_and(|v| v == "0"))
}

/// Root dwords one AMD graphics stage can take before the driver spills the
/// rest of its root arguments to memory: an estimate of the user-data SGPRs
/// left after the ones the driver keeps for itself (heap bases, spill table
/// pointer), not a documented limit. It only drives the debug note in
/// `note_root_cost`.
const ROOT_DWORD_BUDGET: u32 = 13;

/// `(total_dwords, max_stage_dwords)` across `params` using D3D12 root cost
/// rules (constants = `Num32BitValues`, descriptor table = 1, root view = 2).
pub(crate) fn root_cost(params: &[D3D12_ROOT_PARAMETER1]) -> (u32, u32) {
    let mut total = 0u32;
    let mut all = 0u32;
    let mut vs = 0u32;
    let mut ms = 0u32;
    let mut ps = 0u32;
    for p in params {
        // SAFETY: `ParameterType` selects the active union field.
        let cost = unsafe {
            match p.ParameterType {
                D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => p.Anonymous.Constants.Num32BitValues,
                D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => 1,
                _ => 2,
            }
        };
        total += cost;
        match p.ShaderVisibility {
            D3D12_SHADER_VISIBILITY_ALL => all += cost,
            D3D12_SHADER_VISIBILITY_VERTEX => vs += cost,
            D3D12_SHADER_VISIBILITY_MESH => ms += cost,
            D3D12_SHADER_VISIBILITY_PIXEL => ps += cost,
            // Translated pipelines give geometry, hull, domain and
            // amplification no root parameter of their own, so the
            // per-stage maximum leaves them out; they still count in `total`.
            _ => {}
        }
    }
    let most = all + vs.max(ms).max(ps);
    (total, most)
}

fn note_root_cost(params: &[D3D12_ROOT_PARAMETER1]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PIPELINES: AtomicU64 = AtomicU64::new(0);
    static OVER_BUDGET: AtomicU64 = AtomicU64::new(0);
    let n = PIPELINES.fetch_add(1, Ordering::Relaxed) + 1;
    let (total, most) = root_cost(params);
    if most > ROOT_DWORD_BUDGET {
        let over = OVER_BUDGET.fetch_add(1, Ordering::Relaxed) + 1;
        if over.is_power_of_two() {
            tracing::debug!(
                total_dwords = total,
                max_stage_dwords = most,
                budget = ROOT_DWORD_BUDGET,
                over_budget = over,
                pipelines = n,
                "amd root signature exceeds 13-dword user-data budget"
            );
        }
    }
}

/// The stages a graphics root signature denies root access to: those no
/// translated pipeline runs (hull, domain, amplification), plus any of vertex,
/// mesh, and pixel absent from `visible`. Geometry access is kept because
/// `rect_list_gs` may be attached after the root signature is created.
pub(crate) fn denied_stages(visible: &[D3D12_SHADER_VISIBILITY]) -> D3D12_ROOT_SIGNATURE_FLAGS {
    let mut deny = D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS
        | D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS
        | D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS;
    for (stage, flag) in [
        (D3D12_SHADER_VISIBILITY_VERTEX, D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS),
        (D3D12_SHADER_VISIBILITY_MESH, D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS),
        (D3D12_SHADER_VISIBILITY_PIXEL, D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS),
    ] {
        if !visible.contains(&stage) {
            deny |= flag;
        }
    }
    deny
}

fn root_signature(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
    deny: D3D12_ROOT_SIGNATURE_FLAGS,
) -> windows::core::Result<(ID3D12RootSignature, Vec<u8>)> {
    let input = if compute {
        D3D12_ROOT_SIGNATURE_FLAG_NONE
    } else {
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
    };
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: windows::Win32::Graphics::Direct3D12::D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: input
                    | D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED
                    | deny,
            },
        },
    };
    // SAFETY: the description points at live arrays; the blob is read in
    // full before it is released.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                let text = std::slice::from_raw_parts(
                    error.GetBufferPointer().cast::<u8>(),
                    error.GetBufferSize(),
                );
                tracing::warn!("host root signature: not serialized: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        Ok((cached_root(device, bytes)?, bytes.to_vec()))
    }
}

/// A root signature shared by every host pipeline whose serialized root
/// signature is the same. Made once, never changed after, and only read:
/// D3D12 root signatures are free-threaded immutable objects (as `make`'s
/// `Pending` relies on), and the binding marks the interface `Send + Sync`.
#[derive(Clone)]
struct SharedRoot(ID3D12RootSignature);

/// Lock-light cached root signature lookup with optional miss serialization.
///
/// Strict lock order: `serialize()` (`ONE`) -> `roots` (`ROOTS`) only.
/// Fast hits take `roots.read()` without calling `serialize()`. On a miss, `roots.read()`
/// is dropped before acquiring `_one`; if serialized, `roots.read()` is double-checked,
/// `make()` runs outside `roots`, and `roots.write()` drops before `_one` drops.
/// Failed `make()` calls are never cached.
fn cached_root_in<T: Clone, E>(
    roots: &RwLock<HashMap<usize, HashMap<Vec<u8>, T>>>,
    raw: usize,
    bytes: &[u8],
    serialize: impl FnOnce() -> Option<std::sync::MutexGuard<'static, ()>>,
    make: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if let Some(root) = roots
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&raw)
        .and_then(|roots| roots.get(bytes))
    {
        return Ok(root.clone());
    }
    // Made outside the map's lock: the driver may take a while.
    let _one = serialize();
    // Another worker may have made it while this one waited its turn.
    if _one.is_some()
        && let Some(root) = roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&raw)
            .and_then(|roots| roots.get(bytes))
    {
        return Ok(root.clone());
    }
    let made = make()?;
    let kept = {
        let mut map = roots.write().unwrap_or_else(|e| e.into_inner());
        // Another thread may have made the same one meanwhile: every caller
        // takes the one kept first.
        map.entry(raw).or_default().entry(bytes.to_vec()).or_insert(made).clone()
    };
    Ok(kept)
}

/// The root signature `device` makes of the serialized `bytes`, made once
/// per device and bytes: many title pipelines translate to the same few
/// root signatures, and the host makes each anew otherwise. A failure is
/// not kept. Keyed by the device's address as well, so a second device (a
/// test's) never gets the first one's; the host itself makes one device for
/// the run (`crate::host::host`).
///
/// Keying by the raw address is sound although the map holds no reference
/// to the device itself: every root signature kept under an address is a
/// child of that device, and a D3D12 device child holds a reference on the
/// device that made it (`ID3D12DeviceChild::GetDevice` hands it back). The
/// entries are never removed, so a device with an entry here stays alive
/// for the process, and its address can never be freed and reused by
/// another device that would then be served the first one's root signatures.
fn cached_root(device: &ID3D12Device, bytes: &[u8]) -> windows::core::Result<ID3D12RootSignature> {
    use windows::core::Interface;
    type Roots = HashMap<usize, HashMap<Vec<u8>, SharedRoot>>;
    static ROOTS: LazyLock<RwLock<Roots>> = LazyLock::new(Default::default);
    let raw = device.as_raw() as usize;
    // SAFETY: `bytes` is a whole serialized root signature. Call `CreateRootSignature`
    // directly inside `make` (never `crate::root::make_host`), because `cached_root_in`
    // already holds `crate::root::one_at_a_time()` on the serialized miss path.
    cached_root_in(&ROOTS, raw, bytes, crate::root::one_at_a_time, || {
        unsafe { device.CreateRootSignature(0, bytes) }.map(SharedRoot)
    })
    .map(|shared| shared.0)
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cached_root_fast_hit_skips_serializer_and_errors_are_not_cached() {
        let roots: RwLock<HashMap<usize, HashMap<Vec<u8>, u32>>> = RwLock::new(HashMap::new());

        // Failed creation must return Err and never populate the cache.
        let err: Result<u32, &'static str> = cached_root_in(
            &roots,
            1,
            b"bad",
            || crate::root::one_at_a_time_for(true),
            || Err("driver failed"),
        );
        assert_eq!(err, Err("driver failed"));
        assert!(roots.read().unwrap().is_empty());

        // Subsequent creation on the same key retries and caches.
        let ok: Result<u32, &'static str> = cached_root_in(
            &roots,
            1,
            b"bad",
            || crate::root::one_at_a_time_for(true),
            || Ok(42),
        );
        assert_eq!(ok, Ok(42));

        // Fast hit must take ROOTS.read() only and never call serialize() or make().
        let hit: Result<u32, &'static str> = cached_root_in(
            &roots,
            1,
            b"bad",
            || panic!("fast hit must not acquire serializer"),
            || panic!("fast hit must not invoke make"),
        );
        assert_eq!(hit, Ok(42));
    }

    #[test]
    fn cached_root_serialized_miss_double_checks_and_parallel_path_stays_concurrent() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let roots: Arc<RwLock<HashMap<usize, HashMap<Vec<u8>, u32>>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let reached_serialize = Arc::new(AtomicBool::new(false));
        let make_calls = Arc::new(AtomicUsize::new(0));

        // Hold ONE while another thread misses the first ROOTS.read() and queues on ONE.
        let hold = crate::root::one_at_a_time_for(true).expect("serialized lock");
        let roots_b = Arc::clone(&roots);
        let reached_b = Arc::clone(&reached_serialize);
        let calls_b = Arc::clone(&make_calls);
        let waiter = std::thread::spawn(move || {
            cached_root_in(
                &roots_b,
                7,
                b"shared",
                || {
                    reached_b.store(true, Ordering::Release);
                    crate::root::one_at_a_time_for(true)
                },
                || -> Result<u32, ()> {
                    calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(2)
                },
            )
        });

        while !reached_serialize.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        // Publish under strict ONE -> ROOTS order, dropping ROOTS before ONE.
        {
            let mut map = roots.write().unwrap();
            map.entry(7).or_default().insert(b"shared".to_vec(), 1);
        }
        drop(hold);

        assert_eq!(waiter.join().expect("waiter panicked"), Ok(1));
        assert_eq!(
            make_calls.load(Ordering::SeqCst),
            0,
            "double-check under ONE must observe published entry without calling make"
        );

        // Distinct misses with serialized=true must never overlap inside make().
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(4));
        let mut workers = Vec::new();
        for idx in 0u32..4 {
            let roots_w = Arc::clone(&roots);
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let start = Arc::clone(&start);
            workers.push(std::thread::spawn(move || {
                start.wait();
                let key = format!("distinct-{idx}");
                cached_root_in(
                    &roots_w,
                    7,
                    key.as_bytes(),
                    || crate::root::one_at_a_time_for(true),
                    || -> Result<u32, ()> {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active.fetch_max(now, Ordering::SeqCst);
                        std::thread::yield_now();
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(100 + idx)
                    },
                )
            }));
        }
        for (idx, w) in workers.into_iter().enumerate() {
            assert_eq!(w.join().expect("worker panicked"), Ok(100 + idx as u32));
        }
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        // Unserialized path must allow two distinct misses to run make() concurrently.
        let both_in_make = Arc::new(Barrier::new(2));
        let mut parallel = Vec::new();
        for idx in 0u32..2 {
            let roots_p = Arc::clone(&roots);
            let both_in_make = Arc::clone(&both_in_make);
            parallel.push(std::thread::spawn(move || {
                let key = format!("parallel-{idx}");
                cached_root_in(
                    &roots_p,
                    9,
                    key.as_bytes(),
                    || crate::root::one_at_a_time_for(false),
                    || -> Result<u32, ()> {
                        both_in_make.wait();
                        Ok(200 + idx)
                    },
                )
            }));
        }
        for (idx, p) in parallel.into_iter().enumerate() {
            assert_eq!(p.join().expect("parallel worker panicked"), Ok(200 + idx as u32));
        }
    }

    #[test]
    fn borrowed_code_names_blobs_as_copied_code_did() {
        let vs: Vec<u8> = (0..4096u32).map(|i| (i * 31 % 251) as u8).collect();
        let ps: Vec<u8> = (0..777u32).map(|i| (i * 7 % 13) as u8).collect();
        // The copies the names were made of before: a stage's bytes out of
        // its description, none for an absent stage.
        let copied = |code: Option<&[u8]>| -> Vec<u8> {
            let desc = code.map_or(D3D12_SHADER_BYTECODE::default(), |c| D3D12_SHADER_BYTECODE {
                pShaderBytecode: c.as_ptr().cast(),
                BytecodeLength: c.len(),
            });
            if desc.pShaderBytecode.is_null() {
                return Vec::new();
            }
            // SAFETY: points at `code`, alive here.
            unsafe { std::slice::from_raw_parts(desc.pShaderBytecode.cast::<u8>(), desc.BytecodeLength) }.to_vec()
        };
        let root = [9u8, 8, 7];
        let gs = [5u8; 33];
        for (kind, code, state) in [
            ("compute", vec![Some(&vs[..])], ""),
            ("graphics", vec![Some(&vs[..]), Some(&ps[..])], "state"),
            ("graphics", vec![Some(&vs[..]), None], "state"),
            ("mesh triangles", vec![Some(&ps[..]), Some(&vs[..])], "mesh state"),
        ] {
            let borrowed: Vec<&[u8]> = code.iter().map(|c| c.unwrap_or(&[])).collect();
            let copies: Vec<Vec<u8>> = code.iter().map(|&c| copied(c)).collect();
            let copies: Vec<&[u8]> = copies.iter().map(|c| &c[..]).collect();
            assert_eq!(
                super::super::blobs::name(kind, &root, &borrowed, state),
                super::super::blobs::name(kind, &root, &copies, state),
                "{kind}"
            );
            let mut with_gs = borrowed.clone();
            with_gs.push(&gs);
            let mut copies_gs = copies.clone();
            copies_gs.push(&gs);
            assert_eq!(
                super::super::blobs::name(kind, &root, &with_gs, state),
                super::super::blobs::name(kind, &root, &copies_gs, state),
            );
        }
        assert!(code_slice(None).is_empty());
    }

    /// A serialized root signature with `constants` root constants.
    fn serialized_root(constants: u32) -> Vec<u8> {
        let param = D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: constants },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 { NumParameters: 1, pParameters: &param, ..Default::default() },
            },
        };
        let mut blob: Option<ID3DBlob> = None;
        // SAFETY: the description points at `param`, alive here.
        unsafe {
            D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).expect("serialized");
            let blob = blob.expect("blob");
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec()
        }
    }

    #[test]
    #[ignore = "requires a D3D12 hardware adapter and WARP"]
    fn root_signatures_and_device2_are_kept_per_device() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
        use windows::core::Interface;
        let device = |adapter: Option<&windows::core::IUnknown>| {
            let mut device: Option<ID3D12Device> = None;
            // SAFETY: a plain device creation.
            unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }.expect("device");
            device.expect("device")
        };
        let hardware = device(None);
        // SAFETY: plain DXGI calls.
        let warp: IDXGIAdapter = unsafe { CreateDXGIFactory1::<IDXGIFactory4>().expect("factory").EnumWarpAdapter() }
            .expect("WARP");
        let warp = device(Some(&warp.cast().expect("IUnknown")));
        // vkd3d-proton (larp under Wine) hands back the hardware device for
        // the WARP adapter, so there is no second device to compare with.
        let two_devices = hardware.as_raw() != warp.as_raw();
        if !two_devices {
            eprintln!("WARP gave the hardware device itself; the cross-device checks are skipped");
        }

        let (four, eight) = (serialized_root(4), serialized_root(8));
        let a = cached_root(&hardware, &four).expect("made");
        let b = cached_root(&hardware, &four).expect("kept");
        assert_eq!(a.as_raw(), b.as_raw(), "one root signature per device and bytes");
        assert_ne!(a.as_raw(), cached_root(&hardware, &eight).expect("made").as_raw());
        if two_devices {
            let w = cached_root(&warp, &four).expect("made on WARP");
            assert_ne!(a.as_raw(), w.as_raw(), "another device makes its own");
            assert_eq!(
                w.as_raw(),
                cached_root(&warp, &four).expect("kept").as_raw()
            );
        }
        assert!(cached_root(&hardware, b"not a root signature").is_err());
        assert!(cached_root(&hardware, b"not a root signature").is_err(), "a failure is not kept");

        let first = device2(&hardware).expect("ID3D12Device2");
        assert!(std::ptr::eq(first, device2(&hardware).expect("kept")));
        if two_devices {
            assert!(device2(&warp).is_none(), "another device asks afresh");
        }
    }
}

#[cfg(test)]
mod quad_mask_tests {
    use super::*;

    /// A state that takes the quad mask: depth test on, depth format 20
    /// (`DXGI_FORMAT_D32_FLOAT_S8X24_UINT`), triangles, one sample.
    fn eligible() -> GraphicsState {
        let mut g = GraphicsState::default();
        g.depth.DepthEnable = true.into();
        g.depth_format = DXGI_FORMAT(20);
        g.topology = D3D12_PRIMITIVE_TOPOLOGY_TYPE(3);
        g.samples.Count = 1;
        g
    }

    #[test]
    fn takes_quad_mask_accepts_depth_tested_single_sample_triangles() {
        assert!(eligible().takes_quad_mask());
    }

    #[test]
    fn takes_quad_mask_rejects_each_other_case() {
        let mut g = eligible();
        g.depth.DepthEnable = false.into();
        assert!(!g.takes_quad_mask(), "depth test off");

        let mut g = eligible();
        g.depth_format = DXGI_FORMAT(40); // D32_FLOAT
        assert!(!g.takes_quad_mask(), "other depth format");
        g.depth_format = DXGI_FORMAT(0);
        assert!(!g.takes_quad_mask(), "no depth format");

        for topology in [0, 1, 2, 4] {
            let mut g = eligible();
            g.topology = D3D12_PRIMITIVE_TOPOLOGY_TYPE(topology);
            assert!(!g.takes_quad_mask(), "topology type {topology}");
        }

        for count in [2, 4, 8] {
            let mut g = eligible();
            g.samples.Count = count;
            assert!(!g.takes_quad_mask(), "{count} samples");
        }
    }

    #[test]
    fn the_default_state_does_not_take_the_quad_mask() {
        // Topology undefined and no depth format: not prewarmed.
        assert!(!GraphicsState::default().takes_quad_mask());
    }
}

#[cfg(test)]
mod host_blend_tests {
    use super::*;

    const ALL: u8 = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;

    /// A target's blend as plain values, to compare two descriptions.
    fn target(t: &D3D12_RENDER_TARGET_BLEND_DESC) -> (bool, bool, [i32; 7], u8) {
        (
            t.BlendEnable.as_bool(),
            t.LogicOpEnable.as_bool(),
            [
                t.SrcBlend.0,
                t.DestBlend.0,
                t.BlendOp.0,
                t.SrcBlendAlpha.0,
                t.DestBlendAlpha.0,
                t.BlendOpAlpha.0,
                t.LogicOp.0,
            ],
            t.RenderTargetWriteMask,
        )
    }

    fn same(a: &D3D12_BLEND_DESC, b: &D3D12_BLEND_DESC) -> bool {
        a.AlphaToCoverageEnable.as_bool() == b.AlphaToCoverageEnable.as_bool()
            && a.IndependentBlendEnable.as_bool() == b.IndependentBlendEnable.as_bool()
            && (0..8).all(|i| target(&a.RenderTarget[i]) == target(&b.RenderTarget[i]))
    }

    fn targets(formats: &[DXGI_FORMAT]) -> D3D12_RT_FORMAT_ARRAY {
        let mut t = D3D12_RT_FORMAT_ARRAY { NumRenderTargets: formats.len() as u32, ..Default::default() };
        t.RTFormats[..formats.len()].copy_from_slice(formats);
        t
    }

    /// The blend [`host_blend_for`] gives a masked target on Intel: on, `0 * source + 1 *
    /// destination` for colour and alpha, every channel written.
    fn is_noop(t: &D3D12_RENDER_TARGET_BLEND_DESC) -> bool {
        t.BlendEnable.as_bool()
            && !t.LogicOpEnable.as_bool()
            && t.SrcBlend == D3D12_BLEND_ZERO
            && t.DestBlend == D3D12_BLEND_ONE
            && t.BlendOp == D3D12_BLEND_OP_ADD
            && t.SrcBlendAlpha == D3D12_BLEND_ZERO
            && t.DestBlendAlpha == D3D12_BLEND_ONE
            && t.BlendOpAlpha == D3D12_BLEND_OP_ADD
            && t.RenderTargetWriteMask == ALL
    }

    /// #772: Windows RDNA 3 disables conservative rasterization ONLY on the
    /// cable mesh (`38ad582f523fd7cf`) + pixel (`d42a2d8a9d2c954a`) pair.
    #[test]
    fn rdna3_cable_mesh_conservative_raster_predicate_is_strictly_gated() {
        const CABLE_MS: &str = "38ad582f523fd7cf";
        const CABLE_PS: &str = "d42a2d8a9d2c954a";
        const OTHER_MS: &str = "8f690b0f5dbbce02";
        const OTHER_PS: &str = "1111111111111111";

        for id in [0x7440, 0x744c, 0x747e, 0x7480, 0x749f] {
            assert!(
                leave_out_mesh_conservative_raster(0x1002, id, false, CABLE_MS, Some(CABLE_PS)),
                "Windows RDNA3 {id:#x} + target hashes"
            );
            assert!(
                !leave_out_mesh_conservative_raster(0x1002, id, true, CABLE_MS, Some(CABLE_PS)),
                "Wine RDNA3 {id:#x} stays unchanged"
            );
        }
        // Non-target hashes on Windows RDNA3 stay unchanged.
        assert!(!leave_out_mesh_conservative_raster(0x1002, 0x744c, false, OTHER_MS, Some(CABLE_PS)));
        assert!(!leave_out_mesh_conservative_raster(0x1002, 0x744c, false, CABLE_MS, Some(OTHER_PS)));
        assert!(!leave_out_mesh_conservative_raster(0x1002, 0x744c, false, CABLE_MS, None));
        // Non-RDNA3 AMD (RDNA2, RDNA4, integrated RDNA3), Intel B580, and NVIDIA stay unchanged.
        for (vendor, id) in [
            (0x1002, 0x73bf), // RDNA2
            (0x1002, 0x7422), // RDNA2
            (0x1002, 0x7550), // RDNA4
            (0x1002, 0x15bf), // integrated RDNA3
            (0x8086, 0xe20b), // Intel Arc B580
            (0x8086, 0x56a0), // Intel Arc Alchemist
            (0x10de, 0x2d05), // NVIDIA RTX 5060
            (0x10de, 0x744c), // NVIDIA with colliding id
        ] {
            assert!(
                !leave_out_mesh_conservative_raster(vendor, id, false, CABLE_MS, Some(CABLE_PS)),
                "{vendor:#06x}:{id:#06x} must stay unchanged"
            );
        }

        // Verify mesh_raster toggles ConservativeRaster and separates the PSO blob key.
        let mut g = GraphicsState::default();
        g.rasterizer.ConservativeRaster = D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON;
        g.rasterizer.DepthBias = 7;
        g.rasterizer.CullMode = D3D12_CULL_MODE_NONE;
        let asked = g.describe();
        let blob_key = |state: &str| {
            super::super::blobs::name("mesh triangles", b"root", &[b"ms", b"ps"], state)
        };

        let (kept, state, changed) = mesh_raster(g.rasterizer, asked.clone(), false);
        assert_eq!(kept.ConservativeRaster, D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON);
        assert_eq!((state, changed), (asked.clone(), false));

        let (off, state, changed) = mesh_raster(g.rasterizer, asked.clone(), true);
        assert!(changed);
        assert_eq!(off.ConservativeRaster, D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF);
        assert_ne!(blob_key(&state), blob_key(&asked));
        let restored = D3D12_RASTERIZER_DESC {
            ConservativeRaster: D3D12_CONSERVATIVE_RASTERIZATION_MODE_ON,
            ..off
        };
        assert_eq!(restored, g.rasterizer);

        g.rasterizer.ConservativeRaster = D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF;
        let plain = g.describe();
        let (same, state, changed) = mesh_raster(g.rasterizer, plain.clone(), true);
        assert_eq!((same, state, changed), (g.rasterizer, plain, false));
    }

    #[test]
    fn intel_glass_depth_leaves_non_intel_unchanged() {
        let mut g = GraphicsState::default();
        g.depth_format = DXGI_FORMAT_D32_FLOAT_S8X24_UINT;
        g.depth.DepthEnable = true.into();
        g.depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
        g.rasterizer.DepthBias = 0;

        for (hash, func) in [
            (INTEL_GLASS_SHADE_PIXEL, D3D12_COMPARISON_FUNC_GREATER_EQUAL),
            (INTEL_GLASS_REFRACT_PIXEL, D3D12_COMPARISON_FUNC_EQUAL),
        ] {
            g.depth.DepthFunc = func;
            let asked = g.describe();
            let (raster, depth, state, changed) = mesh_intel_glass_depth(
                false,
                Some(hash),
                g.depth_format,
                g.rasterizer,
                g.depth,
                asked.clone(),
            );
            assert!(!changed, "non-Intel must not mutate {hash}");
            assert_eq!(raster, g.rasterizer);
            assert_eq!(depth, g.depth);
            assert_eq!(state, asked);
        }
    }

    #[test]
    fn intel_glass_depth_biases_shade_pixel_and_splits_blob_key() {
        let blob_key = |state: &str| {
            super::super::blobs::name("mesh triangles", b"root", &[b"ms", b"ps"], state)
        };

        for fmt in [DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_D32_FLOAT] {
            let mut g = GraphicsState::default();
            g.depth_format = fmt;
            g.depth.DepthEnable = true.into();
            g.depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
            g.depth.DepthFunc = D3D12_COMPARISON_FUNC_GREATER_EQUAL;
            g.rasterizer.DepthBias = 0;
            g.rasterizer.DepthBiasClamp = 0.25;
            let asked = g.describe();

            let (raster, depth, state, changed) = mesh_intel_glass_depth(
                true,
                Some(INTEL_GLASS_SHADE_PIXEL),
                g.depth_format,
                g.rasterizer,
                g.depth,
                asked.clone(),
            );
            assert!(changed, "format {} must apply bias", fmt.0);
            assert_eq!(raster.DepthBias, INTEL_GLASS_DEPTH_BIAS);
            assert_eq!(raster.DepthBiasClamp, 0.0);
            assert_eq!(depth.DepthFunc, D3D12_COMPARISON_FUNC_GREATER_EQUAL);
            assert_eq!(depth, g.depth);
            assert_ne!(blob_key(&state), blob_key(&asked));
            let restored = D3D12_RASTERIZER_DESC {
                DepthBias: 0,
                DepthBiasClamp: 0.25,
                ..raster
            };
            assert_eq!(restored, g.rasterizer);
        }
    }

    #[test]
    fn intel_glass_depth_relaxes_refract_pixel_and_splits_blob_key() {
        let blob_key = |state: &str| {
            super::super::blobs::name("mesh triangles", b"root", &[b"ms", b"ps"], state)
        };

        let mut g = GraphicsState::default();
        g.depth_format = DXGI_FORMAT_D32_FLOAT_S8X24_UINT;
        g.depth.DepthEnable = true.into();
        g.depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
        g.depth.DepthFunc = D3D12_COMPARISON_FUNC_EQUAL;
        g.rasterizer.DepthBias = 0;
        g.rasterizer.DepthBiasClamp = 0.5;
        let asked = g.describe();

        let (raster, depth, state, changed) = mesh_intel_glass_depth(
            true,
            Some(INTEL_GLASS_REFRACT_PIXEL),
            g.depth_format,
            g.rasterizer,
            g.depth,
            asked.clone(),
        );
        assert!(changed);
        assert_eq!(depth.DepthFunc, D3D12_COMPARISON_FUNC_GREATER_EQUAL);
        assert_eq!(raster.DepthBias, INTEL_GLASS_DEPTH_BIAS);
        assert_eq!(raster.DepthBiasClamp, 0.0);
        assert_ne!(blob_key(&state), blob_key(&asked));
        let restored_depth = D3D12_DEPTH_STENCIL_DESC {
            DepthFunc: D3D12_COMPARISON_FUNC_EQUAL,
            ..depth
        };
        assert_eq!(restored_depth, g.depth);
    }

    #[test]
    fn intel_glass_depth_negative_guards_leave_state_untouched() {
        let base = |func: D3D12_COMPARISON_FUNC| {
            let mut g = GraphicsState::default();
            g.depth_format = DXGI_FORMAT_D32_FLOAT_S8X24_UINT;
            g.depth.DepthEnable = true.into();
            g.depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
            g.depth.DepthFunc = func;
            g.rasterizer.DepthBias = 0;
            g
        };

        let assert_unchanged = |label: &str, g: &GraphicsState, ps: Option<&str>| {
            let asked = g.describe();
            let (raster, depth, state, changed) = mesh_intel_glass_depth(
                true,
                ps,
                g.depth_format,
                g.rasterizer,
                g.depth,
                asked.clone(),
            );
            assert!(!changed, "{label}: must stay unchanged");
            assert_eq!(raster, g.rasterizer, "{label}: raster");
            assert_eq!(depth, g.depth, "{label}: depth");
            assert_eq!(state, asked, "{label}: state");
        };

        // Non-zero DepthBias.
        let mut g = base(D3D12_COMPARISON_FUNC_GREATER_EQUAL);
        g.rasterizer.DepthBias = 1;
        assert_unchanged("non-zero bias on 1af4", &g, Some(INTEL_GLASS_SHADE_PIXEL));

        // DepthWriteMask::ALL.
        let mut g = base(D3D12_COMPARISON_FUNC_EQUAL);
        g.depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL;
        assert_unchanged("depth writes on c720", &g, Some(INTEL_GLASS_REFRACT_PIXEL));

        // DepthEnable == false.
        let mut g = base(D3D12_COMPARISON_FUNC_GREATER_EQUAL);
        g.depth.DepthEnable = false.into();
        assert_unchanged("depth disabled on 1af4", &g, Some(INTEL_GLASS_SHADE_PIXEL));

        // Non-D32 depth format.
        let mut g = base(D3D12_COMPARISON_FUNC_EQUAL);
        g.depth_format = DXGI_FORMAT_D24_UNORM_S8_UINT;
        assert_unchanged("D24S8 on c720", &g, Some(INTEL_GLASS_REFRACT_PIXEL));

        // Unrelated or missing pixel hash.
        let g = base(D3D12_COMPARISON_FUNC_GREATER_EQUAL);
        assert_unchanged("unrelated hash", &g, Some("1111111111111111"));
        assert_unchanged("no pixel hash", &g, None);

        // Mismatched DepthFunc (1af4 with EQUAL, c720 with GREATER_EQUAL).
        let g = base(D3D12_COMPARISON_FUNC_EQUAL);
        assert_unchanged("1af4 with EQUAL", &g, Some(INTEL_GLASS_SHADE_PIXEL));
        let g = base(D3D12_COMPARISON_FUNC_GREATER_EQUAL);
        assert_unchanged("c720 with GREATER_EQUAL", &g, Some(INTEL_GLASS_REFRACT_PIXEL));
    }

    #[test]
    fn depth_stencil1_preserves_mutated_depth_func_with_depth_bounds() {
        let mut g = GraphicsState::default();
        g.depth_format = DXGI_FORMAT_D32_FLOAT_S8X24_UINT;
        g.depth.DepthEnable = true.into();
        g.depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
        g.depth.DepthFunc = D3D12_COMPARISON_FUNC_EQUAL;
        g.depth.StencilEnable = true.into();
        g.depth.StencilReadMask = 0x7f;
        g.depth.StencilWriteMask = 0x0f;

        let (_, depth, _, changed) = mesh_intel_glass_depth(
            true,
            Some(INTEL_GLASS_REFRACT_PIXEL),
            g.depth_format,
            g.rasterizer,
            g.depth,
            g.describe(),
        );
        assert!(changed);

        let d1 = depth_stencil1(&depth, true);
        assert!(d1.DepthBoundsTestEnable.as_bool());
        assert_eq!(d1.DepthFunc, D3D12_COMPARISON_FUNC_GREATER_EQUAL);
        assert_eq!(d1.DepthEnable, depth.DepthEnable);
        assert_eq!(d1.DepthWriteMask, depth.DepthWriteMask);
        assert_eq!(d1.StencilEnable, depth.StencilEnable);
        assert_eq!(d1.StencilReadMask, depth.StencilReadMask);
        assert_eq!(d1.StencilWriteMask, depth.StencilWriteMask);
        assert_eq!(d1.FrontFace, depth.FrontFace);
        assert_eq!(d1.BackFace, depth.BackFace);
    }

    #[test]
    fn depth_format_118_scales_depth_bias_regardless_of_subobject_order() {
        let read_pair = |order_10_first: bool, fmt: u32, bias: i32| {
            let mut g = GraphicsState::default();
            let mut sub10 = [0u8; 4 + size_of::<D3D12_RASTERIZER_DESC>()];
            sub10[..4].copy_from_slice(&10u32.to_le_bytes());
            let mut rast = D3D12_RASTERIZER_DESC::default();
            rast.DepthBias = bias;
            // SAFETY: writing a POD desc into a byte buffer of exact size.
            unsafe {
                sub10[4..].as_mut_ptr().cast::<D3D12_RASTERIZER_DESC>().write_unaligned(rast);
            }
            let mut sub16 = [0u8; 8];
            sub16[..4].copy_from_slice(&16u32.to_le_bytes());
            sub16[4..].copy_from_slice(&fmt.to_le_bytes());
            // SAFETY: valid whole subobject buffers.
            unsafe {
                if order_10_first {
                    assert!(g.read(10, sub10.as_ptr()));
                    assert!(g.read(16, sub16.as_ptr()));
                } else {
                    assert!(g.read(16, sub16.as_ptr()));
                    assert!(g.read(10, sub10.as_ptr()));
                }
            }
            g
        };

        for (bias, expected) in [(-4, -1024), (0, 0), (3, 768), (i32::MIN, i32::MIN), (i32::MAX, i32::MAX)] {
            let a = read_pair(true, 118, bias);
            let b = read_pair(false, 118, bias);
            assert_eq!(a.depth_format.0, 45);
            assert_eq!(a.host_rasterizer().DepthBias, expected);
            assert_eq!(b.host_rasterizer().DepthBias, expected);
            assert_eq!(a.describe(), b.describe());
        }

        // Non-118 formats (including native 45) keep DepthBias unscaled and
        // produce a distinct blob state description when DepthBias != 0.
        let d118 = read_pair(true, 118, -4);
        for fmt in [45u32, 40, 55, 20] {
            let other = read_pair(true, fmt, -4);
            assert_eq!(other.host_rasterizer().DepthBias, -4);
            if fmt == 45 {
                assert_ne!(other.describe(), d118.describe());
            }
        }
    }

    /// #3990's case: one description per target, the first masked.
    #[test]
    fn intel_zero_write_mask_uses_noop_blend() {
        let mut blend = D3D12_BLEND_DESC::default();
        blend.IndependentBlendEnable = true.into();
        blend.RenderTarget[0].RenderTargetWriteMask = 0;
        blend.RenderTarget[1].RenderTargetWriteMask = ALL;
        let t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM]);

        let intel = host_blend_for(&blend, &t, true);
        assert!(is_noop(&intel.RenderTarget[0]));
        // The target that is written keeps its own blend.
        assert_eq!(target(&intel.RenderTarget[1]), target(&blend.RenderTarget[1]));
        assert!(intel.IndependentBlendEnable.as_bool());

        let other = host_blend_for(&blend, &t, false);
        assert!(same(&other, &blend));
    }

    /// One description for every target, masked: each target gets its own copy, and only
    /// those that are no integer targets (and are targets of the pipeline) get the blend.
    #[test]
    fn intel_shared_description_is_split_per_target() {
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = 0;
        let t = targets(&[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8_UINT, DXGI_FORMAT_R11G11B10_FLOAT]);

        let intel = host_blend_for(&blend, &t, true);
        assert!(intel.IndependentBlendEnable.as_bool());
        assert!(is_noop(&intel.RenderTarget[0]));
        assert!(is_noop(&intel.RenderTarget[2]));
        // The integer target stays masked, with no blend (D3D12 allows none there).
        assert_eq!(intel.RenderTarget[1].RenderTargetWriteMask, 0);
        assert!(!intel.RenderTarget[1].BlendEnable.as_bool());
        // Past the pipeline's targets: the title's description, as copied.
        for i in 3..8 {
            assert_eq!(target(&intel.RenderTarget[i]), target(&blend.RenderTarget[0]), "target {i}");
        }

        assert!(same(&host_blend_for(&blend, &t, false), &blend));
    }

    /// Without a masked target that is no integer one, an Intel host's description is the
    /// one every host gets.
    #[test]
    fn intel_without_a_masked_target_is_as_any_host() {
        // Every target written.
        let mut written = D3D12_BLEND_DESC::default();
        written.RenderTarget[0].RenderTargetWriteMask = ALL;
        written.RenderTarget[0].BlendEnable = true.into();
        let t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT]);
        assert!(same(&host_blend_for(&written, &t, true), &written));
        assert!(same(&host_blend_for(&written, &t, false), &written));

        // A masked integer target only.
        let mut masked = D3D12_BLEND_DESC::default();
        masked.IndependentBlendEnable = true.into();
        masked.RenderTarget[0].RenderTargetWriteMask = ALL;
        masked.RenderTarget[1].RenderTargetWriteMask = 0;
        let t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8_UINT]);
        assert!(same(&host_blend_for(&masked, &t, true), &masked));

        // A masked description beyond the pipeline's targets.
        let mut beyond = D3D12_BLEND_DESC::default();
        beyond.IndependentBlendEnable = true.into();
        beyond.RenderTarget[0].RenderTargetWriteMask = ALL;
        beyond.RenderTarget[1].RenderTargetWriteMask = 0;
        let t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM]);
        assert!(same(&host_blend_for(&beyond, &t, true), &beyond));

        // No targets at all (a depth-only pipeline).
        let none = D3D12_BLEND_DESC::default();
        assert!(same(&host_blend_for(&none, &targets(&[]), true), &none));
    }

    /// What every host got before the Intel flag: blending off on integer targets, and
    /// nothing else changed, whatever the write masks; with the flag both rules apply.
    #[test]
    fn integer_targets_lose_blending_on_every_host() {
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].BlendEnable = true.into();
        blend.RenderTarget[0].SrcBlend = D3D12_BLEND_SRC_ALPHA;
        blend.RenderTarget[0].DestBlend = D3D12_BLEND_INV_SRC_ALPHA;
        blend.RenderTarget[0].RenderTargetWriteMask = ALL;
        let t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8_UINT]);

        for intel in [false, true] {
            let host = host_blend_for(&blend, &t, intel);
            assert!(host.IndependentBlendEnable.as_bool(), "intel={intel}");
            assert_eq!(target(&host.RenderTarget[0]), target(&blend.RenderTarget[0]), "intel={intel}");
            assert!(!host.RenderTarget[1].BlendEnable.as_bool(), "intel={intel}");
            assert_eq!(host.RenderTarget[1].RenderTargetWriteMask, ALL, "intel={intel}");
        }

        // Both at once on Intel: a masked colour target beside a blended integer one.
        let mut both = D3D12_BLEND_DESC::default();
        both.IndependentBlendEnable = true.into();
        both.RenderTarget[0].RenderTargetWriteMask = 0;
        both.RenderTarget[1].BlendEnable = true.into();
        both.RenderTarget[1].RenderTargetWriteMask = ALL;
        let host = host_blend_for(&both, &t, true);
        assert!(is_noop(&host.RenderTarget[0]));
        assert!(!host.RenderTarget[1].BlendEnable.as_bool());
        let host = host_blend_for(&both, &t, false);
        assert_eq!(target(&host.RenderTarget[0]), target(&both.RenderTarget[0]));
        assert!(!host.RenderTarget[1].BlendEnable.as_bool());
    }

    #[test]
    fn depth_stencil_writes_tracks_depth_and_stencil_masks() {
        let off = D3D12_DEPTH_STENCIL_DESC::default();
        assert!(!depth_stencil_writes(&off));

        let mut depth_ro = D3D12_DEPTH_STENCIL_DESC::default();
        depth_ro.DepthEnable = true.into();
        depth_ro.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
        assert!(!depth_stencil_writes(&depth_ro));

        let mut depth_rw = D3D12_DEPTH_STENCIL_DESC::default();
        depth_rw.DepthEnable = true.into();
        depth_rw.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL;
        assert!(depth_stencil_writes(&depth_rw));

        let mut stencil_ro = D3D12_DEPTH_STENCIL_DESC::default();
        stencil_ro.StencilEnable = true.into();
        stencil_ro.StencilWriteMask = 0;
        assert!(!depth_stencil_writes(&stencil_ro));

        let mut stencil_rw = D3D12_DEPTH_STENCIL_DESC::default();
        stencil_rw.StencilEnable = true.into();
        stencil_rw.StencilWriteMask = 0xff;
        assert!(depth_stencil_writes(&stencil_rw));
    }

    #[test]
    fn root_descriptor_flags_marks_metadata_srvs_static_while_set() {
        use larp_shader::emit::{SLOT_SHIFTS, SLOT_STRIDES};

        assert_eq!(
            root_descriptor_flags(D3D12_ROOT_PARAMETER_TYPE_SRV, SLOT_STRIDES),
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
        );
        assert_eq!(
            root_descriptor_flags(D3D12_ROOT_PARAMETER_TYPE_SRV, SLOT_SHIFTS),
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
        );
        // Non-metadata SRVs and all CBV/UAV root descriptors stay DATA_VOLATILE.
        assert_eq!(
            root_descriptor_flags(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
        );
        assert_eq!(
            root_descriptor_flags(D3D12_ROOT_PARAMETER_TYPE_CBV, SLOT_STRIDES),
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
        );
        assert_eq!(
            root_descriptor_flags(D3D12_ROOT_PARAMETER_TYPE_UAV, SLOT_SHIFTS),
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
        );
    }

    #[test]
    fn tri_gs_is_preserved_when_rect_gs_is_none() {
        let sentinel = [0x11u8, 0x22, 0x33, 0x44];
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC::default();
        desc.GS = D3D12_SHADER_BYTECODE {
            pShaderBytecode: sentinel.as_ptr().cast(),
            BytecodeLength: sentinel.len(),
        };
        let mut seen = Vec::new();
        let made = with_rect_fallback(
            false,
            |with_gs| {
                if should_clear_gs(false, with_gs) {
                    desc.GS = D3D12_SHADER_BYTECODE::default();
                }
                seen.push((with_gs, desc.GS.BytecodeLength));
                Ok(42u32)
            },
            || false,
            || panic!("rect fallback must not retry when rect_gs is None"),
        );
        assert!(matches!(made, Fallback::Made(42, false)));
        assert_eq!(seen, vec![(false, sentinel.len())]);
    }

    #[test]
    fn rect_gs_kept_on_primary_and_cleared_on_fallback() {
        let sentinel = [0xAAu8, 0xBB, 0xCC, 0xDD];
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC::default();
        desc.GS = D3D12_SHADER_BYTECODE {
            pShaderBytecode: sentinel.as_ptr().cast(),
            BytecodeLength: sentinel.len(),
        };
        let mut seen = Vec::new();
        let mut retries = 0u32;
        let made = with_rect_fallback(
            true,
            |with_gs| {
                if should_clear_gs(true, with_gs) {
                    desc.GS = D3D12_SHADER_BYTECODE::default();
                }
                seen.push((with_gs, desc.GS.BytecodeLength));
                if with_gs {
                    Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80070057u32 as i32)))
                } else {
                    Ok(7u32)
                }
            },
            || false,
            || retries += 1,
        );
        assert!(matches!(made, Fallback::Made(7, false)));
        assert_eq!(retries, 1);
        assert_eq!(seen, vec![(true, sentinel.len()), (false, 0)]);
    }

    #[test]
    fn tri_gs_refused_runs_standin_fallback_once_and_passed_over_never_retries() {
        let err = || windows::core::Error::from_hresult(windows::core::HRESULT(0x80070057u32 as i32));
        let mut translated = 0u32;
        let mut made_calls = 0u32;
        let mut retried = 0u32;
        let res = with_tri_gs_standin_fallback(
            Fallback::<u32>::Refused(err()),
            true,
            || {
                translated += 1;
                Some(b"standin-ps".to_vec())
            },
            |ps| {
                made_calls += 1;
                assert_eq!(ps.as_slice(), b"standin-ps");
                Ok(99)
            },
            || false,
            |_| retried += 1,
        );
        assert!(matches!(res, Fallback::Made(99, false)));
        assert_eq!((translated, made_calls, retried), (1, 1, 1));

        let mut translated_po = 0u32;
        let mut made_po = 0u32;
        let po = with_tri_gs_standin_fallback(
            Fallback::<u32>::PassedOver,
            true,
            || {
                translated_po += 1;
                Some(b"standin-ps".to_vec())
            },
            |_| {
                made_po += 1;
                Ok(1)
            },
            || false,
            |_| panic!("PassedOver must not retry with stand-in PS"),
        );
        assert!(matches!(po, Fallback::PassedOver));
        assert_eq!((translated_po, made_po), (0, 0));

        // When the stand-in itself is passed over, return PassedOver (not Refused).
        let po2 = with_tri_gs_standin_fallback(
            Fallback::<u32>::Refused(err()),
            true,
            || Some(b"standin-ps".to_vec()),
            |_| Err(err()),
            || true,
            |_| {},
        );
        assert!(matches!(po2, Fallback::PassedOver));
    }

    #[test]
    fn gc7_retry_exactly_once() {
        let err = || windows::core::Error::from(windows::Win32::Foundation::E_FAIL);

        // 1. Primary success -> 0 retries.
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(true, CreateOutcome::Ok(1u32), || {
            calls += 1;
            CreateOutcome::Ok(2)
        });
        assert!(matches!(out, CreateOutcome::Ok(1)));
        assert!(!retried);
        assert_eq!(calls, 0);

        // 2. Primary OtherError -> fallback success (exactly 1 retry).
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(true, CreateOutcome::OtherError(err()), || {
            calls += 1;
            CreateOutcome::Ok(2u32)
        });
        assert!(matches!(out, CreateOutcome::Ok(2)));
        assert!(retried);
        assert_eq!(calls, 1);

        // 3. Primary OtherError -> fallback OtherError (stops at 1 retry, no recursion).
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(true, CreateOutcome::<u32>::OtherError(err()), || {
            calls += 1;
            CreateOutcome::OtherError(err())
        });
        assert!(matches!(out, CreateOutcome::OtherError(_)));
        assert!(retried);
        assert_eq!(calls, 1);

        // 4. OutOfMemory -> NEVER retries.
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(true, CreateOutcome::OutOfMemory(err()), || {
            calls += 1;
            CreateOutcome::Ok(2u32)
        });
        assert!(matches!(out, CreateOutcome::OutOfMemory(_)));
        assert!(!retried);
        assert_eq!(calls, 0);

        // 5. DeviceRemoved -> NEVER retries.
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(true, CreateOutcome::DeviceRemoved(err()), || {
            calls += 1;
            CreateOutcome::Ok(2u32)
        });
        assert!(matches!(out, CreateOutcome::DeviceRemoved(_)));
        assert!(!retried);
        assert_eq!(calls, 0);

        // 6. PassedOver -> NEVER retries.
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(true, CreateOutcome::PassedOver, || {
            calls += 1;
            CreateOutcome::Ok(2u32)
        });
        assert!(matches!(out, CreateOutcome::PassedOver));
        assert!(!retried);
        assert_eq!(calls, 0);

        // 7. Cancelled -> NEVER retries.
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(true, CreateOutcome::Cancelled, || {
            calls += 1;
            CreateOutcome::Ok(2u32)
        });
        assert!(matches!(out, CreateOutcome::Cancelled));
        assert!(!retried);
        assert_eq!(calls, 0);

        // 8. No fallback available -> NEVER retries on OtherError.
        let mut calls = 0u32;
        let (out, retried) = gc7_retry_compute_pso(false, CreateOutcome::OtherError(err()), || {
            calls += 1;
            CreateOutcome::Ok(2u32)
        });
        assert!(matches!(out, CreateOutcome::OtherError(_)));
        assert!(!retried);
        assert_eq!(calls, 0);

        // 8. Recomputed original PSO name via existing blobs::name API differs from replaced PSO name.
        let replaced_name =
            crate::pipeline::blobs::name("compute", b"root-replaced", &[b"dxil-gc7-replaced"], "");
        let original_name =
            crate::pipeline::blobs::name("compute", b"root-original", &[b"dxil-gc7-original"], "");
        assert_ne!(replaced_name, original_name);
        assert_eq!(
            original_name,
            crate::pipeline::blobs::name("compute", b"root-original", &[b"dxil-gc7-original"], "")
        );
    }

    fn sample_host_shader() -> larp_shader::emit::HostShader {
        use larp_shader::emit::{HostShader, StaticSampler, UserData};
        use larp_shader::resource::RootIndexedView;
        use larp_shader::{HwStage, RootType};

        HostShader {
            stage: HwStage::Ps,
            dxil: vec![1, 2, 3, 4],
            user_data: vec![
                UserData { index: 0, slot: 1, root: RootType::Constants, dword: 0 },
                UserData { index: 1, slot: 2, root: RootType::Table, dword: 0 },
            ],
            samplers: vec![[1, 2, 3, 4], [5, 6, 7, 8]],
            static_samplers: vec![
                StaticSampler {
                    filter: 0x15,
                    address: [1, 1, 1],
                    mip_lod_bias: 0.0,
                    max_anisotropy: 1,
                    comparison: 1,
                    border: 0,
                    min_lod: 0.0,
                    max_lod: 16.0,
                },
                StaticSampler {
                    filter: 0x55,
                    address: [3, 3, 3],
                    mip_lod_bias: 0.5,
                    max_anisotropy: 8,
                    comparison: 2,
                    border: 1,
                    min_lod: 1.0,
                    max_lod: 8.0,
                },
            ],
            root_cbvs: vec![1, 3],
            root_srvs: vec![2, 4],
            root_uavs: vec![5, 7],
            root_indexed_views: vec![
                RootIndexedView {
                    table_slot: 1,
                    constant_slot: 0,
                    constant_dword: 2,
                    byte_offset: 16,
                    shift: 4,
                },
                RootIndexedView {
                    table_slot: 2,
                    constant_slot: 1,
                    constant_dword: 4,
                    byte_offset: 32,
                    shift: 5,
                },
            ],
            half_views: vec![(1, 8), (2, 16)],
            half_accesses: 2,
            lds_meetings: [1, 0],
            constant_reads: vec![(1, 0, 16, 0)],
            slot_views: vec![(1, 0), (2, 3)],
        }
    }

    fn sample_translated(mut host: larp_shader::emit::HostShader, replaced: bool) -> Translated {
        let code = crate::pipeline::Code::take(&mut host, replaced);
        Translated {
            host,
            code,
            used: Vec::new(),
            stores: false,
            stores_by_address: false,
            stores_images: false,
            threads: None,
            replaced,
            fallback: None,
        }
    }

    #[test]
    fn bound_alike_accepts_identical_bindings_and_ignores_non_binding_metadata() {
        let own = sample_host_shader();
        let mut made = own.clone();
        made.dxil = vec![9, 8, 7, 6, 5];
        made.samplers.clear();
        made.half_accesses = 99;
        made.lds_meetings = [3, 4];
        made.constant_reads.clear();
        assert!(bound_alike(&made, &own));
    }

    #[test]
    fn bound_alike_rejects_changed_or_reversed_binding_fields() {
        let own = sample_host_shader();

        // 1. user_data: reversed & changed
        let mut m = own.clone();
        m.user_data.reverse();
        assert!(!bound_alike(&m, &own), "reversed user_data");
        let mut m = own.clone();
        m.user_data[0].slot = 9;
        assert!(!bound_alike(&m, &own), "changed user_data");

        // 2. static_samplers: reversed & changed
        let mut m = own.clone();
        m.static_samplers.reverse();
        assert!(!bound_alike(&m, &own), "reversed static_samplers");
        let mut m = own.clone();
        m.static_samplers[0].filter ^= 1;
        assert!(!bound_alike(&m, &own), "changed static_samplers");

        // 3. root_cbvs: reversed & changed
        let mut m = own.clone();
        m.root_cbvs.reverse();
        assert!(!bound_alike(&m, &own), "reversed root_cbvs");
        let mut m = own.clone();
        m.root_cbvs.push(9);
        assert!(!bound_alike(&m, &own), "changed root_cbvs");

        // 4. root_srvs: reversed & changed
        let mut m = own.clone();
        m.root_srvs.reverse();
        assert!(!bound_alike(&m, &own), "reversed root_srvs");
        let mut m = own.clone();
        m.root_srvs.push(9);
        assert!(!bound_alike(&m, &own), "changed root_srvs");

        // 5. root_uavs: reversed & changed
        let mut m = own.clone();
        m.root_uavs.reverse();
        assert!(!bound_alike(&m, &own), "reversed root_uavs");
        let mut m = own.clone();
        m.root_uavs.push(9);
        assert!(!bound_alike(&m, &own), "changed root_uavs");

        // 6. root_indexed_views: reversed & changed
        let mut m = own.clone();
        m.root_indexed_views.reverse();
        assert!(!bound_alike(&m, &own), "reversed root_indexed_views");
        let mut m = own.clone();
        m.root_indexed_views[0].byte_offset += 16;
        assert!(!bound_alike(&m, &own), "changed root_indexed_views");

        // 7. half_views: reversed & changed
        let mut m = own.clone();
        m.half_views.reverse();
        assert!(!bound_alike(&m, &own), "reversed half_views");
        let mut m = own.clone();
        m.half_views.push((3, 24));
        assert!(!bound_alike(&m, &own), "changed half_views");

        // 8. slot_views: reversed & changed
        let mut m = own.clone();
        m.slot_views.reverse();
        assert!(!bound_alike(&m, &own), "reversed slot_views");
        let mut m = own.clone();
        m.slot_views.push((3, 4));
        assert!(!bound_alike(&m, &own), "changed slot_views");
    }

    #[test]
    fn accept_triangle_variant_rejects_replacements_and_binding_mismatches() {
        let base = sample_host_shader();

        // Missing original translation -> rejected without retranslating.
        let mut warned = false;
        let out = accept_triangle_variant(
            None,
            || panic!("must not retranslate when original translation is missing"),
            || warned = true,
        );
        assert!(out.is_none());
        assert!(!warned);

        // Replaced stage -> rejected without retranslating or warning.
        let replaced = sample_translated(base.clone(), true);
        let mut warned = false;
        let out = accept_triangle_variant(
            Some(&replaced),
            || panic!("must not retranslate a replaced stage"),
            || warned = true,
        );
        assert!(out.is_none());
        assert!(!warned);

        // Non-replaced stage with matching bindings (and distinct non-empty DXIL) -> accepted.
        let own = sample_translated(base.clone(), false);
        assert!(own.host.dxil.is_empty());
        let mut candidate = base.clone();
        candidate.dxil = vec![0xAA, 0xBB, 0xCC];
        let mut warned = false;
        let out = accept_triangle_variant(
            Some(&own),
            || Some(candidate.clone()),
            || warned = true,
        );
        assert_eq!(out, Some(candidate));
        assert!(!warned);

        // Non-replaced stage with mismatched bindings -> discarded and warned.
        let mut mismatched = base.clone();
        mismatched.root_srvs.reverse();
        let mut warned = false;
        let out = accept_triangle_variant(
            Some(&own),
            || Some(mismatched),
            || warned = true,
        );
        assert!(out.is_none());
        assert!(warned);

        // Non-replaced stage where candidate returns None -> discarded without warning.
        let mut warned = false;
        let out = accept_triangle_variant(Some(&own), || None, || warned = true);
        assert!(out.is_none());
        assert!(!warned);
    }

    #[test]
    fn resolve_triangle_pairing_refuses_unpaired_when_producer_and_standin_missing() {
        let base = sample_host_shader();
        let own = sample_translated(base.clone(), false);

        // Compatible producer accepted without consulting stand-in.
        let ok = resolve_triangle_pairing(Some(vec![1u8, 2]), || -> Option<larp_shader::emit::HostShader> {
            panic!("stand-in must not run when a compatible producer exists")
        });
        assert_eq!(ok, Ok((Some(vec![1u8, 2]), None)));

        // No producer + compatible stand-in -> accepted with stand-in.
        let mut standin_ok = base.clone();
        standin_ok.dxil = vec![0xDE, 0xAD];
        let ok = resolve_triangle_pairing::<Vec<u8>, _>(None, || {
            accept_triangle_variant(Some(&own), || Some(standin_ok.clone()), || {})
        });
        assert_eq!(ok, Ok((None, Some(standin_ok))));

        // No producer + rejected stand-in (binding mismatch) -> refused cleanly (`Err(())`).
        let mut mismatched = base.clone();
        mismatched.root_cbvs.push(42);
        let mut warned = false;
        let refused = resolve_triangle_pairing::<Vec<u8>, _>(None, || {
            accept_triangle_variant(Some(&own), || Some(mismatched), || warned = true)
        });
        assert!(refused.is_err());
        assert!(warned);

        // No producer + replaced PS (cannot synthesize stand-in) -> refused cleanly (`Err(())`).
        let replaced = sample_translated(base, true);
        let refused = resolve_triangle_pairing::<Vec<u8>, _>(None, || {
            accept_triangle_variant(Some(&replaced), || panic!("must not retranslate"), || {})
        });
        assert!(refused.is_err());
    }
}
