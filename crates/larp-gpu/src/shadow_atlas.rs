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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Denoise,
    Tracer,
}

impl Role {
    pub(crate) fn of(hash: &str) -> Option<Self> {
        match hash {
            "b1eb5db361c10621" | "c07823591d4c66c0" => Some(Self::Denoise),
            "96ccb14ef981fd85" | "0e64f14fae060d04" | "002e93a6cc2aa355" | "dbdbf36298727135"
            | "07c93bfb77fecebb" | "eb9a057a81d18c42" | "e6ac855a4cddb16d" => Some(Self::Tracer),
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
        std::mem::replace(&mut self.owed, denoise) || denoise
    }

    fn invalidate(&mut self) {
        self.owed = false;
    }
}

trait AtlasKey {
    fn is_dead(&self) -> bool;
}

impl<T> AtlasKey for Weak<T> {
    fn is_dead(&self) -> bool {
        self.strong_count() == 0
    }
}

#[cfg(test)]
impl AtlasKey for usize {
    fn is_dead(&self) -> bool {
        false
    }
}

struct BackupEntry<K = Weak<HostTexture>, B = ID3D12Resource> {
    atlas: K,
    backup: B,
    history: History,
}

fn prune_dead<K: AtlasKey, B>(entries: &mut Vec<BackupEntry<K, B>>) -> Vec<BackupEntry<K, B>> {
    let mut dead = Vec::new();
    let mut idx = 0;
    while idx < entries.len() {
        if entries[idx].atlas.is_dead() {
            dead.push(entries.remove(idx));
        } else {
            idx += 1;
        }
    }
    dead
}

fn backup_with<K: AtlasKey, B: Clone>(
    backups: &Mutex<Vec<BackupEntry<K, B>>>,
    matches: impl Fn(&K) -> bool,
    make_key: impl FnOnce() -> K,
    role: Role,
    mut make_backup: impl FnMut() -> Option<B>,
) -> Option<B> {
    let mut make_key = Some(make_key);
    let mut made = None;
    loop {
        let mut entries = backups.lock().unwrap_or_else(|e| e.into_inner());
        let dead = prune_dead(&mut entries);
        if let Some(i) = entries.iter().position(|e| matches(&e.atlas)) {
            let mut entry = entries.remove(i);
            let result = entry.history.visit(role).then(|| entry.backup.clone());
            entries.push(entry);
            drop(entries);
            drop(dead);
            return result;
        }
        if role == Role::Tracer {
            drop(entries);
            drop(dead);
            return None;
        }
        if let Some(backup) = made.take() {
            let evicted = (entries.len() >= MAX_BACKUPS).then(|| entries.remove(0));
            entries.push(BackupEntry {
                atlas: (make_key.take().expect("key constructor used once"))(),
                backup,
                history: History { owed: true },
            });
            let result = entries.last().unwrap().backup.clone();
            drop(entries);
            drop(dead);
            drop(evicted);
            return Some(result);
        }
        drop(entries);
        drop(dead);
        // Recheck after allocation in case another recorder won the race.
        made = Some(make_backup()?);
    }
}

fn invalidate_backup<K: AtlasKey, B>(backups: &Mutex<Vec<BackupEntry<K, B>>>, matches: impl Fn(&K) -> bool) {
    let dead = {
        let mut entries = backups.lock().unwrap_or_else(|e| e.into_inner());
        let dead = prune_dead(&mut entries);
        if let Some(entry) = entries.iter_mut().find(|e| matches(&e.atlas)) {
            entry.history.invalidate();
        }
        dead
    };
    drop(dead);
}

fn claim_denoise_backup<K: AtlasKey, B: Clone>(
    next: &AtomicU32,
    busy: &'static [AtomicBool],
    backups: &Mutex<Vec<BackupEntry<K, B>>>,
    matches: impl Fn(&K) -> bool,
    make_key: impl FnOnce() -> K,
    make_backup: impl FnMut() -> Option<B>,
    on_exhausted: impl FnOnce(),
) -> Option<(u32, PairLease, B)> {
    let Some((pair, lease)) = PairLease::claim_any(next, busy) else {
        invalidate_backup(backups, &matches);
        on_exhausted();
        return None;
    };
    let backup = backup_with(backups, matches, make_key, Role::Denoise, make_backup)?;
    Some((pair, lease, backup))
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
            let root: ID3D12RootSignature = crate::root::make_host(device, bytes)?;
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
        backup_with(
            &self.backups,
            |k| k.as_ptr() == Arc::as_ptr(atlas),
            || Arc::downgrade(atlas),
            role,
            || make_backup(device, desc).map_err(disable).ok(),
        )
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
    if !atlas.touch_residency() {
        return None;
    }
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
    let Some((pair, lease, backup)) = claim_denoise_backup(
        &pass.next,
        &BUSY,
        &pass.backups,
        |k| k.as_ptr() == Arc::as_ptr(&atlas),
        || Arc::downgrade(&atlas),
        || make_backup(device, &desc).map_err(disable).ok(),
        || {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| tracing::warn!("shadow atlas descriptor pair still in use, skipping unpack"));
        },
    ) else {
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
            // Consecutive or unpaired denoise passes must still unpack instead
            // of latching `owed = true` and skipping unpack on Frame 2+.
            assert!(h.visit(Role::Denoise));
            assert!(h.visit(Role::Tracer));
            assert!(!h.visit(Role::Tracer));
        }
    }

    #[test]
    fn low_preset_tracers_are_registered_and_transition_history() {
        assert_eq!(Role::of("eb9a057a81d18c42"), Some(Role::Tracer));
        assert_eq!(Role::of("e6ac855a4cddb16d"), Some(Role::Tracer));
        let mut h = History::default();
        assert!(h.visit(Role::Denoise));
        assert!(h.visit(Role::of("eb9a057a81d18c42").unwrap()));
        assert!(!h.visit(Role::of("e6ac855a4cddb16d").unwrap()));
        assert!(h.visit(Role::Denoise));
        assert!(h.visit(Role::Denoise));
        assert!(h.visit(Role::of("e6ac855a4cddb16d").unwrap()));
    }

    #[test]
    fn lease_first_denoise_denoise_tracer_keeps_backup_and_clears_after_trace() {
        static BUSY: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
        let next = AtomicU32::new(0);
        let backups: Mutex<Vec<BackupEntry<usize, u32>>> = Mutex::new(Vec::new());
        let mut allocs = 0u32;

        let (_, lease1, b1) = claim_denoise_backup(
            &next,
            &BUSY,
            &backups,
            |&k| k == 1,
            || 1,
            || {
                allocs += 1;
                Some(100 + allocs)
            },
            || panic!("ring should not be exhausted"),
        )
        .unwrap();
        assert_eq!(b1, 101);
        assert_eq!(allocs, 1);
        drop(lease1);

        // Second consecutive denoise reuses the existing backup and keeps owed = true.
        let (_, lease2, b2) = claim_denoise_backup(
            &next,
            &BUSY,
            &backups,
            |&k| k == 1,
            || 1,
            || {
                allocs += 1;
                Some(100 + allocs)
            },
            || panic!("ring should not be exhausted"),
        )
        .unwrap();
        assert_eq!(b2, 101);
        assert_eq!(allocs, 1);
        drop(lease2);

        // Subsequent tracer restores once, then clears owed.
        assert_eq!(
            backup_with(&backups, |&k| k == 1, || 1, Role::Tracer, || panic!("tracer never allocates")),
            Some(101)
        );
        assert_eq!(
            backup_with(&backups, |&k| k == 1, || 1, Role::Tracer, || panic!("tracer never allocates")),
            None
        );
    }

    #[test]
    fn lease_exhaustion_on_denoise_invalidates_prior_owed_backup() {
        static BUSY: [AtomicBool; 1] = [const { AtomicBool::new(false) }; 1];
        let next = AtomicU32::new(0);
        let backups: Mutex<Vec<BackupEntry<usize, u32>>> = Mutex::new(Vec::new());

        // Frame 1 denoise populates backup with owed = true.
        let (_, lease1, b1) = claim_denoise_backup(
            &next,
            &BUSY,
            &backups,
            |&k| k == 42,
            || 42,
            || Some(777),
            || panic!("first claim must succeed"),
        )
        .unwrap();
        assert_eq!(b1, 777);
        drop(lease1);

        // Exhaust descriptor ring before Frame 2 denoise.
        let held = PairLease::claim(&BUSY[0]).unwrap();
        let mut warned = false;
        let skipped = claim_denoise_backup(
            &next,
            &BUSY,
            &backups,
            |&k| k == 42,
            || 42,
            || panic!("must not allocate when ring is exhausted"),
            || warned = true,
        );
        assert!(skipped.is_none());
        assert!(warned);
        drop(held);

        // Next tracer must NOT restore the stale Frame 1 backup.
        assert_eq!(
            backup_with(&backups, |&k| k == 42, || 42, Role::Tracer, || None),
            None
        );
    }

    #[test]
    fn fresh_atlas_lease_exhaustion_never_creates_owed_entry() {
        static BUSY: [AtomicBool; 1] = [const { AtomicBool::new(false) }; 1];
        let next = AtomicU32::new(0);
        let backups: Mutex<Vec<BackupEntry<usize, u32>>> = Mutex::new(Vec::new());

        let held = PairLease::claim(&BUSY[0]).unwrap();
        let mut alloc_called = false;
        let mut warned = false;
        let skipped = claim_denoise_backup(
            &next,
            &BUSY,
            &backups,
            |&k| k == 99,
            || 99,
            || {
                alloc_called = true;
                Some(555)
            },
            || warned = true,
        );
        assert!(skipped.is_none());
        assert!(warned);
        assert!(!alloc_called, "backup resource must not be allocated when no lease is available");
        assert!(backups.lock().unwrap().is_empty(), "exhausted fresh atlas must not leave an owed entry");
        drop(held);

        assert_eq!(
            backup_with(&backups, |&k| k == 99, || 99, Role::Tracer, || None),
            None
        );
    }

    #[test]
    fn dead_weak_owners_are_pruned_off_lock_without_evicting_live_oldest() {
        struct DropGuard {
            id: u32,
            on_drop: Arc<dyn Fn(u32) + Send + Sync>,
        }
        impl Drop for DropGuard {
            fn drop(&mut self) {
                (self.on_drop)(self.id);
            }
        }
        #[derive(Clone)]
        struct TrackedBackup(Arc<DropGuard>);

        static BACKUPS: OnceLock<Mutex<Vec<BackupEntry<Weak<u8>, TrackedBackup>>>> =
            OnceLock::new();
        let backups = BACKUPS.get_or_init(|| Mutex::new(Vec::new()));
        backups.lock().unwrap().clear();

        let dropped: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
        let make = |id: u32| {
            let dropped = Arc::clone(&dropped);
            TrackedBackup(Arc::new(DropGuard {
                id,
                on_drop: Arc::new(move |dropped_id| {
                    assert!(
                        backups.try_lock().is_ok(),
                        "detached backup {dropped_id} dropped while backups mutex was held"
                    );
                    dropped.lock().unwrap().push(dropped_id);
                }),
            }))
        };

        // Fill table to MAX_BACKUPS (4): oldest two stay live, newest two will die.
        let live0 = Arc::new(0u8);
        let live1 = Arc::new(1u8);
        let dead2 = Arc::new(2u8);
        let dead3 = Arc::new(3u8);
        for (id, atlas) in [(10, &live0), (11, &live1), (12, &dead2), (13, &dead3)] {
            let b = backup_with(
                backups,
                |k| k.as_ptr() == Arc::as_ptr(atlas),
                || Arc::downgrade(atlas),
                Role::Denoise,
                || Some(make(id)),
            )
            .unwrap();
            assert_eq!(b.0.id, id);
        }
        assert_eq!(backups.lock().unwrap().len(), MAX_BACKUPS);

        // Drop the newest two owners so their Weak entries become definitively dead.
        drop(dead2);
        drop(dead3);
        assert!(dropped.lock().unwrap().is_empty());

        // Inserting a new live atlas prunes dead newest entries off-lock and preserves live oldest.
        let live4 = Arc::new(4u8);
        let b4 = backup_with(
            backups,
            |k| k.as_ptr() == Arc::as_ptr(&live4),
            || Arc::downgrade(&live4),
            Role::Denoise,
            || Some(make(14)),
        )
        .unwrap();
        assert_eq!(b4.0.id, 14);
        drop(b4);
        assert_eq!(*dropped.lock().unwrap(), vec![12, 13]);
        assert_eq!(backups.lock().unwrap().len(), 3);

        // Live oldest (`live0`) survived with `owed = true`, restores once, and moves to MRU.
        let restored0 = backup_with(
            backups,
            |k| k.as_ptr() == Arc::as_ptr(&live0),
            || Arc::downgrade(&live0),
            Role::Tracer,
            || panic!("tracer must not allocate"),
        )
        .expect("live oldest backup must be preserved and owed");
        assert_eq!(restored0.0.id, 10);
        drop(restored0);
        assert!(backup_with(
            backups,
            |k| k.as_ptr() == Arc::as_ptr(&live0),
            || Arc::downgrade(&live0),
            Role::Tracer,
            || panic!("tracer must not allocate"),
        )
        .is_none());

        // Fill the remaining free slot (`live5`) and overflow with `live6`:
        // LRU order before overflow is [live1, live4, live0, live5], so `live1` is evicted off-lock.
        let live5 = Arc::new(5u8);
        let _ = backup_with(
            backups,
            |k| k.as_ptr() == Arc::as_ptr(&live5),
            || Arc::downgrade(&live5),
            Role::Denoise,
            || Some(make(15)),
        )
        .unwrap();
        assert_eq!(backups.lock().unwrap().len(), MAX_BACKUPS);

        let live6 = Arc::new(6u8);
        let _ = backup_with(
            backups,
            |k| k.as_ptr() == Arc::as_ptr(&live6),
            || Arc::downgrade(&live6),
            Role::Denoise,
            || Some(make(16)),
        )
        .unwrap();
        assert_eq!(*dropped.lock().unwrap(), vec![12, 13, 11]);
        assert_eq!(backups.lock().unwrap().len(), MAX_BACKUPS);

        // Clean up static table outside lock before test exit.
        let leftover = std::mem::take(&mut *backups.lock().unwrap());
        drop(leftover);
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
