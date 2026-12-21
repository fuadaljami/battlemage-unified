//! Preserve 2:6 temporal history for local RT shadows above Low. Deferred
//! lighting consumes linear R8, but the next tracer needs the original bytes.
use crate::{
    barriers::*, descriptor::View, draw::State, host::HostList, object::This, resource::HostTexture,
};
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU32, Ordering::{Acquire, Relaxed, Release}},
};
use windows::Win32::Graphics::{Direct3D12::*, Dxgi::Common::*};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Denoise,
    Tracer,
}

impl Role {
    pub(crate) fn of(hash: &str) -> Option<Self> {
        match hash {
            "b1eb5db361c10621" | "c07823591d4c66c0" => Some(Self::Denoise),
            "96ccb14ef981fd85" | "0e64f14fae060d04" | "002e93a6cc2aa355" | "dbdbf36298727135"
            | "07c93bfb77fecebb" => Some(Self::Tracer),
            _ => None,
        }
    }
}

const RING_PAIRS: u32 = 256;
const MAX_BACKUPS: usize = 4;
const CONSTANTS: u32 = 2;

const UNPACK_HLSL: &str = r#"
cbuffer Size : register(b0)
{
    uint width;
    uint height;
};
Texture2D<uint> src : register(t0);
RWTexture2D<uint> dst : register(u0);

[numthreads(16, 16, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= width || id.y >= height) return;
    uint b = src.Load(int3(id.xy, 0));
    if (b == 0u) return;
    float s = float(b & 63u) * (1.0f / 63.0f);
    dst[id.xy] = (uint)(s * s * 255.0f + 0.5f);
}
"#;

static UNPACKER: OnceLock<Option<Unpacker>> = OnceLock::new();
static DISABLED: OnceLock<()> = OnceLock::new();

fn disable(error: windows::core::Error) {
    if DISABLED.set(()).is_ok() {
        tracing::warn!(%error, "local shadow atlas unpack disabled");
    }
}

#[derive(Default)]
struct History {
    owed: bool,
}

impl History {
    fn visit(&mut self, role: Role) -> bool {
        let denoise = role == Role::Denoise;
        std::mem::replace(&mut self.owed, denoise) != denoise
    }
}

struct BackupEntry {
    atlas: Weak<HostTexture>,
    backup: ID3D12Resource,
    history: History,
}

// HostList::hold releases the pair on abandonment or after GPU retirement.
struct PairLease(&'static AtomicBool);

impl PairLease {
    fn claim(busy: &'static AtomicBool) -> Option<Self> {
        busy.compare_exchange(false, true, Acquire, Relaxed).ok().map(|_| Self(busy))
    }

    fn claim_any(next: &AtomicU32, busy: &'static [AtomicBool]) -> Option<(u32, Self)> {
        let len = busy.len() as u32;
        if len == 0 {
            return None;
        }
        let start = next.fetch_add(1, Relaxed);
        for offset in 0..len {
            let pair = start.wrapping_add(offset) % len;
            if let Some(lease) = Self::claim(&busy[pair as usize]) {
                return Some((pair, lease));
            }
        }
        None
    }
}

impl Drop for PairLease {
    fn drop(&mut self) {
        self.0.store(false, Release);
    }
}

struct Unpacker {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
    backups: Mutex<Vec<BackupEntry>>,
}

impl Unpacker {
    fn new(device: &ID3D12Device) -> windows::core::Result<Unpacker> {
        use windows::core::s;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let range = |range_type, at| D3D12_DESCRIPTOR_RANGE {
            RangeType: range_type,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: at,
        };
        let ranges = [
            range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 0),
            range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1),
        ];
        let params = [
            crate::host::root_param_constants(0, CONSTANTS),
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
            NumStaticSamplers: 0,
            pStaticSamplers: std::ptr::null(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let code = crate::host::compile(UNPACK_HLSL, s!("main"), s!("cs_5_1"))?;
        // SAFETY: descriptions point to live stack arrays and compiled bytecode;
        // D3D12 device calls create owned COM interfaces.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(
                blob.GetBufferPointer().cast::<u8>(),
                blob.GetBufferSize(),
            );
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let pipeline: ID3D12PipelineState =
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })?;
            let views: ID3D12DescriptorHeap =
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: RING_PAIRS * 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })?;
            Ok(Unpacker {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                root,
                pipeline,
                backups: Mutex::new(Vec::new()),
            })
        }
    }

    // HostTexture owns an immutable D3D resource. A resized atlas has a
    // different Arc identity. Keep most recently used entries at the end.
    fn backup(
        &self,
        device: &ID3D12Device,
        atlas: &Arc<HostTexture>,
        desc: &D3D12_RESOURCE_DESC,
        role: Role,
    ) -> Option<ID3D12Resource> {
        let mut made = None;
        loop {
            let mut entries = self.backups.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = entries
                .iter()
                .position(|e| e.atlas.as_ptr() == Arc::as_ptr(atlas))
            {
                let mut entry = entries.remove(i);
                let result = entry.history.visit(role).then(|| entry.backup.clone());
                entries.push(entry);
                return result;
            }
            if role == Role::Tracer {
                return None;
            }
            if let Some(backup) = made.take() {
                let evicted = (entries.len() == MAX_BACKUPS).then(|| entries.remove(0));
                entries.push(BackupEntry {
                    atlas: Arc::downgrade(atlas),
                    backup,
                    history: History { owed: true },
                });
                let result = entries.last().unwrap().backup.clone();
                drop(entries);
                drop(evicted);
                return Some(result);
            }
            drop(entries);
            // Recheck after allocation in case another recorder won the race.
            made = Some(make_backup(device, desc).map_err(disable).ok()?);
        }
    }
}

