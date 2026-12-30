//! Separate-ECL vectorized compute `HeapScatter` for Intel `heapfeed` batches.
//!
//! Replaces thousands of fragmented `CopyBufferRegion` calls on `copy_queue`
//! with 1–3 vectorized `cs_5_1` dispatches in a standalone `small_list()`
//! `ExecuteCommandLists` on `queues[GRAPHICS]`, while preserving exact
//! gap-canary bytes (`gap > 0` is never bridged), overlap ordering via
//! `copy_runs_core` + enhanced buffer barriers, and fail-closed fallback to
//! `copy_queue`.

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{Interface, s};

/// One 16-byte scatter entry read by the `cs_5_1` kernel via `ByteAddressBuffer::Load4`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScatterEntry {
    pub(crate) src_off: u32,
    pub(crate) dst_off: u32,
    pub(crate) byte_len: u32,
    pub(crate) _pad: u32,
}

const _: () = assert!(std::mem::size_of::<ScatterEntry>() == 16);

/// 2 GiB window size (multiple of 16; `off + len <= 2 GiB < u32::MAX`).
pub(crate) const WIN_SIZE: u64 = 0x8000_0000;
pub(crate) const WIN_MASK: u64 = !(WIN_SIZE - 1);
/// `<= 128 B`: 1 lane per copy (64 copies per workgroup).
pub(crate) const SMALL_MAX: u32 = 128;
/// `> 128 B`: split into `<= 16 KiB` chunks (1 workgroup per chunk).
pub(crate) const BULK_CHUNK: u32 = 16_384;
/// Maximum X-dimension workgroups per D3D12 `Dispatch` call.
pub(crate) const MAX_GROUPS: u32 = 65_535;
/// Minimum queued heapfeed copies before routing to `HeapScatter`.
pub(crate) const MIN_SCATTER_COPIES: usize = 64;
/// Maximum surviving unaligned copies allowed before failing closed to `copy_queue`.
pub(crate) const MAX_UNALIGNED_FALLBACK: usize = 32;
/// Disjoint runs with `<= 4` aligned copies fold directly into `CopyBufferRegion`.
pub(crate) const DIRECT_COPY_RUN_MAX: usize = 4;

const HLSL: &str = r#"
cbuffer Params : register(b0) {
    uint small_base;
    uint small_count;
    uint small_groups;
    uint bulk_base;
    uint bulk_count;
};
ByteAddressBuffer src : register(t0);
ByteAddressBuffer entries : register(t1);
RWByteAddressBuffer dst : register(u0);

[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex) {
    if (gid.x < small_groups) {
        uint i = gid.x * 64u + tid;
        if (i >= small_count) return;
        uint4 e = entries.Load4((small_base + i) * 16u);
        uint s = e.x, d = e.y, len = e.z, o = 0u;
        if (((s | d) & 15u) == 0u) {
            for (; o + 16u <= len; o += 16u) dst.Store4(d + o, src.Load4(s + o));
        }
        for (; o < len; o += 4u) dst.Store(d + o, src.Load(s + o));
    } else {
        uint b = gid.x - small_groups;
        if (b >= bulk_count) return;
        uint4 e = entries.Load4((bulk_base + b) * 16u);
        uint s = e.x, d = e.y, len = e.z;
        if (((s | d) & 15u) == 0u) {
            uint vec_end = len & ~15u;
            for (uint o = tid * 16u; o < vec_end; o += 1024u) dst.Store4(d + o, src.Load4(s + o));
            uint tail = vec_end + tid * 4u;
            if (tail < len) dst.Store(d + tail, src.Load(s + tail));
        } else {
            for (uint o = tid * 4u; o < len; o += 256u) dst.Store(d + o, src.Load(s + o));
        }
    }
}
"#;

/// Compiled root signature (11 DWORDs, zero descriptor heap) and compute PSO.
pub(crate) struct ScatterPipeline {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are immutable and free-threaded.
unsafe impl Send for ScatterPipeline {}
// SAFETY: as above.
unsafe impl Sync for ScatterPipeline {}

impl ScatterPipeline {
    pub(crate) fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let root = crate::host::root_signature_from_params(
            device,
            &[
                crate::host::root_param_constants(0, 5),
                crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
                crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 1),
                crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            ],
        )?;
        let code = crate::host::compile(HLSL, s!("main"), s!("cs_5_1"))?;
        // SAFETY: `root` and `code` stay alive through `CreateComputePipelineState`.
        let pso: ID3D12PipelineState = unsafe {
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })?
        };
        Ok(Self { root, pso })
    }
}

fn pipeline_for(device: &ID3D12Device) -> Option<&'static ScatterPipeline> {
    static PIPELINE: OnceLock<Option<ScatterPipeline>> = OnceLock::new();
    PIPELINE
        .get_or_init(|| match ScatterPipeline::new(device) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = %e, "heap scatter: pipeline creation failed; falling back to copy queue");
                None
            }
        })
        .as_ref()
}

fn scatter_staging_made(arena: bool, bytes: u64) {
    tracing::debug!(
        arena,
        kib = bytes >> 10,
        "heap scatter staging: allocated upload buffer"
    );
}

/// Leaf-locked staging arenas for `ScatterEntry` tables (2 MiB / 512 KiB normal,
/// 1 MiB / 256 KiB on small cards). Never held across `Want::make()`.
static SCATTER_STAGING: Mutex<crate::staging::Staging> = Mutex::new(
    crate::staging::Staging::new_sized(
        "heap scatter staging",
        scatter_staging_made,
        (2 << 20, 512 << 10),
        (1 << 20, 256 << 10),
    ),
);

pub(crate) fn trim_uploads(finished: u64, now: u64) {
    let released = match SCATTER_STAGING.try_lock() {
        Ok(mut staging) => staging.trim(finished, now),
        Err(_) => return,
    };
    if !released.is_empty() {
        tracing::debug!(arenas = released.len(), "heap scatter: released idle upload arenas");
    }
}

pub(crate) fn trim_uploads_aggressive(finished: u64, now: u64) {
    let released = match SCATTER_STAGING.try_lock() {
        Ok(mut staging) => staging.trim_aggressive(finished, now),
        Err(_) => return,
    };
    if !released.is_empty() {
        tracing::debug!(
            arenas = released.len(),
            "heap scatter: released idle upload arenas under commit pressure"
        );
    }
}

fn cut_entries_piece(entries_bytes: u64, number: u64) -> Option<crate::staging::Piece> {
    let mut made: Option<crate::staging::Made> = None;
    loop {
        let res = {
            let mut staging = SCATTER_STAGING.lock().unwrap_or_else(|e| e.into_inner());
            let r = staging.cut_from(entries_bytes, &mut made);
            if let Ok(ref piece) = r {
                staging.taken(piece.arena, number);
            }
            r
        };
        drop(made.take());
        match res {
            Ok(piece) => return Some(piece),
            Err(want) => {
                made = want.make();
                if made.is_none() {
                    return None;
                }
            }
        }
    }
}

/// Pure CPU description of one queued heap copy span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SpanInput {
    pub(crate) src_id: usize,
    pub(crate) offset: u64,
    pub(crate) at: u64,
    pub(crate) len: u64,
}

/// One `(src_id, src_win, dst_win)` dispatch bucket inside a `StepPlan::Scatter`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BucketPlan {
    pub(crate) src_id: usize,
    pub(crate) src_win: u64,
    pub(crate) dst_win: u64,
    pub(crate) small_base: u32,
    pub(crate) small_count: u32,
    pub(crate) bulk_base: u32,
    pub(crate) bulk_count: u32,
}

/// One ordered step inside a standalone `scatter_list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StepPlan {
    Scatter(Vec<BucketPlan>),
    DirectCopy(Vec<usize>),
}

/// Reason why `HeapScatter` planning or preparation failed closed to `copy_queue`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScatterReject {
    /// Span source or destination offset + length overflowed or exceeded buffer bounds.
    OutOfBounds,
    /// Surviving unaligned spans exceeded `MAX_UNALIGNED_FALLBACK` (32).
    Unaligned,
    /// Entry-table index or byte offset overflowed `u32`.
    EntryOverflow,
    /// Compute pipeline creation failed.
    PipelineUnavailable,
    /// Staging upload buffer allocation for the entry table failed.
    StagingAllocFailed,
}

/// Validated, fail-closed execution plan for a heapfeed batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScatterPlan {
    pub(crate) entries: Vec<ScatterEntry>,
    pub(crate) steps: Vec<StepPlan>,
    pub(crate) total_bytes: u64,
    pub(crate) raw_runs: usize,
}

impl ScatterPlan {
    pub(crate) fn needs_pipeline(&self) -> bool {
        self.steps.iter().any(|s| matches!(s, StepPlan::Scatter(_)))
    }
}

/// One `Dispatch` call (strictly `1..=MAX_GROUPS` groups in X).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DispatchBatch {
    pub(crate) small_base: u32,
    pub(crate) small_count: u32,
    pub(crate) small_groups: u32,
    pub(crate) bulk_base: u32,
    pub(crate) bulk_count: u32,
    pub(crate) groups_x: u32,
}

/// Splits a bucket's `(small, bulk)` entry counts into `<= MAX_GROUPS` (`65_535`)
/// `Dispatch` batches, advancing `small_base` by `sg * 64` and `bulk_base` by `take_bulk`.
pub(crate) fn plan_dispatches(
    mut small_base: u32,
    mut small_count: u32,
    mut bulk_base: u32,
    mut bulk_count: u32,
) -> Vec<DispatchBatch> {
    let mut out = Vec::new();
    while small_count > 0 || bulk_count > 0 {
        let total_small_groups = small_count.div_ceil(64);
        let sg = total_small_groups.min(MAX_GROUPS);
        let take_small = if sg == total_small_groups {
            small_count
        } else {
            sg * 64
        };
        let rem_groups = MAX_GROUPS - sg;
        let take_bulk = bulk_count.min(rem_groups);
        let groups_x = sg + take_bulk;
        debug_assert!(groups_x > 0 && groups_x <= MAX_GROUPS);
        out.push(DispatchBatch {
            small_base,
            small_count: take_small,
            small_groups: sg,
            bulk_base,
            bulk_count: take_bulk,
            groups_x,
        });
        small_base += take_small;
        small_count -= take_small;
        bulk_base += take_bulk;
        bulk_count -= take_bulk;
    }
    out
}

/// Splits a 4-byte-aligned span across `WIN_SIZE` (`2 GiB`) boundaries on both
/// `src` and `dst`, then splits any piece `> SMALL_MAX` into `<= BULK_CHUNK`
/// chunks. Calls `push_entry(src_id, src_win, dst_win, entry, is_small)`.
pub(crate) fn split_span_into_entries(
    span: SpanInput,
    mut push_entry: impl FnMut(usize, u64, u64, ScatterEntry, bool),
) {
    debug_assert!(span.len > 0);
    debug_assert!(((span.offset | span.at | span.len) & 3) == 0);
    let mut cur_off = span.offset;
    let mut cur_at = span.at;
    let mut rem = span.len;
    while rem > 0 {
        let step = rem
            .min(WIN_SIZE - (cur_off & (WIN_SIZE - 1)))
            .min(WIN_SIZE - (cur_at & (WIN_SIZE - 1)));
        let src_win = cur_off & WIN_MASK;
        let dst_win = cur_at & WIN_MASK;
        let mut s_off = (cur_off & (WIN_SIZE - 1)) as u32;
        let mut d_off = (cur_at & (WIN_SIZE - 1)) as u32;
        let mut piece_rem = step;
        while piece_rem > 0 {
            let chunk = if piece_rem <= u64::from(SMALL_MAX) {
                piece_rem as u32
            } else {
                piece_rem.min(u64::from(BULK_CHUNK)) as u32
            };
            let is_small = chunk <= SMALL_MAX;
            push_entry(
                span.src_id,
                src_win,
                dst_win,
                ScatterEntry {
                    src_off: s_off,
                    dst_off: d_off,
                    byte_len: chunk,
                    _pad: 0,
                },
                is_small,
            );
            s_off += chunk;
            d_off += chunk;
            piece_rem -= u64::from(chunk);
        }
        cur_off += step;
        cur_at += step;
        rem -= step;
    }
}

/// Validates bounds, skips `len == 0` spans, partitions surviving spans into
/// overlap-free runs via `copy_runs_core`, and produces ordered `StepPlan`s and
/// packed `ScatterEntry` records. Fails closed (`Err(ScatterReject)`) on any
/// OOB span, `> 32` surviving unaligned spans, or entry-table index overflow.
pub(crate) fn build_plan(
    spans: &[SpanInput],
    dst_size: u64,
    src_size_of: impl Fn(usize) -> u64,
) -> Result<ScatterPlan, ScatterReject> {
    struct TempBucket {
        src_id: usize,
        src_win: u64,
        dst_win: u64,
        small: Vec<ScatterEntry>,
        bulk: Vec<ScatterEntry>,
    }

    #[derive(Default)]
    struct BuildPlanScratch {
        active: Vec<usize>,
        run_aligned: Vec<usize>,
        run_unaligned: Vec<usize>,
        buckets: Vec<TempBucket>,
        bucket_used: usize,
    }

    impl BuildPlanScratch {
        fn reset_for_call(&mut self) {
            self.active.clear();
            self.run_aligned.clear();
            self.run_unaligned.clear();
            self.bucket_used = 0;
        }

        fn trim_outliers(&mut self) {
            const MAX_RETAIN_IDX: usize = 32_768;
            const MAX_RETAIN_ENTRIES: usize = 16_384;
            if self.active.capacity() > MAX_RETAIN_IDX {
                self.active = Vec::new();
            }
            if self.run_aligned.capacity() > MAX_RETAIN_IDX {
                self.run_aligned = Vec::new();
            }
            if self.run_unaligned.capacity() > MAX_RETAIN_IDX {
                self.run_unaligned = Vec::new();
            }
            if self.buckets.len() > 8 {
                self.buckets.truncate(8);
            }
            for b in &mut self.buckets {
                b.small.clear();
                b.bulk.clear();
                if b.small.capacity() > MAX_RETAIN_ENTRIES {
                    b.small = Vec::new();
                }
                if b.bulk.capacity() > MAX_RETAIN_ENTRIES {
                    b.bulk = Vec::new();
                }
            }
        }
    }

    thread_local! {
        static SCRATCH: std::cell::RefCell<BuildPlanScratch> =
            std::cell::RefCell::new(BuildPlanScratch::default());
    }

    SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.reset_for_call();
        scratch.active.reserve(spans.len());
        for (i, q) in spans.iter().enumerate() {
            let src_size = src_size_of(q.src_id);
            if q.at.checked_add(q.len).is_none_or(|end| end > dst_size) {
                scratch.trim_outliers();
                return Err(ScatterReject::OutOfBounds);
            }
            if q.offset.checked_add(q.len).is_none_or(|end| end > src_size) {
                scratch.trim_outliers();
                return Err(ScatterReject::OutOfBounds);
            }
            // Mandatory polish #2: skip zero-length spans before partitioning.
            if q.len > 0 {
                scratch.active.push(i);
            }
        }
        if scratch.active.is_empty() {
            scratch.trim_outliers();
            return Ok(ScatterPlan {
                entries: Vec::new(),
                steps: Vec::new(),
                total_bytes: 0,
                raw_runs: 0,
            });
        }
        // Single-span fast path: skip copy_runs_core + bucket planning completely.
        if scratch.active.len() == 1 {
            let idx = scratch.active[0];
            let q = spans[idx];
            scratch.trim_outliers();
            return Ok(ScatterPlan {
                entries: Vec::new(),
                steps: vec![StepPlan::DirectCopy(vec![idx])],
                total_bytes: q.len,
                raw_runs: 1,
            });
        }

        let raw_runs = crate::host::copy_runs_core(scratch.active.len(), |k| {
            let q = &spans[scratch.active[k]];
            (0usize, q.at, q.len)
        });
        let raw_runs_count = raw_runs.len();

        // Zero-alloc pre-scan: verify surviving unaligned count and accumulate bytes
        // + entry capacity estimate before allocating plan vectors.
        let mut total_unaligned = 0usize;
        let mut total_bytes = 0u64;
        let mut est_scatter_spans = 0usize;
        for run in &raw_runs {
            let mut aligned_in_run = 0usize;
            for &k in run {
                let q = &spans[scratch.active[k]];
                total_bytes = total_bytes.saturating_add(q.len);
                if ((q.at | q.offset | q.len) & 3) == 0 {
                    aligned_in_run += 1;
                } else {
                    total_unaligned += 1;
                    if total_unaligned > MAX_UNALIGNED_FALLBACK {
                        scratch.trim_outliers();
                        return Err(ScatterReject::Unaligned);
                    }
                }
            }
            if aligned_in_run > DIRECT_COPY_RUN_MAX {
                est_scatter_spans += aligned_in_run;
            }
        }

        let mut entries: Vec<ScatterEntry> = Vec::with_capacity(est_scatter_spans);
        let mut steps: Vec<StepPlan> = Vec::with_capacity(raw_runs_count);

        let BuildPlanScratch {
            active,
            run_aligned,
            run_unaligned,
            buckets: scratch_buckets,
            bucket_used,
        } = &mut *scratch;

        for run in raw_runs {
            run_aligned.clear();
            run_unaligned.clear();
            for k in run {
                let orig_idx = active[k];
                let q = &spans[orig_idx];
                if ((q.at | q.offset | q.len) & 3) == 0 {
                    run_aligned.push(orig_idx);
                } else {
                    run_unaligned.push(orig_idx);
                }
            }

            if run_aligned.len() <= DIRECT_COPY_RUN_MAX {
                let combined_len = run_aligned.len() + run_unaligned.len();
                if combined_len > 0 {
                    let mut combined = Vec::with_capacity(combined_len);
                    combined.extend_from_slice(run_aligned);
                    combined.extend_from_slice(run_unaligned);
                    steps.push(StepPlan::DirectCopy(combined));
                }
                continue;
            }

            *bucket_used = 0;
            for &orig_idx in run_aligned.iter() {
                let q = spans[orig_idx];
                split_span_into_entries(q, |src_id, src_win, dst_win, entry, is_small| {
                    // Usually 1-3 distinct (src_id, src_win, dst_win) buckets; linear scan beats SipHash.
                    let idx = if let Some(pos) = scratch_buckets[..*bucket_used].iter().position(|b| {
                        b.src_id == src_id && b.src_win == src_win && b.dst_win == dst_win
                    }) {
                        pos
                    } else {
                        let next = *bucket_used;
                        if next < scratch_buckets.len() {
                            let b = &mut scratch_buckets[next];
                            b.src_id = src_id;
                            b.src_win = src_win;
                            b.dst_win = dst_win;
                            b.small.clear();
                            b.bulk.clear();
                        } else {
                            scratch_buckets.push(TempBucket {
                                src_id,
                                src_win,
                                dst_win,
                                small: Vec::new(),
                                bulk: Vec::new(),
                            });
                        }
                        *bucket_used = next + 1;
                        next
                    };
                    if is_small {
                        scratch_buckets[idx].small.push(entry);
                    } else {
                        scratch_buckets[idx].bulk.push(entry);
                    }
                });
            }

            let mut buckets: Vec<BucketPlan> = Vec::with_capacity(*bucket_used);
            for tb in &scratch_buckets[..*bucket_used] {
                let small_base = match u32::try_from(entries.len()) {
                    Ok(v) => v,
                    Err(_) => {
                        scratch.trim_outliers();
                        return Err(ScatterReject::EntryOverflow);
                    }
                };
                let small_count = match u32::try_from(tb.small.len()) {
                    Ok(v) => v,
                    Err(_) => {
                        scratch.trim_outliers();
                        return Err(ScatterReject::EntryOverflow);
                    }
                };
                entries.extend_from_slice(&tb.small);
                let bulk_base = match u32::try_from(entries.len()) {
                    Ok(v) => v,
                    Err(_) => {
                        scratch.trim_outliers();
                        return Err(ScatterReject::EntryOverflow);
                    }
                };
                let bulk_count = match u32::try_from(tb.bulk.len()) {
                    Ok(v) => v,
                    Err(_) => {
                        scratch.trim_outliers();
                        return Err(ScatterReject::EntryOverflow);
                    }
                };
                entries.extend_from_slice(&tb.bulk);
                // Ensure byte offset `(entries.len()) * 16` stays inside u32 for HLSL `Load4`.
                if entries.len() > (u32::MAX as usize) / std::mem::size_of::<ScatterEntry>() {
                    scratch.trim_outliers();
                    return Err(ScatterReject::EntryOverflow);
                }
                buckets.push(BucketPlan {
                    src_id: tb.src_id,
                    src_win: tb.src_win,
                    dst_win: tb.dst_win,
                    small_base,
                    small_count,
                    bulk_base,
                    bulk_count,
                });
            }
            if !buckets.is_empty() {
                steps.push(StepPlan::Scatter(buckets));
            }
            if !run_unaligned.is_empty() {
                steps.push(StepPlan::DirectCopy(run_unaligned.clone()));
            }
        }

        scratch.trim_outliers();
        Ok(ScatterPlan {
            entries,
            steps,
            total_bytes,
            raw_runs: raw_runs_count,
        })
    })
}