fn make_backup(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
) -> windows::core::Result<ID3D12Resource> {
    let made_desc = D3D12_RESOURCE_DESC {
        MipLevels: 1,
        Alignment: 0,
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
        ..*desc
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain committed Texture2D creation in COMMON layout.
    let result = unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &made_desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut made,
        )
    };
    result?;
    let made = made.ok_or_else(windows::core::Error::empty)?;
    crate::hostmem::committed(crate::hostmem::Pool::Sharpen, &heap, &made);
    Ok(made)
}

fn bound_atlas(state: &State, role: Role) -> Option<(Arc<HostTexture>, D3D12_RESOURCE_DESC)> {
    let offset = match role {
        Role::Denoise => 72,
        Role::Tracer => 56,
    };
    let addr = state.compute_table(1)?.checked_add(offset * 4)?;
    let title = match (role, crate::descriptor::view(addr)?) {
        (Role::Denoise, View::Unordered(res, _, _)) | (Role::Tracer, View::Shader(res, _))
            if res != 0 =>
        {
            res
        }
        _ => return None,
    };
    let atlas = crate::resource::host_copy_made(title as This)?;
    // SAFETY: the Arc keeps the resource live.
    let desc = unsafe { atlas.texture.GetDesc() };
    (desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.Format == DXGI_FORMAT_R8_UINT
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
        && desc.MipLevels == 1
        && !atlas.simultaneous()
        && (role != Role::Denoise
            || desc
                .Flags
                .contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)))
    .then_some((atlas, desc))
}

// This branch records barriers immediately. Include earlier cuts and
// unsubmitted transitions over the submitted HostTexture::layout_of(0).
fn layout(list: &HostList, atlas: &Arc<HostTexture>) -> u32 {
    list.layout_of_now(atlas, 0).unwrap_or(LAYOUT_COMMON)
}

pub(crate) fn restore_before_trace(list: &HostList, state: &State, role: Role) {
    if role != Role::Tracer || DISABLED.get().is_some() {
        return;
    }
    let Some(Some(pass)) = UNPACKER.get() else {
        return;
    };
    let Some((atlas, desc)) = bound_atlas(state, role) else {
        return;
    };
    let Some(host) = crate::host::host() else {
        return;
    };
    let Some(backup) = pass.backup(&host.device, &atlas, &desc, role) else {
        return;
    };
    let [dst, back] = around(
        &atlas.texture,
        WHOLE,
        layout(list, &atlas),
        ACCESS_COPY_DEST,
    );
    let [src, common] = around(&backup, WHOLE, LAYOUT_COMMON, ACCESS_COPY_SOURCE);
    record_textures(list.list7(), &[dst, src]);
    // SAFETY: identical single-subresource descriptions, kept through execution.
    unsafe { list.list().CopyResource(&atlas.texture, &backup) };
    record_textures(list.list7(), &[back, common]);
    list.hold(Box::new(backup));
    list.hold(Box::new(atlas));
}

pub(crate) fn unpack_after_denoise(list: &HostList, state: &mut State, role: Role) {
    if role != Role::Denoise
        || DISABLED.get().is_some()
        || !crate::host::enhanced_barriers_supported()
    {
        return;
    }
    let Some((atlas, desc)) = bound_atlas(state, role) else {
        return;
    };
    let Some(host) = crate::host::host() else {
        return;
    };
    let device = &host.device;
    let Some(pass) = UNPACKER.get_or_init(|| Unpacker::new(device).map_err(disable).ok()) else {
        return;
    };
    static BUSY: [AtomicBool; RING_PAIRS as usize] = [const { AtomicBool::new(false) }; RING_PAIRS as usize];
    let Some(backup) = pass.backup(device, &atlas, &desc, role) else {
        return;
    };
    let Some((pair, lease)) = PairLease::claim_any(&pass.next, &BUSY) else {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| tracing::warn!("shadow atlas descriptor pair still in use, skipping unpack"));
        return;
    };
    let slot = pair * 2;
    list.hold(Box::new(lease));
    let sync_shader =
        if list.is_compute() {
            D3D12_BARRIER_SYNC_COMPUTE_SHADING
        } else {
            D3D12_BARRIER_SYNC_ALL_SHADING
        }
        .0 as u32;
    let [src, mut back] = around(
        &atlas.texture,
        WHOLE,
        layout(list, &atlas),
        ACCESS_COPY_SOURCE,
    );
    let [dst, mut common] = around(&backup, WHOLE, LAYOUT_COMMON, ACCESS_COPY_DEST);
    let to_shader = |barrier: &mut Texture, access, layout| {
        let transition = Texture {
            sync: [SYNC_COPY, sync_shader],
            access: [barrier.access[0], access],
            layout: [barrier.layout[0], layout],
            resource: barrier.resource,
            sub: WHOLE,
            flags: 0,
        };
        barrier.sync[0] = sync_shader;
        barrier.access[0] = access;
        barrier.layout[0] = layout;
        transition
    };
    let srv = to_shader(&mut common, ACCESS_SHADER_RESOURCE, LAYOUT_SHADER_RESOURCE);
    let uav = to_shader(&mut back, ACCESS_UNORDERED_ACCESS, LAYOUT_UNORDERED_ACCESS);
    let l = list.list7();
    record_textures(l, &[src, dst]);
    // SAFETY: matching R8 textures in copy layouts.
    unsafe { l.CopyResource(&backup, &atlas.texture) };
    record_textures(l, &[srv, uav]);
    let dims = [desc.Width as u32, desc.Height];
    let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: pass.cpu + ((slot + at) * pass.step) as usize,
    };
    // SAFETY: default views cover exactly one typed mip. The heap, PSO
    // and root live for the process, both resources through completion.
    unsafe {
        device.CreateShaderResourceView(&backup, None, cpu(0));
        device.CreateUnorderedAccessView(&atlas.texture, None::<&ID3D12Resource>, None, cpu(1));
        l.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        l.SetComputeRootSignature(&pass.root);
        l.SetPipelineState(&pass.pipeline);
        l.SetComputeRoot32BitConstants(0, CONSTANTS, dims.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(
            1,
            D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: pass.gpu + u64::from(slot * pass.step),
            },
        );
        l.Dispatch(dims[0].div_ceil(16), dims[1].div_ceil(16), 1);
    }
    record_textures(l, &[common, back]);
    list.hold(Box::new(backup));
    list.hold(Box::new(atlas));
    state.after_foreign(list);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_formula_matches_exact_2_6_inverse() {
        for byte in 0..=255u32 {
            let q = byte & 63;
            let s = q as f32 * (1.0 / 63.0);
            assert_eq!((s * s * 255.0 + 0.5) as u32, (q * q * 255 + 1984) / 3969);
        }
    }

    #[test]
    fn descriptor_pair_waits_for_retirement() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let held = PairLease::claim(&BUSY).unwrap();
        assert!(PairLease::claim(&BUSY).is_none());
        drop(held);
        assert!(PairLease::claim(&BUSY).is_some());
    }

    #[test]
    fn claim_any_skips_busy_slot_and_claims_free_one() {
        static BUSY: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
        let next = AtomicU32::new(0);
        let first = PairLease::claim(&BUSY[0]).unwrap();
        let (idx, second) = PairLease::claim_any(&next, &BUSY).unwrap();
        assert_eq!(idx, 1);
        assert!(PairLease::claim_any(&next, &BUSY).is_none());
        drop(first);
        let (reclaimed, third) = PairLease::claim_any(&next, &BUSY).unwrap();
        assert_eq!(reclaimed, 0);
        drop((second, third));
    }

    #[test]
    fn backup_restore_owed_clears_after_first_tracer_and_resets_on_denoise() {
        let mut h = History::default();
        assert!(!h.visit(Role::Tracer));
        for _ in 0..2 {
            assert!(h.visit(Role::Denoise));
            assert!(!h.visit(Role::Denoise));
            assert!(h.visit(Role::Tracer));
            assert!(!h.visit(Role::Tracer));
        }
    }

    #[test]
    fn unpack_hlsl_compiles_cs_5_1() {
        use windows::core::s;
        assert!(
            !crate::host::compile(UNPACK_HLSL, s!("main"), s!("cs_5_1"))
                .unwrap()
                .is_empty()
        );
    }
}