/// Returns the `(Sync, Access)` enhanced-barrier state for a `StepPlan`.
#[inline]
fn step_barrier_state(step: &StepPlan) -> (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS) {
    match step {
        StepPlan::Scatter(_) => (
            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        ),
        StepPlan::DirectCopy(_) => (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST),
    }
}

/// Emission counters returned by [`record_scatter_list`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScatterStats {
    pub(crate) dispatches: u64,
    pub(crate) direct_copies: u64,
    pub(crate) bytes: u64,
}

impl ScatterStats {
    pub(crate) fn emitted_calls(&self) -> u64 {
        self.dispatches + self.direct_copies
    }
}

/// Records all steps and inter-step enhanced buffer barriers into an open
/// standalone `ID3D12GraphicsCommandList7`.
///
/// Pre-step 0 and post-final barriers are intentionally omitted because the
/// standalone `ExecuteCommandLists` boundary enforces full pipeline sync, L2
/// flush, `COMMON` entry, and placed-resource aliasing coherence.
pub(crate) fn record_scatter_list(
    list: &ID3D12GraphicsCommandList7,
    pipeline: Option<&ScatterPipeline>,
    dst_buf: &ID3D12Resource,
    entries_va: u64,
    plan: &ScatterPlan,
    spans: &[SpanInput],
    src_buffers: &[&ID3D12Resource],
) -> ScatterStats {
    // SAFETY: `dst_buf` is a live buffer resource.
    let dst_va = unsafe { dst_buf.GetGPUVirtualAddress() };
    let mut pipeline_bound = false;
    let mut bound_src_va = u64::MAX;
    let mut bound_dst_va = u64::MAX;
    let mut stats = ScatterStats {
        dispatches: 0,
        direct_copies: 0,
        bytes: plan.total_bytes,
    };

    for (s_idx, step) in plan.steps.iter().enumerate() {
        if s_idx > 0 {
            let (sync_before, access_before) = step_barrier_state(&plan.steps[s_idx - 1]);
            let (sync_after, access_after) = step_barrier_state(step);
            let mut barrier = D3D12_BUFFER_BARRIER {
                SyncBefore: sync_before,
                SyncAfter: sync_after,
                AccessBefore: access_before,
                AccessAfter: access_after,
                pResource: std::mem::ManuallyDrop::new(Some(dst_buf.clone())),
                Offset: 0,
                Size: u64::MAX,
            };
            let group = D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: &barrier,
                },
            };
            // SAFETY: `list` is open and `barrier` stays alive through `Barrier`.
            unsafe {
                list.Barrier(&[group]);
                std::mem::ManuallyDrop::drop(&mut barrier.pResource);
            }
        }

        match step {
            StepPlan::Scatter(buckets) => {
                if !pipeline_bound {
                    let pipe = pipeline.expect("ScatterPipeline required for StepPlan::Scatter");
                    // SAFETY: `list` is open; root signature, PSO, and entries VA stay alive
                    // until the submission completes.
                    unsafe {
                        list.SetComputeRootSignature(&pipe.root);
                        list.SetPipelineState(&pipe.pso);
                        list.SetComputeRootShaderResourceView(2, entries_va);
                    }
                    pipeline_bound = true;
                }
                for bucket in buckets {
                    let src_buf = src_buffers[bucket.src_id];
                    // SAFETY: `src_buf` is a live upload buffer kept alive until submission finishes.
                    let src_va = unsafe { src_buf.GetGPUVirtualAddress() } + bucket.src_win;
                    let target_va = dst_va + bucket.dst_win;
                    // SAFETY: `list` is open and compute root signature is bound.
                    unsafe {
                        if src_va != bound_src_va {
                            list.SetComputeRootShaderResourceView(1, src_va);
                            bound_src_va = src_va;
                        }
                        if target_va != bound_dst_va {
                            list.SetComputeRootUnorderedAccessView(3, target_va);
                            bound_dst_va = target_va;
                        }
                        for batch in plan_dispatches(
                            bucket.small_base,
                            bucket.small_count,
                            bucket.bulk_base,
                            bucket.bulk_count,
                        ) {
                            let constants = [
                                batch.small_base,
                                batch.small_count,
                                batch.small_groups,
                                batch.bulk_base,
                                batch.bulk_count,
                            ];
                            list.SetComputeRoot32BitConstants(0, 5, constants.as_ptr().cast(), 0);
                            list.Dispatch(batch.groups_x, 1, 1);
                            stats.dispatches += 1;
                        }
                    }
                }
            }
            StepPlan::DirectCopy(indices) => {
                for &orig_idx in indices {
                    let q = spans[orig_idx];
                    let src_buf = src_buffers[q.src_id];
                    // SAFETY: `list` is open and bounds were validated by `build_plan`.
                    unsafe {
                        list.CopyBufferRegion(dst_buf, q.at, src_buf, q.offset, q.len);
                    }
                    stats.direct_copies += 1;
                }
            }
        }
    }

    stats
}

/// Prepared, validated host scatter batch ready to record onto `small_list()`.
/// Created before any GPU queue wait/signal mutation so failures fall back
/// losslessly to `copy_queue`.
pub(crate) struct PreparedScatter<'a> {
    pub(crate) plan: ScatterPlan,
    pub(crate) spans: Vec<SpanInput>,
    pub(crate) src_buffers: Vec<&'a ID3D12Resource>,
    pub(crate) pipeline: Option<&'static ScatterPipeline>,
    pub(crate) entries_piece: Option<crate::staging::Piece>,
    pub(crate) entries_bytes: u64,
}

impl<'a> PreparedScatter<'a> {
    /// Extracts any standalone (`arena.is_none()`) entries upload buffer for
    /// retirement via `retire_release` so it is never freed while in flight.
    pub(crate) fn take_standalone_entries(&mut self) -> Option<(ID3D12Resource, u64)> {
        let piece = self.entries_piece.take()?;
        if piece.arena.is_none() {
            Some((piece.buffer, self.entries_bytes))
        } else {
            None
        }
    }

    pub(crate) fn entries_va(&self) -> u64 {
        self.entries_piece.as_ref().map_or(0, |piece| {
            // SAFETY: `piece.buffer` is a live upload buffer.
            let base = unsafe { piece.buffer.GetGPUVirtualAddress() };
            base + piece.offset
        })
    }
}

/// Validates a queued `heapfeed` batch, builds its `ScatterPlan`, compiles/fetches
/// the `ScatterPipeline` if needed, and stages the `ScatterEntry` table into
/// `SCATTER_STAGING`. Returns `Err(ScatterReject)` before any GPU queue mutation
/// on any validation or allocation failure so the caller can fall back to `copy_queue`.
pub(crate) fn prepare<'a>(
    device: &ID3D12Device,
    dst_buf: &'a ID3D12Resource,
    taken: &'a crate::heapfeed::TakenFeed,
    number: u64,
) -> Result<PreparedScatter<'a>, ScatterReject> {
    // SAFETY: live D3D12 buffer resource.
    let dst_size = unsafe { dst_buf.GetDesc() }.Width;

    // Deduplicate source buffers by raw COM pointer and cache `GetDesc().Width`.
    let mut ptr_to_id: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::with_capacity(8);
    let mut src_buffers: Vec<&'a ID3D12Resource> = Vec::with_capacity(8);
    let mut src_sizes: Vec<u64> = Vec::with_capacity(8);
    let mut spans: Vec<SpanInput> = Vec::with_capacity(taken.queued.len());

    for q in &taken.queued {
        let src = taken.source(q);
        let raw = src.as_raw() as usize;
        let src_id = if let Some(&id) = ptr_to_id.get(&raw) {
            id
        } else {
            let id = src_buffers.len();
            ptr_to_id.insert(raw, id);
            src_buffers.push(src);
            // SAFETY: live upload buffer resource.
            let width = unsafe { src.GetDesc() }.Width;
            src_sizes.push(width);
            id
        };
        spans.push(SpanInput {
            src_id,
            offset: q.offset,
            at: q.at,
            len: q.len,
        });
    }

    let plan = build_plan(&spans, dst_size, |id| src_sizes[id])?;
    let pipeline = if plan.needs_pipeline() {
        Some(pipeline_for(device).ok_or(ScatterReject::PipelineUnavailable)?)
    } else {
        None
    };

    let entries_bytes = (plan.entries.len() * std::mem::size_of::<ScatterEntry>()) as u64;
    let entries_piece = if entries_bytes > 0 {
        let piece = cut_entries_piece(entries_bytes, number).ok_or(ScatterReject::StagingAllocFailed)?;
        // SAFETY: `piece.data` points to `>= entries_bytes` writable upload bytes
        // mapped for exclusive use by this cut; `ScatterEntry` is `#[repr(C)]` POD.
        unsafe {
            std::ptr::copy_nonoverlapping(
                plan.entries.as_ptr().cast::<u8>(),
                piece.data,
                entries_bytes as usize,
            );
        }
        Some(piece)
    } else {
        None
    };

    Ok(PreparedScatter {
        plan,
        spans,
        src_buffers,
        pipeline,
        entries_piece,
        entries_bytes,
    })
}

/// Pure helper mirroring [`PreparedScatter::take_standalone_entries`] retirement
/// decision for CPU unit tests.
#[cfg(test)]
pub(crate) fn standalone_retirement_bytes(arena: Option<usize>, bytes: u64) -> Option<u64> {
    arena.is_none().then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(src_id: usize, offset: u64, at: u64, len: u64) -> SpanInput {
        SpanInput { src_id, offset, at, len }
    }

    #[test]
    fn hlsl_compiles_with_sv_group_index_for_cs_5_1() {
        assert!(HLSL.contains("SV_GroupIndex"), "HLSL must use SV_GroupIndex");
        assert!(!HLSL.contains("SV_GroupThreadID"), "HLSL must not use SV_GroupThreadID");
        let code = crate::host::compile(HLSL, s!("main"), s!("cs_5_1"))
            .expect("HeapScatter cs_5_1 HLSL must compile via D3DCompile");
        assert!(!code.is_empty());
    }

    #[test]
    fn zero_length_spans_are_skipped_before_partitioning() {
        let mut spans = vec![
            span(0, 0, 0, 0),
            span(0, 64, 64, 0),
        ];
        // All-zero input yields empty plan, zero raw runs, and zero entries.
        let empty = build_plan(&spans, 4096, |_| 4096).expect("all-zero valid");
        assert!(empty.steps.is_empty());
        assert!(empty.entries.is_empty());
        assert_eq!(empty.total_bytes, 0);
        assert_eq!(empty.raw_runs, 0);
        assert!(!empty.needs_pipeline());

        // Empty slice also yields Ok with zero raw runs.
        let none = build_plan(&[], 4096, |_| 4096).expect("empty valid");
        assert!(none.steps.is_empty());
        assert_eq!(none.raw_runs, 0);

        // Mix 6 aligned non-zero spans with zero-length spans: zero-length spans never enter entries.
        for i in 0..6u64 {
            spans.push(span(0, i * 64, i * 64, 32));
            spans.push(span(0, i * 64 + 32, i * 64 + 32, 0));
        }
        let plan = build_plan(&spans, 4096, |_| 4096).expect("mixed valid");
        assert_eq!(plan.entries.len(), 6);
        assert_eq!(plan.raw_runs, 1);
        assert!(plan.entries.iter().all(|e| e.byte_len == 32));
        assert_eq!(plan.total_bytes, 6 * 32);
    }

    #[test]
    fn step_partitioning_covers_all_four_overlap_pairs_and_small_run_fold() {
        // <= 4 aligned copies in a disjoint run fold into a single DirectCopy step.
        let small_run = vec![
            span(0, 0, 0, 16),
            span(0, 32, 32, 16),
            span(0, 64, 64, 16),
            span(0, 96, 96, 16),
        ];
        let folded = build_plan(&small_run, 4096, |_| 4096).expect("small run folds");
        assert_eq!(folded.steps.len(), 1);
        assert!(matches!(folded.steps[0], StepPlan::DirectCopy(ref v) if v.len() == 4));
        assert!(folded.entries.is_empty());
        assert!(!folded.needs_pipeline());

        // Build 5 overlapping runs so all 4 adjacent step transitions appear:
        // Run 0: 6 aligned spans -> Scatter
        // Run 1: 6 aligned spans partially overlapping Run 0 -> Scatter (Scatter -> Scatter)
        // Run 2: 2 spans partially overlapping Run 1 -> DirectCopy (Scatter -> DirectCopy)
        // Run 3: 2 spans partially overlapping Run 2 -> DirectCopy (DirectCopy -> DirectCopy)
        // Run 4: 6 aligned spans partially overlapping Run 3 -> Scatter (DirectCopy -> Scatter)
        let mut spans = Vec::new();
        // Run 0: [0..64), [128..192), ..., [640..704)
        for i in 0..6u64 {
            spans.push(span(0, i * 128, i * 128, 64));
        }
        // Run 1: partial overlap [32..96), [160..224), ...
        for i in 0..6u64 {
            spans.push(span(0, 1024 + i * 128, i * 128 + 32, 64));
        }
        // Run 2: 2 spans partially overlapping Run 1 ([64..112), [192..240))
        spans.push(span(0, 2048, 64, 48));
        spans.push(span(0, 2112, 192, 48));
        // Run 3: 2 spans partially overlapping Run 2 ([80..120), [208..248))
        spans.push(span(0, 2240, 80, 40));
        spans.push(span(0, 2304, 208, 40));
        // Run 4: 6 aligned spans partially overlapping Run 3
        spans.push(span(0, 3072, 100, 28));
        spans.push(span(0, 3136, 228, 28));
        for i in 2..6u64 {
            spans.push(span(0, 3072 + i * 64, 1024 + i * 64, 32));
        }

        let plan = build_plan(&spans, 8192, |_| 8192).expect("5-run plan");
        let kinds: Vec<&str> = plan
            .steps
            .iter()
            .map(|s| match s {
                StepPlan::Scatter(_) => "Scatter",
                StepPlan::DirectCopy(_) => "DirectCopy",
            })
            .collect();
        assert_eq!(kinds, vec!["Scatter", "Scatter", "DirectCopy", "DirectCopy", "Scatter"]);

        // Single disjoint run with 5 aligned + 2 unaligned -> Scatter then DirectCopy.
        let mut mixed = Vec::new();
        for i in 0..5u64 {
            mixed.push(span(0, i * 64, i * 64, 32));
        }
        mixed.push(span(0, 501, 501, 3));
        mixed.push(span(0, 603, 603, 5));
        let mixed_plan = build_plan(&mixed, 4096, |_| 4096).expect("mixed run");
        assert_eq!(mixed_plan.steps.len(), 2);
        assert!(matches!(mixed_plan.steps[0], StepPlan::Scatter(_)));
        assert!(matches!(mixed_plan.steps[1], StepPlan::DirectCopy(ref v) if v.len() == 2));
    }

    #[test]
    fn unaligned_threshold_exceeding_32_fails_closed() {
        let make = |n: usize| -> Vec<SpanInput> {
            (0..n)
                .map(|i| span(0, (i as u64) * 16 + 1, (i as u64) * 16 + 1, 3))
                .collect()
        };
        let ok = build_plan(&make(32), 4096, |_| 4096).expect("32 unaligned passes");
        assert_eq!(ok.raw_runs, 1);
        assert_eq!(
            build_plan(&make(33), 4096, |_| 4096),
            Err(ScatterReject::Unaligned)
        );
    }

    #[test]
    fn oob_and_overflow_spans_fail_closed() {
        // dst OOB
        assert_eq!(
            build_plan(&[span(0, 0, 4092, 8)], 4096, |_| 4096),
            Err(ScatterReject::OutOfBounds)
        );
        // src OOB
        assert_eq!(
            build_plan(&[span(0, 4092, 0, 8)], 4096, |_| 4096),
            Err(ScatterReject::OutOfBounds)
        );
        // u64 overflow in at + len
        assert_eq!(
            build_plan(&[span(0, 0, u64::MAX - 4, 8)], u64::MAX, |_| u64::MAX),
            Err(ScatterReject::OutOfBounds)
        );
        // u64 overflow in offset + len
        assert_eq!(
            build_plan(&[span(0, u64::MAX - 4, 0, 8)], u64::MAX, |_| u64::MAX),
            Err(ScatterReject::OutOfBounds)
        );
        // Exact boundary passes
        assert!(build_plan(&[span(0, 4088, 4088, 8)], 4096, |_| 4096).is_ok());
    }

    #[test]
    fn two_gib_window_split_handles_staggered_non_16b_aligned_boundaries() {
        // Staggered 4B-aligned (non-16B-aligned) crossings of 2 GiB on both src and dst.
        let s = span(0, WIN_SIZE - 4, WIN_SIZE - 28, 64);
        let mut pieces = Vec::new();
        split_span_into_entries(s, |src_id, src_win, dst_win, entry, is_small| {
            pieces.push((src_id, src_win, dst_win, entry, is_small));
        });
        assert_eq!(
            pieces,
            vec![
                (
                    0,
                    0,
                    0,
                    ScatterEntry { src_off: (WIN_SIZE - 4) as u32, dst_off: (WIN_SIZE - 28) as u32, byte_len: 4, _pad: 0 },
                    true,
                ),
                (
                    0,
                    WIN_SIZE,
                    0,
                    ScatterEntry { src_off: 0, dst_off: (WIN_SIZE - 24) as u32, byte_len: 24, _pad: 0 },
                    true,
                ),
                (
                    0,
                    WIN_SIZE,
                    WIN_SIZE,
                    ScatterEntry { src_off: 24, dst_off: 0, byte_len: 36, _pad: 0 },
                    true,
                ),
            ]
        );

        // Large (> BULK_CHUNK) span crossing 2 GiB splits cleanly into bulk chunks + small tail.
        let big = span(1, WIN_SIZE - 20_000, 4096, 40_000);
        let mut big_pieces = Vec::new();
        split_span_into_entries(big, |_, sw, dw, e, is_small| {
            big_pieces.push((sw, dw, e.src_off, e.dst_off, e.byte_len, is_small));
        });
        let total: u64 = big_pieces.iter().map(|p| u64::from(p.4)).sum();
        assert_eq!(total, 40_000);
        for &(sw, dw, so, doff, len, is_small) in &big_pieces {
            assert!(u64::from(so) + u64::from(len) <= WIN_SIZE);
            assert!(u64::from(doff) + u64::from(len) <= WIN_SIZE);
            assert!(len <= BULK_CHUNK);
            assert_eq!(is_small, len <= SMALL_MAX);
            assert_eq!(sw & (WIN_SIZE - 1), 0);
            assert_eq!(dw & (WIN_SIZE - 1), 0);
        }
    }

    #[test]
    fn group_batching_splits_above_65535_groups_and_advances_bases() {
        // Case 1: small groups exceed MAX_GROUPS + trailing bulk.
        let batches = plan_dispatches(10, MAX_GROUPS * 64 + 100, 5_000_000, 10);
        assert_eq!(batches.len(), 2);
        assert_eq!(
            batches[0],
            DispatchBatch {
                small_base: 10,
                small_count: MAX_GROUPS * 64,
                small_groups: MAX_GROUPS,
                bulk_base: 5_000_000,
                bulk_count: 0,
                groups_x: MAX_GROUPS,
            }
        );
        assert_eq!(
            batches[1],
            DispatchBatch {
                small_base: 10 + MAX_GROUPS * 64,
                small_count: 100,
                small_groups: 2,
                bulk_base: 5_000_000,
                bulk_count: 10,
                groups_x: 12,
            }
        );

        // Case 2: combined small + bulk exceeds MAX_GROUPS.
        let batches = plan_dispatches(0, 60_000 * 64, 4_000_000, 10_000);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].groups_x, MAX_GROUPS);
        assert_eq!(batches[0].small_groups, 60_000);
        assert_eq!(batches[0].bulk_count, 5_535);
        assert_eq!(batches[1].groups_x, 4_465);
        assert_eq!(batches[1].small_groups, 0);
        assert_eq!(batches[1].bulk_base, 4_005_535);
        assert_eq!(batches[1].bulk_count, 4_465);

        // Case 3: bulk only > MAX_GROUPS.
        let batches = plan_dispatches(0, 0, 100, 70_000);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].groups_x, MAX_GROUPS);
        assert_eq!(batches[1].bulk_base, 100 + MAX_GROUPS);
        assert_eq!(batches[1].bulk_count, 4_465);
    }

    #[test]
    fn standalone_entries_and_queued_buffers_retire_when_arena_is_none() {
        assert_eq!(standalone_retirement_bytes(None, 768 << 10), Some(768 << 10));
        assert_eq!(standalone_retirement_bytes(Some(0), 64 << 10), None);
        assert_eq!(standalone_retirement_bytes(Some(3), 16), None);
    }

    // -------------------------------------------------------------------------
    // WARP D3D12 Debug Layer + GPU-Based Validation (GBV) Hardware-Contract Tests
    // -------------------------------------------------------------------------

    static WARP_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct WarpCtx {
        device: ID3D12Device,
        info_queue: Option<ID3D12InfoQueue>,
        direct_queue: ID3D12CommandQueue,
        direct_fence: ID3D12Fence,
        direct_val: u64,
        event: windows::Win32::Foundation::HANDLE,
    }

    impl Drop for WarpCtx {
        fn drop(&mut self) {
            // SAFETY: owned Win32 event handle created in `WarpCtx::new`.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.event);
            }
        }
    }

    impl WarpCtx {
        fn new() -> Option<Self> {
            use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
            use windows::Win32::System::Threading::CreateEventW;

            // SAFETY: standard D3D12 debug + DXGI WARP initialization.
            unsafe {
                let mut debug: Option<ID3D12Debug> = None;
                if D3D12GetDebugInterface(&mut debug).is_ok()
                    && let Some(debug) = debug
                {
                    debug.EnableDebugLayer();
                    if let Ok(debug1) = debug.cast::<ID3D12Debug1>() {
                        debug1.SetEnableGPUBasedValidation(true);
                    }
                }
                let adapter: IDXGIAdapter =
                    CreateDXGIFactory1::<IDXGIFactory4>().ok()?.EnumWarpAdapter().ok()?;
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
                let device = device?;

                let mut eb = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
                device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS12,
                        (&raw mut eb).cast(),
                        std::mem::size_of_val(&eb) as u32,
                    )
                    .ok()?;
                if !eb.EnhancedBarriersSupported.as_bool() {
                    eprintln!("WARP EnhancedBarriersSupported == false: skipped");
                    return None;
                }

                let info_queue = device.cast::<ID3D12InfoQueue>().ok();
                if let Some(ref iq) = info_queue {
                    iq.ClearStoredMessages();
                }

                let direct_queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                        ..Default::default()
                    })
                    .ok()?;
                let direct_fence: ID3D12Fence =
                    device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                let event = CreateEventW(None, false, false, None).ok()?;
                Some(Self {
                    device,
                    info_queue,
                    direct_queue,
                    direct_fence,
                    direct_val: 0,
                    event,
                })
            }
        }

        fn make_buffer(
            &self,
            heap_type: D3D12_HEAP_TYPE,
            size: u64,
            flags: D3D12_RESOURCE_FLAGS,
            initial_state: D3D12_RESOURCE_STATES,
        ) -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: heap_type,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: valid D3D12 committed buffer creation.
            unsafe {
                self.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        initial_state,
                        None,
                        &mut res,
                    )
                    .expect("CreateCommittedResource");
            }
            res.expect("buffer")
        }

        fn upload_bytes(&self, buf: &ID3D12Resource, data: &[u8]) {
            // SAFETY: `buf` is a host-visible UPLOAD buffer of at least `data.len()` bytes.
            unsafe {
                let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                buf.Map(0, None, Some(&mut ptr)).expect("Map upload");
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
                buf.Unmap(0, None);
            }
        }

        fn readback_bytes(&self, buf: &ID3D12Resource, len: usize) -> Vec<u8> {
            let mut out = vec![0u8; len];
            // SAFETY: `buf` is a host-visible READBACK buffer of at least `len` bytes.
            unsafe {
                let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                buf.Map(0, None, Some(&mut ptr)).expect("Map readback");
                std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), len);
                buf.Unmap(0, None);
            }
            out
        }

        fn wait_fence(&self, fence: &ID3D12Fence, value: u64) {
            // SAFETY: live fence and Win32 event handle.
            unsafe {
                if fence.GetCompletedValue() < value {
                    fence.SetEventOnCompletion(value, self.event).expect("SetEventOnCompletion");
                    windows::Win32::System::Threading::WaitForSingleObject(
                        self.event,
                        windows::Win32::System::Threading::INFINITE,
                    );
                }
            }
        }

        fn submit_direct(&mut self, list: &ID3D12GraphicsCommandList7) -> u64 {
            self.direct_val += 1;
            let v = self.direct_val;
            // SAFETY: closed list on direct queue.
            unsafe {
                self.direct_queue
                    .ExecuteCommandLists(&[Some(list.cast().expect("cast list"))]);
                self.direct_queue.Signal(&self.direct_fence, v).expect("Signal direct");
            }
            v
        }

        fn copy_to_default(&mut self, dst: &ID3D12Resource, init_bytes: &[u8]) {
            let up = self.make_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                init_bytes.len() as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            self.upload_bytes(&up, init_bytes);
            // SAFETY: valid allocator and command list on direct queue.
            unsafe {
                let alloc: ID3D12CommandAllocator = self
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .expect("alloc");
                let list: ID3D12GraphicsCommandList7 = self
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                    .expect("list");
                list.CopyBufferRegion(dst, 0, &up, 0, init_bytes.len() as u64);
                list.Close().expect("close");
                let v = self.submit_direct(&list);
                self.wait_fence(&self.direct_fence, v);
            }
        }

        fn read_default(&mut self, src: &ID3D12Resource, len: usize) -> Vec<u8> {
            let rb = self.make_buffer(
                D3D12_HEAP_TYPE_READBACK,
                len as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            // SAFETY: valid allocator and command list on direct queue.
            unsafe {
                let alloc: ID3D12CommandAllocator = self
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .expect("alloc");
                let list: ID3D12GraphicsCommandList7 = self
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                    .expect("list");
                list.CopyBufferRegion(&rb, 0, src, 0, len as u64);
                list.Close().expect("close");
                let v = self.submit_direct(&list);
                self.wait_fence(&self.direct_fence, v);
            }
            self.readback_bytes(&rb, len)
        }

        fn assert_zero_debug_issues(&self, test_name: &str) {
            self.assert_zero_debug_issues_allowing(test_name, &[]);
        }

        fn assert_zero_debug_issues_allowing(&self, test_name: &str, allowed_warning_ids: &[i32]) {
            let Some(ref iq) = self.info_queue else {
                panic!("{test_name}: ID3D12InfoQueue unavailable (D3D12 Debug Layer not active)");
            };
            // SAFETY: valid `ID3D12InfoQueue` queries.
            let count = unsafe { iq.GetNumStoredMessagesAllowedByRetrievalFilter() };
            let mut issues = Vec::new();
            for i in 0..count {
                let mut len = 0usize;
                if unsafe { iq.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                    continue;
                }
                let mut buf = vec![0u8; len];
                let ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if unsafe { iq.GetMessage(i, Some(ptr), &mut len) }.is_err() {
                    continue;
                }
                let msg = unsafe { &*ptr };
                let is_allowed_warning = msg.Severity == D3D12_MESSAGE_SEVERITY_WARNING
                    && allowed_warning_ids.contains(&msg.ID.0);
                if !is_allowed_warning
                    && matches!(
                        msg.Severity,
                        D3D12_MESSAGE_SEVERITY_CORRUPTION
                            | D3D12_MESSAGE_SEVERITY_ERROR
                            | D3D12_MESSAGE_SEVERITY_WARNING
                    )
                {
                    let text = unsafe {
                        let bytes = std::slice::from_raw_parts(
                            msg.pDescription.cast::<u8>(),
                            msg.DescriptionByteLength,
                        );
                        String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or(bytes))
                            .into_owned()
                    };
                    issues.push(format!("[sev={} id={}] {text}", msg.Severity.0, msg.ID.0));
                }
            }
            assert!(
                issues.is_empty(),
                "{test_name}: expected 0 D3D12 Debug/GBV issues, got {}:\n{}",
                issues.len(),
                issues.join("\n")
            );
        }
    }

    fn fill_canary(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let pat = 0xDEAD_BEEFu32.to_le_bytes();
        for (i, b) in out.iter_mut().enumerate() {
            *b = pat[i & 3];
        }
        out
    }

    fn fill_payload(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| {
                let v = ((i as u32).wrapping_mul(37).wrapping_add(u32::from(seed) * 13) ^ 0x5A) as u8;
                // Avoid colliding with canary bytes trivially while keeping deterministic entropy.
                if v == 0xDE || v == 0xAD || v == 0xBE || v == 0xEF {
                    v ^ 0x33
                } else {
                    v
                }
            })
            .collect()
    }

    fn run_scatter_ecl(
        ctx: &mut WarpCtx,
        pipe: &ScatterPipeline,
        dst: &ID3D12Resource,
        plan: &ScatterPlan,
        spans: &[SpanInput],
        src_buffers: &[&ID3D12Resource],
    ) -> (ScatterStats, u64) {
        let entries_bytes = (plan.entries.len() * std::mem::size_of::<ScatterEntry>()).max(16) as u64;
        let entries_buf = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            entries_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        if !plan.entries.is_empty() {
            // SAFETY: `ScatterEntry` is `#[repr(C)]` POD.
            let raw = unsafe {
                std::slice::from_raw_parts(
                    plan.entries.as_ptr().cast::<u8>(),
                    plan.entries.len() * std::mem::size_of::<ScatterEntry>(),
                )
            };
            ctx.upload_bytes(&entries_buf, raw);
        }
        // SAFETY: live buffer.
        let entries_va = unsafe { entries_buf.GetGPUVirtualAddress() };
        // SAFETY: standalone ECL on direct queue.
        let (stats, fence_val) = unsafe {
            let alloc: ID3D12CommandAllocator = ctx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("alloc");
            let list: ID3D12GraphicsCommandList7 = ctx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                .expect("list");
            let stats = record_scatter_list(
                &list,
                Some(pipe),
                dst,
                entries_va,
                plan,
                spans,
                src_buffers,
            );
            list.Close().expect("close");
            let v = ctx.submit_direct(&list);
            ctx.wait_fence(&ctx.direct_fence, v);
            (stats, v)
        };
        drop(entries_buf);
        (stats, fence_val)
    }

    #[test]
    fn warp_gbv_1_gap_canary_preservation() {
        let _guard = WARP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut ctx) = WarpCtx::new() else {
            eprintln!("WARP device unavailable: skipped");
            return;
        };
        let pipe = ScatterPipeline::new(&ctx.device).expect("ScatterPipeline");

        let dst_len = 256 * 1024usize;
        let src_len = 256 * 1024usize;
        let dst = ctx.make_buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            dst_len as u64,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        );
        let src = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            src_len as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );

        let mut expected = fill_canary(dst_len);
        ctx.copy_to_default(&dst, &expected);
        let src_data = fill_payload(src_len, 1);
        ctx.upload_bytes(&src, &src_data);

        // Mixed 4 B..65_536 B spans: 16B-aligned small/bulk (with and without 4B tails),
        // 4B-aligned non-16B small/bulk, unaligned 1..3 B, and zero-length spans,
        // all separated by untouched 0xDEADBEEF gap canaries.
        let specs: &[(u64, u64, u64)] = &[
            (0, 16, 16),          // 16B-aligned small
            (32, 48, 36),         // 16B-aligned small with 4B tail
            (80, 112, 128),       // 16B-aligned SMALL_MAX
            (212, 260, 4),        // 4B-aligned non-16B small (4 B)
            (220, 276, 28),       // 4B-aligned non-16B small
            (260, 324, 124),      // 4B-aligned non-16B small
            (400, 512, 256),      // 16B-aligned bulk
            (704, 1024, 1036),    // 16B-aligned bulk with 12B tail
            (1800, 2308, 512),    // 4B-aligned non-16B bulk
            (2560, 4096, 16_384), // 16B-aligned BULK_CHUNK exact
            (20_480, 24_576, 16_388), // 16B-aligned BULK_CHUNK + 4B tail
            (40_960, 49_152, 65_536), // 64 KiB bulk (4 chunks)
            (120_004, 130_004, 20_480), // 4B-aligned multi-chunk bulk
            // Unaligned 1..3 B & odd-offset spans (routed to DirectCopy step)
            (150_001, 160_001, 1),
            (150_010, 160_010, 2),
            (150_021, 160_021, 3),
            (150_033, 160_033, 7),
            (150_050, 160_050, 13),
            // Zero-length spans (Polish #2: skipped cleanly)
            (150_100, 160_100, 0),
            (150_200, 160_200, 0),
        ];

        let spans: Vec<SpanInput> = specs
            .iter()
            .map(|&(off, at, len)| span(0, off, at, len))
            .collect();
        for &(off, at, len) in specs {
            if len > 0 {
                expected[at as usize..(at + len) as usize]
                    .copy_from_slice(&src_data[off as usize..(off + len) as usize]);
            }
        }

        let plan = build_plan(&spans, dst_len as u64, |_| src_len as u64).expect("plan");
        assert!(matches!(plan.steps[0], StepPlan::Scatter(_)));
        assert!(matches!(plan.steps[1], StepPlan::DirectCopy(_)));
        assert!(plan.entries.iter().all(|e| e.byte_len > 0));

        let (stats, _) = run_scatter_ecl(&mut ctx, &pipe, &dst, &plan, &spans, &[&src]);
        assert!(stats.dispatches >= 1);
        assert_eq!(stats.direct_copies, 5);

        let got = ctx.read_default(&dst, dst_len);
        assert_eq!(got, expected, "bit-exact payload + 100% untouched 0xDEADBEEF gap canaries");
        ctx.assert_zero_debug_issues("warp_gbv_1_gap_canary_preservation");
    }

    #[test]
    fn warp_gbv_2_all_four_overlap_barrier_pairs() {
        let _guard = WARP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut ctx) = WarpCtx::new() else {
            eprintln!("WARP device unavailable: skipped");
            return;
        };
        let pipe = ScatterPipeline::new(&ctx.device).expect("ScatterPipeline");

        let dst_len = 16 * 1024usize;
        let src_len = 16 * 1024usize;
        let dst = ctx.make_buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            dst_len as u64,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        );
        let src = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            src_len as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );

        let mut expected = fill_canary(dst_len);
        ctx.copy_to_default(&dst, &expected);
        let src_data = fill_payload(src_len, 2);
        ctx.upload_bytes(&src, &src_data);

        // 5 overlapping runs covering all 4 adjacent enhanced barrier pairs:
        // Scatter -> Scatter -> DirectCopy -> DirectCopy -> Scatter.
        let mut spans = Vec::new();
        for i in 0..6u64 {
            spans.push(span(0, i * 128, i * 128, 64));
        }
        for i in 0..6u64 {
            spans.push(span(0, 1024 + i * 128, i * 128 + 32, 64));
        }
        spans.push(span(0, 2048, 64, 48));
        spans.push(span(0, 2112, 192, 48));
        spans.push(span(0, 2240, 80, 40));
        spans.push(span(0, 2304, 208, 40));
        spans.push(span(0, 3072, 100, 28));
        spans.push(span(0, 3136, 228, 28));
        for i in 2..6u64 {
            spans.push(span(0, 3072 + i * 64, 1024 + i * 64, 32));
        }

        for q in &spans {
            expected[q.at as usize..(q.at + q.len) as usize]
                .copy_from_slice(&src_data[q.offset as usize..(q.offset + q.len) as usize]);
        }

        let plan = build_plan(&spans, dst_len as u64, |_| src_len as u64).expect("plan");
        let kinds: Vec<&str> = plan
            .steps
            .iter()
            .map(|s| match s {
                StepPlan::Scatter(_) => "Scatter",
                StepPlan::DirectCopy(_) => "DirectCopy",
            })
            .collect();
        assert_eq!(kinds, vec!["Scatter", "Scatter", "DirectCopy", "DirectCopy", "Scatter"]);

        run_scatter_ecl(&mut ctx, &pipe, &dst, &plan, &spans, &[&src]);
        let got = ctx.read_default(&dst, dst_len);
        assert_eq!(got, expected, "later overlapping writes must win bit-for-bit across all 4 barrier pairs");
        ctx.assert_zero_debug_issues("warp_gbv_2_all_four_overlap_barrier_pairs");
    }

    #[test]
    fn warp_gbv_3_placed_r32g32b32_aliasing_across_ecl() {
        let _guard = WARP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut ctx) = WarpCtx::new() else {
            eprintln!("WARP device unavailable: skipped");
            return;
        };
        let pipe = ScatterPipeline::new(&ctx.device).expect("ScatterPipeline");

        // Mimic `Shadow::fed_copy` + `Shadow::on_element`:
        // Placed `dst_buf` at `LEAD = 128 KiB`, placed `alias_buf` at `LEAD - 65_536`.
        const LEAD: u64 = 128 * 1024;
        const BODY: u64 = 128 * 1024;
        const ALIAS_OFF: u64 = LEAD - 65_536;

        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: LEAD + BODY,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: 65_536,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: valid placed buffer heap.
        unsafe { ctx.device.CreateHeap(&heap_desc, &mut heap) }.expect("CreateHeap");
        let heap = heap.expect("heap");

        let make_placed = |offset: u64, width: u64, flags: D3D12_RESOURCE_FLAGS| -> ID3D12Resource {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: placed inside `heap` within `SizeInBytes`.
            unsafe {
                ctx.device
                    .CreatePlacedResource(
                        &heap,
                        offset,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut res,
                    )
                    .expect("CreatePlacedResource");
            }
            res.expect("placed buffer")
        };

        let dst_buf = make_placed(LEAD, BODY, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        let alias_buf = make_placed(ALIAS_OFF, BODY + 65_536, D3D12_RESOURCE_FLAG_NONE);

        // Write 8 aligned spans via HeapScatter in ECL 1; span 0 writes 8 `uint3` elements
        // at `dst_buf` offset 8 (= `alias_buf` offset `65_536 + 8 = 65_544`, divisible by 12!).
        let src_len = 4096usize;
        let src = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            src_len as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        let mut src_data = vec![0u8; src_len];
        let mut expected_u32 = Vec::new();
        for elem in 0..8u32 {
            let vals = [0x1000 + elem * 3, 0x2000 + elem * 3 + 1, 0x3000 + elem * 3 + 2];
            for &v in &vals {
                expected_u32.push(v);
            }
            let base = (elem as usize) * 12;
            src_data[base..base + 4].copy_from_slice(&vals[0].to_le_bytes());
            src_data[base + 4..base + 8].copy_from_slice(&vals[1].to_le_bytes());
            src_data[base + 8..base + 12].copy_from_slice(&vals[2].to_le_bytes());
        }
        ctx.upload_bytes(&src, &src_data);

        let mut spans = vec![span(0, 0, 8, 96)]; // 8 * 12 B at dst offset 8
        for i in 1..6u64 {
            spans.push(span(0, i * 128, 1024 + i * 128, 32));
        }
        let plan = build_plan(&spans, BODY, |_| src_len as u64).expect("plan");
        assert!(matches!(plan.steps[0], StepPlan::Scatter(_)));

        // ECL 1: HeapScatter writes `dst_buf` (no manual aliasing barrier afterward).
        let entries_bytes = (plan.entries.len() * std::mem::size_of::<ScatterEntry>()) as u64;
        let entries_buf = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            entries_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        // SAFETY: POD entries.
        let raw_entries = unsafe {
            std::slice::from_raw_parts(plan.entries.as_ptr().cast::<u8>(), entries_bytes as usize)
        };
        ctx.upload_bytes(&entries_buf, raw_entries);
        let entries_va = unsafe { entries_buf.GetGPUVirtualAddress() };

        // ECL 2: Typed `Buffer<uint3>` (`DXGI_FORMAT_R32G32B32_UINT`) SRV on `alias_buf`
        // reading back the 8 `uint3` records written through `dst_buf`.
        const READ_HLSL: &str = r#"
            Buffer<uint3> aliased : register(t0);
            RWByteAddressBuffer out_buf : register(u0);
            [numthreads(8, 1, 1)]
            void main(uint tid : SV_GroupIndex) {
                uint3 v = aliased[tid];
                out_buf.Store3(tid * 12u, v);
            }
        "#;
        let out_buf = ctx.make_buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        );

        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let read_root = crate::host::root_signature_from_params(
            &ctx.device,
            &[
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: &range,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            ],
        )
        .expect("read root");
        let read_code = crate::host::compile(READ_HLSL, s!("main"), s!("cs_5_1")).expect("read hlsl");
        let read_pso: ID3D12PipelineState = unsafe {
            ctx.device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&read_root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: read_code.as_ptr().cast(),
                        BytecodeLength: read_code.len(),
                    },
                    ..Default::default()
                })
                .expect("read pso")
        };

        let srv_heap: ID3D12DescriptorHeap = unsafe {
            ctx.device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .expect("srv heap")
        };
        let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32B32_UINT,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: (65_536 + 8) / 12,
                    NumElements: 8,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                },
            },
        };
        // SAFETY: valid descriptor heap and placed alias buffer.
        unsafe {
            ctx.device.CreateShaderResourceView(
                &alias_buf,
                Some(&srv_desc),
                srv_heap.GetCPUDescriptorHandleForHeapStart(),
            );
        }

        // Submit ECL 1 (HeapScatter) and ECL 2 (typed SRV alias read) back-to-back on DIRECT queue.
        // SAFETY: valid allocators and command lists.
        unsafe {
            let alloc1: ID3D12CommandAllocator = ctx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("alloc1");
            let list1: ID3D12GraphicsCommandList7 = ctx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc1, None)
                .expect("list1");
            record_scatter_list(&list1, Some(&pipe), &dst_buf, entries_va, &plan, &spans, &[&src]);
            list1.Close().expect("close1");

            let alloc2: ID3D12CommandAllocator = ctx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("alloc2");
            let list2: ID3D12GraphicsCommandList7 = ctx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc2, None)
                .expect("list2");
            list2.SetDescriptorHeaps(&[Some(srv_heap.clone())]);
            list2.SetComputeRootSignature(&read_root);
            list2.SetPipelineState(&read_pso);
            list2.SetComputeRootDescriptorTable(0, srv_heap.GetGPUDescriptorHandleForHeapStart());
            list2.SetComputeRootUnorderedAccessView(1, out_buf.GetGPUVirtualAddress());
            list2.Dispatch(1, 1, 1);
            list2.Close().expect("close2");

            // Separate ExecuteCommandLists calls enforce placed aliasing coherence without manual barrier.
            let _ = ctx.submit_direct(&list1);
            let v2 = ctx.submit_direct(&list2);
            ctx.wait_fence(&ctx.direct_fence, v2);
        }

        let got_bytes = ctx.read_default(&out_buf, 96);
        let got_u32: Vec<u32> = got_bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(got_u32, expected_u32, "placed R32G32B32 alias must read exact HeapScatter data across ECL");
        // Allow only CPU Debug Layer warning 926 ("1 resources contain the GPU
        // Virtual Address range on a Heap ... This may be OK as long as only one
        // of these resources is actively being used"), which D3D12 emits whenever
        // `SetComputeRootUnorderedAccessView` binds a raw GPU VA inside a heap
        // with overlapping placed resources (`Shadow::fed_copy` + `Shadow::on_element`).
        // All CORRUPTION, ERROR, GBV errors, and all other warnings remain fatal.
        ctx.assert_zero_debug_issues_allowing(
            "warp_gbv_3_placed_r32g32b32_aliasing_across_ecl",
            &[926],
        );
    }

    #[test]
    fn warp_gbv_4_three_queue_round_trip() {
        let _guard = WARP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut ctx) = WarpCtx::new() else {
            eprintln!("WARP device unavailable: skipped");
            return;
        };
        let pipe = ScatterPipeline::new(&ctx.device).expect("ScatterPipeline");

        // Create COMPUTE and COPY queues alongside DIRECT (`ctx.direct_queue`).
        let (compute_queue, compute_fence, copy_queue, copy_fence) = unsafe {
            let cq: ID3D12CommandQueue = ctx
                .device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    ..Default::default()
                })
                .expect("compute queue");
            let cf: ID3D12Fence = ctx
                .device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .expect("compute fence");
            let kq: ID3D12CommandQueue = ctx
                .device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COPY,
                    ..Default::default()
                })
                .expect("copy queue");
            let kf: ID3D12Fence = ctx
                .device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .expect("copy fence");
            (cq, cf, kq, kf)
        };

        let buf_len = 8192usize;
        let dst_buf = ctx.make_buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            buf_len as u64,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        );
        let compute_out = ctx.make_buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            buf_len as u64,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        );

        let mut expected_stage1 = fill_canary(buf_len);
        ctx.copy_to_default(&dst_buf, &expected_stage1);

        let src_a = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            buf_len as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        let data_a = fill_payload(buf_len, 11);
        ctx.upload_bytes(&src_a, &data_a);

        let src_b = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            buf_len as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        let data_b = fill_payload(buf_len, 22);
        ctx.upload_bytes(&src_b, &data_b);

        let src_c = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            buf_len as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        let data_c = fill_payload(buf_len, 33);
        ctx.upload_bytes(&src_c, &data_c);

        // Stage 1: HeapScatter #1 on GRAPHICS writes Pattern A across 8 spans.
        let spans_a: Vec<SpanInput> = (0..8u64).map(|i| span(0, i * 256, i * 256, 128)).collect();
        for q in &spans_a {
            expected_stage1[q.at as usize..(q.at + q.len) as usize]
                .copy_from_slice(&data_a[q.offset as usize..(q.offset + q.len) as usize]);
        }
        let plan_a = build_plan(&spans_a, buf_len as u64, |_| buf_len as u64).expect("plan_a");
        let entries_a_bytes = (plan_a.entries.len() * std::mem::size_of::<ScatterEntry>()) as u64;
        let entries_a = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            entries_a_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        ctx.upload_bytes(&entries_a, unsafe {
            std::slice::from_raw_parts(plan_a.entries.as_ptr().cast::<u8>(), entries_a_bytes as usize)
        });

        // Stage 2: Compute shader on COMPUTE reads `dst_buf` behind `sends_at` into `compute_out`.
        const COPY_CS: &str = r#"
            ByteAddressBuffer src : register(t0);
            RWByteAddressBuffer dst : register(u0);
            [numthreads(64, 1, 1)]
            void main(uint3 dtid : SV_DispatchThreadID) {
                uint off = dtid.x * 4u;
                dst.Store(off, src.Load(off));
            }
        "#;
        let cmp_root = crate::host::root_signature_from_params(
            &ctx.device,
            &[
                crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
                crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            ],
        )
        .expect("cmp root");
        let cmp_code = crate::host::compile(COPY_CS, s!("main"), s!("cs_5_1")).expect("cmp cs");
        let cmp_pso: ID3D12PipelineState = unsafe {
            ctx.device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&cmp_root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: cmp_code.as_ptr().cast(),
                        BytecodeLength: cmp_code.len(),
                    },
                    ..Default::default()
                })
                .expect("cmp pso")
        };

        // Stage 4 plan: HeapScatter #2 on GRAPHICS behind `graphics_behind_heap_copies`.
        let mut expected_final = expected_stage1.clone();
        // Stage 3 writes Pattern B via COPY queue at [64..1088).
        expected_final[64..1088].copy_from_slice(&data_b[64..1088]);
        // Stage 4 writes Pattern C via HeapScatter #2 partially overlapping Stage 3.
        let spans_c: Vec<SpanInput> = (0..6u64).map(|i| span(0, i * 192, 512 + i * 192, 96)).collect();
        for q in &spans_c {
            expected_final[q.at as usize..(q.at + q.len) as usize]
                .copy_from_slice(&data_c[q.offset as usize..(q.offset + q.len) as usize]);
        }
        let plan_c = build_plan(&spans_c, buf_len as u64, |_| buf_len as u64).expect("plan_c");
        let entries_c_bytes = (plan_c.entries.len() * std::mem::size_of::<ScatterEntry>()) as u64;
        let entries_c = ctx.make_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            entries_c_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        ctx.upload_bytes(&entries_c, unsafe {
            std::slice::from_raw_parts(plan_c.entries.as_ptr().cast::<u8>(), entries_c_bytes as usize)
        });

        // Execute the 3-queue round-trip pipelined strictly by cross-queue GPU fences!
        unsafe {
            // 1. GRAPHICS: HeapScatter #1 -> Signal(direct_fence, sends_at)
            let alloc_g1: ID3D12CommandAllocator = ctx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("alloc_g1");
            let list_g1: ID3D12GraphicsCommandList7 = ctx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc_g1, None)
                .expect("list_g1");
            record_scatter_list(
                &list_g1,
                Some(&pipe),
                &dst_buf,
                entries_a.GetGPUVirtualAddress(),
                &plan_a,
                &spans_a,
                &[&src_a],
            );
            list_g1.Close().expect("close g1");
            let sends_at = ctx.submit_direct(&list_g1);

            // 2. COMPUTE: Wait(direct_fence, sends_at) -> read `dst_buf` -> Signal(compute_fence, 1)
            compute_queue.Wait(&ctx.direct_fence, sends_at).expect("compute wait sends_at");
            let alloc_c: ID3D12CommandAllocator = ctx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)
                .expect("alloc_c");
            let list_c: ID3D12GraphicsCommandList7 = ctx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &alloc_c, None)
                .expect("list_c");
            list_c.SetComputeRootSignature(&cmp_root);
            list_c.SetPipelineState(&cmp_pso);
            list_c.SetComputeRootShaderResourceView(0, dst_buf.GetGPUVirtualAddress());
            list_c.SetComputeRootUnorderedAccessView(1, compute_out.GetGPUVirtualAddress());
            list_c.Dispatch((buf_len as u32) / 256, 1, 1);
            list_c.Close().expect("close c");
            compute_queue.ExecuteCommandLists(&[Some(list_c.cast().expect("cast c"))]);
            compute_queue.Signal(&compute_fence, 1).expect("signal compute");

            // 3. COPY: Wait(direct_fence, sends_at) [copy_behind_scatter] & Wait(compute_fence, 1) -> CopyBufferRegion -> Signal(copy_fence, 1)
            copy_queue.Wait(&ctx.direct_fence, sends_at).expect("copy_behind_scatter");
            copy_queue.Wait(&compute_fence, 1).expect("copy behind compute reader");
            let alloc_k: ID3D12CommandAllocator = ctx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
                .expect("alloc_k");
            let list_k: ID3D12GraphicsCommandList7 = ctx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &alloc_k, None)
                .expect("list_k");
            list_k.CopyBufferRegion(&dst_buf, 64, &src_b, 64, 1024);
            list_k.Close().expect("close k");
            copy_queue.ExecuteCommandLists(&[Some(list_k.cast().expect("cast k"))]);
            copy_queue.Signal(&copy_fence, 1).expect("signal copy");

            // 4. GRAPHICS: Wait(copy_fence, 1) [graphics_behind_heap_copies] -> HeapScatter #2 -> Signal
            ctx.direct_queue.Wait(&copy_fence, 1).expect("graphics_behind_heap_copies");
            let alloc_g2: ID3D12CommandAllocator = ctx
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("alloc_g2");
            let list_g2: ID3D12GraphicsCommandList7 = ctx
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc_g2, None)
                .expect("list_g2");
            record_scatter_list(
                &list_g2,
                Some(&pipe),
                &dst_buf,
                entries_c.GetGPUVirtualAddress(),
                &plan_c,
                &spans_c,
                &[&src_c],
            );
            list_g2.Close().expect("close g2");
            let final_v = ctx.submit_direct(&list_g2);
            ctx.wait_fence(&ctx.direct_fence, final_v);
            ctx.wait_fence(&compute_fence, 1);
            ctx.wait_fence(&copy_fence, 1);
        }

        let got_compute = ctx.read_default(&compute_out, buf_len);
        assert_eq!(got_compute, expected_stage1, "COMPUTE reader must see exact Pattern A behind sends_at");
        let got_final = ctx.read_default(&dst_buf, buf_len);
        assert_eq!(got_final, expected_final, "final dst_buf must match exact Pattern A -> B -> C order");
        ctx.assert_zero_debug_issues("warp_gbv_4_three_queue_round_trip");
    }
}
