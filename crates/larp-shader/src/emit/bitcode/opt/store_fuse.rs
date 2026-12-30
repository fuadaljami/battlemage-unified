//! Consecutive same-block raw buffer store fusion (`RAW_STORE_FUSE` / `INTEL_RAW_STORE_FUSE`).
//!
//! Adapted under `ASTRA_GATE2_CACHE_FULL.md` (`Research 2 v4 stores`, lines 31 & 169–171):
//! - Fuses 2..=4 consecutive same-block scalar (`mask = 1`) `dx.op.rawBufferStore.{f32,i32}`
//!   calls within `RAW_FUSE_MAX_WINDOW` (64) instructions into a single wider
//!   `rawBufferStore` (`mask = 3 / 7 / 15`, `align = 4`; NEVER asserts `align = 16` or `nuw`).
//! - Requires identical function overload (`.i32` or `.f32`), identical raw UAV handle
//!   (`annotateHandle` with exact non-coherent RawBuffer UAV properties `[11 | 0x1000, 0]`),
//!   and identical proven non-wrapping base offset.
//! - Uses `BOUNDED_BIAS` (`HeapLimits`) when available to prove shifted table/heap UAV
//!   offsets non-wrapping and below the `0x7fff_ffc0` clamp, matching `fuse_raw_loads()`.
//! - Explicitly rejects wraparound (including `B = 0xfffffffc`), unproven dynamic bases,
//!   active clamps, overlapping/duplicate offsets, non-adjacent offsets, typed stores,
//!   globally-coherent handles, mismatched handles/masks/types, non-dominating inputs,
//!   and ANY intervening load, store, atomic, barrier, fence, or non-pure call.
//! - Inserts the fused store at the LAST member store's position (crossing only `Effect::Pure`
//!   instructions and proven-disjoint peer stores on the same base) so all stored values
//!   naturally dominate the fused store.

use super::super::{Bin, Cast, Inst, Module, Op, Ty, TypeDef, V, pred};
use super::{Effect, HeapLimits, RAW_FUSE_MAX_WINDOW};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct StoreFuseStats {
    pub fused_groups: usize,
    pub stores_eliminated: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StoreBase {
    Const,
    Plain(V),
    Biased(V),
    BiasedDyn(V, V),
}

#[derive(Clone, Copy)]
struct StoreCand {
    inst: u32,
    pos: usize,
    func: u32,
    handle: V,
    base: StoreBase,
    base_max: u32,
    offset: u32,
    effective_off: V,
    val: V,
    opcode: V,
    elem_off: V,
}

struct StoreFusionPlan {
    insert_pos: usize,
    func: u32,
    ty: Ty,
    opcode: V,
    handle: V,
    byte_off: V,
    elem_off: V,
    vals: [V; 4],
    fused_mask: u8,
    members: Vec<u32>,
}

impl Module {
    /// Matches a non-coherent, non-ROV raw UAV handle annotated with exact
    /// properties `[11 | 0x1000, 0]` (`RawBuffer | Uav`, no `globallycoherent`
    /// `0x4000` and no `ROV` `0x2000`).
    fn raw_uav(&self, h: V) -> Option<V> {
        let &[handle, props] = self.dx_args(h, "dx.op.annotateHandle", 216)? else {
            return None;
        };
        self.aggregate_is(props, &[11 | 0x1000, 0]).then_some(handle)
    }

    /// Mirrors [`Self::raw_bias_max`] for non-coherent raw UAV heap/table handles.
    fn raw_uav_bias_max(&self, handle: V, bias: V, limits: HeapLimits) -> Option<u32> {
        use crate::emit::shader::{CONSTANTS_REACH, SLOT_STRIDES_COUNT, SLOT_SHIFTS, SLOT_TABLES};
        let &[index, sampler, _] =
            self.dx_args(self.raw_uav(handle)?, "dx.op.createHandleFromHeap", 218)?
        else {
            return None;
        };
        if self.int_k(sampler) != Some((1, 0))
            || limits.title == 0
            || limits.title >= limits.heap
            || limits.heap >= SLOT_STRIDES_COUNT
        {
            return None;
        }
        let slot = self.capped_at(index, limits.heap)?;
        let (word, shift, max) = match *self.defining_op(bias)? {
            Op::Select(tag, fed, shift) => {
                let Op::Select(test, heap, word) = *self.defining_op(slot)? else {
                    return None;
                };
                let Op::Cmp(pred::NE, flag, zero) = *self.defining_op(tag)? else {
                    return None;
                };
                let Op::Bin(Bin::LShr, a, top) = *self.defining_op(flag)? else {
                    return None;
                };
                let Op::Bin(Bin::Shl, b, four) = *self.defining_op(fed)? else {
                    return None;
                };
                if test != tag
                    || a != word
                    || b != word
                    || self.int_k(top) != Some((32, 31))
                    || self.int_k(zero) != Some((32, 0))
                    || self.int_k(four) != Some((32, 4))
                    || self.int_k(heap) != Some((32, u64::from(limits.title + 1)))
                    || limits.title + 1 >= limits.heap
                {
                    return None;
                }
                let table_byte = self.table_word_offset(word, SLOT_TABLES)?;
                if self.known_zero_bits(table_byte, 8) & 3 != 3 {
                    return None;
                }
                (word, shift, u32::try_from(CONSTANTS_REACH).ok()?)
            }
            Op::Cast(Cast::Bitcast, _) => {
                let addr = self.capped_at(slot, limits.title)?;
                let Op::Bin(Bin::LShr, _, five) = *self.defining_op(addr)? else {
                    return None;
                };
                if self.int_k(five) != Some((32, 5)) {
                    return None;
                }
                (slot, bias, 12)
            }
            _ => return None,
        };
        let byte = self.table_word_offset(shift, SLOT_SHIFTS)?;
        let Op::Bin(Bin::Shl, idx, two) = *self.defining_op(byte)? else {
            return None;
        };
        (self.int_k(two) == Some((32, 2))
            && self.capped_at(idx, SLOT_STRIDES_COUNT - 1)? == word)
            .then_some(max)
    }

    /// Attempts to prove a shifted+clamped raw UAV store offset non-wrapping and
    /// strictly below the `0x7fff_ffc0` clamp, returning `(StoreBase, base_max, delta, effective_off)`.
    fn prove_biased_store_offset(
        &self,
        handle: V,
        offset: V,
        limits: HeapLimits,
    ) -> Option<(StoreBase, u32, u32, V)> {
        const LIMIT: u32 = 0x7fff_ffc0;
        let &[sel, limit] = self.dx_args(offset, "dx.op.binary.i32", 40)? else {
            return None;
        };
        if self.int_k(limit) != Some((32, u64::from(LIMIT))) {
            return None;
        }
        let Op::Select(carry, console_off, sum) = *self.defining_op(sel)? else {
            return None;
        };
        let Op::Cmp(pred::IULT, lhs, rhs) = *self.defining_op(carry)? else {
            return None;
        };
        let Op::Bin(Bin::Add, a, b) = *self.defining_op(sum)? else {
            return None;
        };
        if lhs != sum || (rhs != a && rhs != b) || (console_off != a && console_off != b) {
            return None;
        }
        let bias = if a == console_off { b } else { a };
        let bias_max = self.raw_uav_bias_max(handle, bias, limits)?;

        match self.decompose_raw_offset(console_off) {
            (None, delta) => {
                // Constant console offset `delta` + proven `bias <= bias_max`.
                let end = u64::from(delta) + u64::from(bias_max);
                if end > u64::from(LIMIT) {
                    return None;
                }
                Some((StoreBase::Biased(bias), bias_max, delta, sum))
            }
            (Some(root), delta) => {
                let root_max = self.dyn_pair_u32_max(root, 8)?;
                let base_max = root_max.checked_add(bias_max)?;
                let end = u64::from(base_max) + u64::from(delta);
                if end > u64::from(LIMIT) {
                    return None;
                }
                Some((StoreBase::BiasedDyn(root, bias), base_max, delta, sum))
            }
        }
    }

    /// Resolves a candidate scalar `rawBufferStore` instruction into a proven
    /// non-wrapping `(StoreBase, base_max, offset, effective_off)`. Fails closed
    /// on any unproven base, potential `u32` wraparound, or active clamp.
    fn classify_raw_store(
        &self,
        id: u32,
        pos: usize,
        is_raw_store_fn: &[bool],
        limits: Option<HeapLimits>,
    ) -> Option<StoreCand> {
        let Op::Call(func, args) = &self.insts[id as usize].op else {
            return None;
        };
        if is_raw_store_fn.get(*func as usize) != Some(&true) || args.len() != 10 {
            return None;
        }
        // Opcode 140 = rawBufferStore; reject typed bufferStore (69), etc.
        if self.int_k(args[0]) != Some((32, 140)) {
            return None;
        }
        let handle = args[1];
        // Require verified non-coherent RawBuffer UAV handle annotation.
        self.raw_uav(handle)?;

        let raw_off = args[2];
        if self.int_bits(self.type_of(raw_off)) != Some(32) || !self.is_undef(args[3]) {
            return None;
        }
        // Scalar store only (`mask == 1`); reject non-scalar or mismatched masks.
        if self.int_k(args[8]) != Some((8, 1)) {
            return None;
        }
        // Legal dword-or-better alignment only; fused store always emits `align = 4`.
        let Some((32, align)) = self.int_k(args[9]) else {
            return None;
        };
        if !matches!(align, 4 | 8 | 16) {
            return None;
        }

        // Verify stored value matches overload type (`.i32` -> i32, `.f32` -> f32).
        let val = args[4];
        let val_ty = self.type_of(val);
        let fname = self.funcs[*func as usize].name.as_str();
        let val_ty_ok = match fname {
            "dx.op.rawBufferStore.i32" => self.int_bits(val_ty) == Some(32),
            "dx.op.rawBufferStore.f32" => self.types[val_ty.0 as usize] == TypeDef::Float,
            _ => false,
        };
        if !val_ty_ok {
            return None;
        }

        // Resolve offset with proven non-wrapping upper bound.
        let (base, base_max, offset, effective_off) = if let Some(lim) = limits
            && let Some(proved) = self.prove_biased_store_offset(handle, raw_off, lim)
        {
            proved
        } else {
            let (base_opt, delta) = self.decompose_raw_offset(raw_off);
            match base_opt {
                None => {
                    // Constant byte offset: must fit 4 bytes without wrapping `u32`.
                    if delta > 0xffff_fffc {
                        return None;
                    }
                    (StoreBase::Const, 0, delta, raw_off)
                }
                Some(bv) => {
                    // Dynamic base MUST have a proven finite upper bound so `bv + delta`
                    // (and any fused neighbor) cannot wrap past `u32::MAX`.
                    let bm = self.known_u32_max(bv, 8)?;
                    if u64::from(bm) + u64::from(delta) > 0xffff_fffc {
                        return None;
                    }
                    (StoreBase::Plain(bv), bm, delta, self.strip_noop_umin(raw_off))
                }
            }
        };

        Some(StoreCand {
            inst: id,
            pos,
            func: *func,
            handle,
            base,
            base_max,
            offset,
            effective_off,
            val,
            opcode: args[0],
            elem_off: args[3],
        })
    }

    /// [`RAW_STORE_FUSE`]: fuses 2..=4 consecutive same-block scalar
    /// `dx.op.rawBufferStore.{i32,f32}` calls into wider `mask = 3/7/15, align = 4`
    /// stores under strict Astra Gate 2 non-aliasing, non-wrapping, and dominance proofs.
    pub(super) fn fuse_raw_stores(
        &mut self,
        effects: &[Effect],
        limits: Option<HeapLimits>,
    ) -> StoreFuseStats {
        debug_assert_eq!(effects.len(), self.funcs.len(), "stale effects table");
        let mut stats = StoreFuseStats::default();
        if self.blocks.is_empty() {
            return stats;
        }
        let is_raw_store_fn: Vec<bool> = self
            .funcs
            .iter()
            .map(|f| {
                f.name == "dx.op.rawBufferStore.i32" || f.name == "dx.op.rawBufferStore.f32"
            })
            .collect();
        if !is_raw_store_fn.iter().any(|&b| b) {
            return stats;
        }

        // Dominator Euler tour + in-block def positions for O(1) dominance verification.
        let tree = self.dominator_tree();
        let n_blocks = self.blocks.len();
        let n_insts = self.insts.len();
        let mut tin = vec![usize::MAX; n_blocks];
        let mut tout = vec![0usize; n_blocks];
        let mut timer = 0usize;
        let mut dfs_stack: Vec<(usize, bool)> = vec![(0, false)];
        while let Some((b, exit)) = dfs_stack.pop() {
            if exit {
                tout[b] = timer;
                continue;
            }
            tin[b] = timer;
            timer += 1;
            dfs_stack.push((b, true));
            for &c in tree.children[b].iter().rev() {
                dfs_stack.push((c, false));
            }
        }
        let mut def_block = vec![usize::MAX; n_insts];
        let mut def_pos = vec![0usize; n_insts];
        for (b, blk) in self.blocks.iter().enumerate() {
            for &p in &blk.phis {
                def_block[p as usize] = b;
                def_pos[p as usize] = 0;
            }
            for (pos, &id) in blk.body.iter().enumerate() {
                def_block[id as usize] = b;
                def_pos[id as usize] = pos + 1;
            }
        }
        let dominates_pos = |v: V, b: usize, use_pos: usize| -> bool {
            let V::Inst(id) = v else { return true };
            let db = def_block[id as usize];
            if db == usize::MAX {
                return false;
            }
            if db == b {
                def_pos[id as usize] <= use_pos
            } else {
                tin[db] != usize::MAX
                    && tin[b] != usize::MAX
                    && tin[db] <= tin[b]
                    && tout[b] <= tout[db]
            }
        };

        let flush_run = |module: &Self,
                         b: usize,
                         run: &mut Vec<StoreCand>,
                         plans: &mut Vec<StoreFusionPlan>| {
            if run.len() < 2 {
                run.clear();
                return;
            }
            let mut consumed = vec![false; run.len()];
            for i in 0..run.len() {
                if consumed[i] {
                    continue;
                }
                let anchor = run[i];
                let anchor_rem = anchor.offset & 3;
                let mut nearby: Vec<(usize, i64)> = Vec::new();
                for j in i..run.len() {
                    if consumed[j] {
                        continue;
                    }
                    if run[j].pos - anchor.pos > RAW_FUSE_MAX_WINDOW {
                        break;
                    }
                    if (run[j].offset & 3) != anchor_rem {
                        continue;
                    }
                    let diff = i64::from(run[j].offset) - i64::from(anchor.offset);
                    if diff % 4 != 0 {
                        continue;
                    }
                    let lane = diff / 4;
                    if (-3..=3).contains(&lane) {
                        nearby.push((j, lane));
                    }
                }
                if nearby.len() < 2 {
                    continue;
                }

                // Prefer widest contiguous window (4 -> 3 -> 2) containing anchor (lane 0).
                let mut chosen: Option<(u32, u8, Vec<(usize, u32)>)> = None;
                'window: for win_w in [4i64, 3, 2] {
                    let lo_min = 1 - win_w;
                    let lo_max = 0i64;
                    for win_lo in (lo_min..=lo_max).rev() {
                        let win_hi = win_lo + win_w - 1;
                        let min_off_i64 = i64::from(anchor.offset) + 4 * win_lo;
                        let max_end_i64 = i64::from(anchor.offset) + 4 * win_hi;
                        if min_off_i64 < 0 || max_end_i64 > i64::from(0xffff_fffcu32) {
                            continue;
                        }
                        let min_off = min_off_i64 as u32;
                        let max_end = max_end_i64 as u32;
                        // Proven non-wrapping across the entire fused byte range
                        // `[base + min_off, base + max_end + 3]` (explicitly rejects `0xfffffffc` wrap).
                        if u64::from(anchor.base_max) + u64::from(max_end) > 0xffff_fffcu64 {
                            continue;
                        }
                        // For biased/clamped proofs, the last dword must stay below the clamp.
                        if matches!(anchor.base, StoreBase::Biased(_) | StoreBase::BiasedDyn(..))
                            && u64::from(anchor.base_max) + u64::from(max_end) > 0x7fff_ffc0u64
                        {
                            continue;
                        }

                        let mut slots: [Option<usize>; 4] = [None; 4];
                        let mut dup = false;
                        for &(idx, lane) in &nearby {
                            if lane >= win_lo && lane <= win_hi {
                                let shift = (lane - win_lo) as usize;
                                if slots[shift].is_some() {
                                    dup = true;
                                    break;
                                }
                                slots[shift] = Some(idx);
                            }
                        }
                        if dup {
                            continue;
                        }
                        let w = win_w as usize;
                        if (0..w).all(|s| slots[s].is_some()) {
                            let members: Vec<(usize, u32)> = (0..w)
                                .map(|s| (slots[s].expect("checked"), s as u32))
                                .collect();
                            let full_mask = ((1u32 << (w as u32)) - 1) as u8;
                            chosen = Some((min_off, full_mask, members));
                            break 'window;
                        }
                    }
                }

                let Some((_min_off, fused_mask, member_slots)) = chosen else {
                    continue;
                };
                // Insert at the LAST member's position so every stored value and offset
                // computed before its own store dominates the fused store.
                let insert_pos = member_slots
                    .iter()
                    .map(|&(idx, _)| run[idx].pos)
                    .max()
                    .expect("at least 2 members");

                let min_cand = run[member_slots[0].0];
                let byte_off = min_cand.effective_off;
                if !dominates_pos(anchor.handle, b, insert_pos)
                    || !dominates_pos(byte_off, b, insert_pos)
                {
                    continue;
                }
                if let StoreBase::Plain(bv) | StoreBase::Biased(bv) = anchor.base
                    && !dominates_pos(bv, b, insert_pos)
                {
                    continue;
                }
                if let StoreBase::BiasedDyn(rv, bv) = anchor.base
                    && (!dominates_pos(rv, b, insert_pos) || !dominates_pos(bv, b, insert_pos))
                {
                    continue;
                }
                let mut vals_ok = true;
                for &(idx, _) in &member_slots {
                    if !dominates_pos(run[idx].val, b, insert_pos) {
                        vals_ok = false;
                        break;
                    }
                }
                if !vals_ok {
                    continue;
                }

                // Values for lanes `0..w`; unused lanes filled with undef in emission step.
                let mut vals = [min_cand.val; 4];
                let mut member_ids = Vec::with_capacity(member_slots.len());
                for &(idx, shift) in &member_slots {
                    consumed[idx] = true;
                    vals[shift as usize] = run[idx].val;
                    member_ids.push(run[idx].inst);
                }

                plans.push(StoreFusionPlan {
                    insert_pos,
                    func: anchor.func,
                    ty: module.insts[anchor.inst as usize].ty,
                    opcode: anchor.opcode,
                    handle: anchor.handle,
                    byte_off,
                    elem_off: anchor.elem_off,
                    vals,
                    fused_mask,
                    members: member_ids,
                });
            }
            run.clear();
        };

        let mut run: Vec<StoreCand> = Vec::new();
        let mut block_plans: Vec<StoreFusionPlan> = Vec::new();

        for b in 0..n_blocks {
            if tin[b] == usize::MAX || self.blocks[b].body.len() < 2 {
                continue;
            }
            run.clear();
            block_plans.clear();

            for (pos, &id) in self.blocks[b].body.iter().enumerate() {
                if let Some(cand) = self.classify_raw_store(id, pos, &is_raw_store_fn, limits) {
                    if let Some(first) = run.first().copied() {
                        let same_stream = cand.func == first.func
                            && cand.handle == first.handle
                            && cand.base == first.base;
                        let within_window = cand.pos - first.pos <= RAW_FUSE_MAX_WINDOW;
                        let overlaps_existing =
                            run.iter().any(|p| p.offset.abs_diff(cand.offset) < 4);
                        let new_min = run
                            .iter()
                            .map(|p| p.offset)
                            .min()
                            .unwrap_or(cand.offset)
                            .min(cand.offset);
                        let new_max = run
                            .iter()
                            .map(|p| p.offset)
                            .max()
                            .unwrap_or(cand.offset)
                            .max(cand.offset);
                        let span_ok = new_max - new_min <= 12;
                        let aligned_step = (cand.offset & 3) == (first.offset & 3);
                        if !same_stream
                            || !within_window
                            || overlaps_existing
                            || !span_ok
                            || !aligned_step
                        {
                            flush_run(self, b, &mut run, &mut block_plans);
                        }
                    }
                    run.push(cand);
                    continue;
                }

                // Non-candidate instruction: ANY memory access, atomic, barrier, fence,
                // lane op, or non-pure call MUST flush the open store run immediately.
                let is_hazard = match &self.insts[id as usize].op {
                    Op::Load(_) | Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
                    Op::Call(f, _) => effects[*f as usize] != Effect::Pure,
                    _ => false,
                };
                if is_hazard {
                    flush_run(self, b, &mut run, &mut block_plans);
                }
            }
            flush_run(self, b, &mut run, &mut block_plans);

            if block_plans.is_empty() {
                continue;
            }
            block_plans.sort_unstable_by_key(|p| p.insert_pos);

            let align4 = self.i32(4);
            let mut removed = vec![false; self.insts.len()];
            let mut insert_at: super::FxHashMap<usize, u32> = super::FxHashMap::default();
            for plan in block_plans.drain(..) {
                let width = plan.fused_mask.count_ones() as usize;
                let val_ty = self.type_of(plan.vals[0]);
                let val_undef = self.undef(val_ty);
                let mut vals = plan.vals;
                for slot in vals.iter_mut().skip(width) {
                    *slot = val_undef;
                }
                let mask_v = self.i8(plan.fused_mask);
                let fused_id = self.insts.len() as u32;
                self.insts.push(Inst {
                    ty: plan.ty,
                    op: Op::Call(
                        plan.func,
                        vec![
                            plan.opcode,
                            plan.handle,
                            plan.byte_off,
                            plan.elem_off,
                            vals[0],
                            vals[1],
                            vals[2],
                            vals[3],
                            mask_v,
                            align4,
                        ],
                    ),
                });
                insert_at.insert(plan.insert_pos, fused_id);
                for old_id in &plan.members {
                    if (*old_id as usize) < removed.len() {
                        removed[*old_id as usize] = true;
                    }
                }
                stats.fused_groups += 1;
                stats.stores_eliminated += plan.members.len() - 1;
            }

            let old_body = std::mem::take(&mut self.blocks[b].body);
            let mut new_body = Vec::with_capacity(old_body.len());
            for (pos, id) in old_body.into_iter().enumerate() {
                if (id as usize) >= removed.len() || !removed[id as usize] {
                    new_body.push(id);
                }
                if let Some(&fused_id) = insert_at.get(&pos) {
                    new_body.push(fused_id);
                }
            }
            self.blocks[b].body = new_body;
        }

        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::{Attr, Rmw, Term};
    use crate::emit::bitcode::opt::{ALL, BOUNDED_BIAS, MODULE, RAW_STORE_FUSE};

    struct TestEnv {
        m: Module,
        entry: usize,
        uav: V,
        uav2: V,
        raw_store_i32: V,
        raw_store_f32: V,
        raw_load_i32: V,
        typed_store_i32: V,
        tid_fn: V,
        barrier_fn: V,
        discard_fn: V,
        atomic_fn: V,
        wave_fn: V,
        umin_fn: V,
    }

    fn make_env() -> TestEnv {
        let mut m = Module::default();
        let void = m.void();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let i8p = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![i8p]);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let res_ret_i32 = m.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);

        let f_heap = m.declare(
            "dx.op.createHandleFromHeap",
            handle_ty,
            &[i32t, i32t, i1t, i1t],
            Some(Attr::ReadNone),
        );
        let f_annot = m.declare(
            "dx.op.annotateHandle",
            handle_ty,
            &[i32t, handle_ty, props_ty],
            Some(Attr::ReadNone),
        );
        let raw_store_i32 = m.declare(
            "dx.op.rawBufferStore.i32",
            void,
            &[i32t, handle_ty, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t],
            Some(Attr::NoUnwind),
        );
        let raw_store_f32 = m.declare(
            "dx.op.rawBufferStore.f32",
            void,
            &[i32t, handle_ty, i32t, i32t, f32t, f32t, f32t, f32t, i8t, i32t],
            Some(Attr::NoUnwind),
        );
        let raw_load_i32 = m.declare(
            "dx.op.rawBufferLoad.i32",
            res_ret_i32,
            &[i32t, handle_ty, i32t, i32t, i8t, i32t],
            Some(Attr::ReadOnly),
        );
        let typed_store_i32 = m.declare(
            "dx.op.bufferStore.i32",
            void,
            &[i32t, handle_ty, i32t, i32t, i32t, i32t, i32t, i32t, i8t],
            Some(Attr::NoUnwind),
        );
        let tid_fn = m.declare("dx.op.threadId.i32", i32t, &[i32t, i32t], Some(Attr::ReadNone));
        let barrier_fn = m.declare("dx.op.barrier", void, &[i32t, i32t], Some(Attr::NoDuplicate));
        let discard_fn = m.declare("dx.op.discard", void, &[i32t, i1t], Some(Attr::NoUnwind));
        let atomic_fn = m.declare(
            "dx.op.atomicBinOp.i32",
            i32t,
            &[i32t, handle_ty, i32t, i32t, i32t, i32t, i32t],
            Some(Attr::NoUnwind),
        );
        let wave_fn = m.declare("dx.op.waveGetLaneIndex", i32t, &[i32t], Some(Attr::ReadNone));
        let umin_fn = m.declare("dx.op.binary.i32", i32t, &[i32t, i32t, i32t], Some(Attr::ReadNone));

        let entry = m.new_block();
        let op218 = m.i32(218);
        let op216 = m.i32(216);
        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let f_bool = m.bool(false);
        let p_kind = m.i32(11 | 0x1000);
        let props = m.aggregate(props_ty, &[p_kind, k0]);

        let raw0 = m.call(entry, f_heap, vec![op218, k0, f_bool, f_bool]);
        let uav = m.call(entry, f_annot, vec![op216, raw0, props]);
        let raw1 = m.call(entry, f_heap, vec![op218, k1, f_bool, f_bool]);
        let uav2 = m.call(entry, f_annot, vec![op216, raw1, props]);

        TestEnv {
            m,
            entry,
            uav,
            uav2,
            raw_store_i32,
            raw_store_f32,
            raw_load_i32,
            typed_store_i32,
            tid_fn,
            barrier_fn,
            discard_fn,
            atomic_fn,
            wave_fn,
            umin_fn,
        }
    }

    fn emit_store_i32(m: &mut Module, f: V, blk: usize, h: V, off: V, val: V, mask: u8, align: u32) -> V {
        let op140 = m.i32(140);
        let i32t = m.int(32);
        let iu = m.undef(i32t);
        let mv = m.i8(mask);
        let av = m.i32(align);
        m.call(blk, f, vec![op140, h, off, iu, val, iu, iu, iu, mv, av])
    }

    fn emit_store_f32(m: &mut Module, f: V, blk: usize, h: V, off: V, val: V, mask: u8, align: u32) -> V {
        let op140 = m.i32(140);
        let i32t = m.int(32);
        let f32t = m.float();
        let iu = m.undef(i32t);
        let fu = m.undef(f32t);
        let mv = m.i8(mask);
        let av = m.i32(align);
        m.call(blk, f, vec![op140, h, off, iu, val, fu, fu, fu, mv, av])
    }

    fn raw_stores_in(m: &Module, blk: usize) -> Vec<(u8, u32, V, [V; 4])> {
        let mut out = Vec::new();
        for &id in &m.blocks[blk].body {
            if let Op::Call(f, args) = &m.insts[id as usize].op
                && (m.funcs[*f as usize].name == "dx.op.rawBufferStore.i32"
                    || m.funcs[*f as usize].name == "dx.op.rawBufferStore.f32")
            {
                let mask = m.int_k(args[8]).unwrap().1 as u8;
                let align = m.int_k(args[9]).unwrap().1 as u32;
                out.push((mask, align, args[2], [args[4], args[5], args[6], args[7]]));
            }
        }
        out
    }

    #[test]
    fn store_fuse_combines_2_3_4_consecutive_i32_and_f32_with_align4() {
        // 1. 4 consecutive scalar i32 stores (with value computed between stores, and align=16 input -> align=4 output).
        let mut e = make_env();
        let op93 = e.m.i32(93);
        let k0 = e.m.i32(0);
        let tid = e.m.call(e.entry, e.tid_fn, vec![op93, k0]);
        let mask_lo = e.m.i32(0x3ff);
        let bounded = e.m.bin(e.entry, Bin::And, tid, mask_lo);
        let k4 = e.m.i32(4);
        let base = e.m.bin(e.entry, Bin::Shl, bounded, k4);
        let k8 = e.m.i32(8);
        let k12 = e.m.i32(12);
        let off1 = e.m.bin(e.entry, Bin::Add, base, k4);
        let off2 = e.m.bin(e.entry, Bin::Add, base, k8);
        let off3 = e.m.bin(e.entry, Bin::Add, base, k12);
        let v0 = e.m.i32(10);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, base, v0, 1, 16);
        let v1 = e.m.bin(e.entry, Bin::Add, tid, k4); // computed AFTER store 0!
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, off1, v1, 1, 16);
        let v2 = e.m.bin(e.entry, Bin::Xor, tid, k8);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, off2, v2, 1, 4);
        let v3 = e.m.bin(e.entry, Bin::Or, tid, k12);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, off3, v3, 1, 4);
        e.m.terminate(e.entry, Term::Ret);

        let effects = e.m.effects();
        let stats = e.m.fuse_raw_stores(&effects, None);
        assert_eq!(stats.fused_groups, 1);
        assert_eq!(stats.stores_eliminated, 3);
        let stores = raw_stores_in(&e.m, e.entry);
        assert_eq!(stores.len(), 1);
        assert_eq!(stores[0].0, 15, "mask must be 15");
        assert_eq!(stores[0].1, 4, "alignment MUST stay 4, never 16");
        assert_eq!(stores[0].2, base);
        assert_eq!(stores[0].3, [v0, v1, v2, v3]);
        e.m.assert_ssa_dominance();
        let _ = e.m.write();

        // 2. 3 out-of-order consecutive f32 stores -> mask = 7, align = 4.
        let mut e2 = make_env();
        let f0 = e2.m.f32(1.0f32.to_bits());
        let f1 = e2.m.f32(2.0f32.to_bits());
        let f2 = e2.m.f32(3.0f32.to_bits());
        let o0 = e2.m.i32(16);
        let o1 = e2.m.i32(20);
        let o2 = e2.m.i32(24);
        emit_store_f32(&mut e2.m, e2.raw_store_f32, e2.entry, e2.uav, o2, f2, 1, 4);
        emit_store_f32(&mut e2.m, e2.raw_store_f32, e2.entry, e2.uav, o0, f0, 1, 4);
        emit_store_f32(&mut e2.m, e2.raw_store_f32, e2.entry, e2.uav, o1, f1, 1, 4);
        e2.m.terminate(e2.entry, Term::Ret);
        let eff2 = e2.m.effects();
        let st2 = e2.m.fuse_raw_stores(&eff2, None);
        assert_eq!(st2.fused_groups, 1);
        assert_eq!(st2.stores_eliminated, 2);
        let s2 = raw_stores_in(&e2.m, e2.entry);
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].0, 7);
        assert_eq!(s2[0].1, 4);
        assert_eq!(s2[0].2, o0);
        assert_eq!(s2[0].3[0..3], [f0, f1, f2]);
        let _ = e2.m.write();
    }

    #[test]
    fn store_fuse_vetoes_intervening_load_store_atomic_barrier_and_effectful_call() {
        for kind in 0..7u8 {
            let mut e = make_env();
            let i32t = e.m.int(32);
            let iu = e.m.undef(i32t);
            let k0 = e.m.i32(0);
            let k4 = e.m.i32(4);
            let k1 = e.m.i32(1);
            let k9 = e.m.i32(9);
            let m1 = e.m.i8(1);
            let arr = e.m.array(4, i32t);
            let lds = e.m.global("lds", arr, 3);
            let ptr = e.m.element(e.entry, lds, k0);
            emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
            match kind {
                0 => {
                    let op139 = e.m.i32(139);
                    e.m.call(e.entry, e.raw_load_i32, vec![op139, e.uav2, k0, iu, m1, k4]);
                }
                1 => {
                    e.m.load(e.entry, ptr);
                }
                2 => {
                    emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav2, k0, k1, 1, 4);
                }
                3 => {
                    e.m.store(e.entry, ptr, k1);
                }
                4 => {
                    let op78 = e.m.i32(78);
                    e.m.call(e.entry, e.atomic_fn, vec![op78, e.uav, k0, k0, iu, iu, k1]);
                    e.m.atomic(e.entry, Rmw::Add, ptr, k1);
                }
                5 => {
                    let op80 = e.m.i32(80);
                    e.m.call(e.entry, e.barrier_fn, vec![op80, k9]);
                }
                _ => {
                    let op82 = e.m.i32(82);
                    let op111 = e.m.i32(111);
                    let t = e.m.bool(false);
                    e.m.call(e.entry, e.discard_fn, vec![op82, t]);
                    e.m.call(e.entry, e.wave_fn, vec![op111]);
                }
            }
            emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k4, k1, 1, 4);
            e.m.terminate(e.entry, Term::Ret);
            let eff = e.m.effects();
            let stats = e.m.fuse_raw_stores(&eff, None);
            assert_eq!(stats.fused_groups, 0, "hazard kind {kind} must veto fusion");
        }
    }

    #[test]
    fn store_fuse_vetoes_overlap_duplicate_non_adjacent_and_wraparound() {
        // 1. Duplicate offset (0, 0)
        let mut e = make_env();
        let k0 = e.m.i32(0);
        let k1 = e.m.i32(1);
        let k2 = e.m.i32(2);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k2, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 2. Overlapping sub-dword offset (0, 2, 4) -> must NOT fuse (0, 4) across 2!
        let mut e = make_env();
        let k0 = e.m.i32(0);
        let k2 = e.m.i32(2);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k2, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k4, k1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 3. Non-adjacent offsets (0, 8)
        let mut e = make_env();
        let k0 = e.m.i32(0);
        let k8 = e.m.i32(8);
        let k1 = e.m.i32(1);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k8, k1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 4. Wraparound B = 0xfffffffc:
        //    (a) constant 0xfffffffc and 0
        let mut e = make_env();
        let kwrap = e.m.i32(0xffff_fffc);
        let k0 = e.m.i32(0);
        let k1 = e.m.i32(1);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, kwrap, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        //    (b) dynamic B with known_u32_max == 0xfffffffc (e.g. `tid & 0xfffffffc`): B + 4 can wrap to 0!
        let mut e = make_env();
        let op93 = e.m.i32(93);
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        let kmask = e.m.i32(0xffff_fffc);
        let tid = e.m.call(e.entry, e.tid_fn, vec![op93, k0]);
        let b_aligned = e.m.bin(e.entry, Bin::And, tid, kmask);
        let b_plus4 = e.m.bin(e.entry, Bin::Add, b_aligned, k4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, b_aligned, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, b_plus4, k1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        //    (c) completely unbounded dynamic B (`tid` directly): B could be 0xfffffffc!
        let mut e = make_env();
        let op93 = e.m.i32(93);
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        let tid = e.m.call(e.entry, e.tid_fn, vec![op93, k0]);
        let tid4 = e.m.bin(e.entry, Bin::Add, tid, k4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, tid, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, tid4, k1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);
    }

    #[test]
    fn store_fuse_vetoes_mismatched_handles_masks_types_typed_coherent_and_non_dominating() {
        // 1. Mismatched handles
        let mut e = make_env();
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav2, k4, k1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 2. Mismatched masks (`mask=1` vs `mask=3` / `mask=2`)
        let mut e = make_env();
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k4, k1, 3, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 3. Mismatched types (`.i32` vs `.f32`)
        let mut e = make_env();
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        let f1 = e.m.f32(1.0f32.to_bits());
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, k1, 1, 4);
        emit_store_f32(&mut e.m, e.raw_store_f32, e.entry, e.uav, k4, f1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 4. Typed bufferStore (opcode 69)
        let mut e = make_env();
        let i32t = e.m.int(32);
        let iu = e.m.undef(i32t);
        let op69 = e.m.i32(69);
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        let mf = e.m.i8(15);
        e.m.call(e.entry, e.typed_store_i32, vec![op69, e.uav, k0, iu, k1, k1, k1, k1, mf]);
        e.m.call(e.entry, e.typed_store_i32, vec![op69, e.uav, k4, iu, k1, k1, k1, k1, mf]);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 5. Globally-coherent raw UAV handle (`11 | 0x1000 | 0x4000`) vetoed
        let mut e = make_env();
        let i32t = e.m.int(32);
        let i1t = e.m.int(1);
        let i8t = e.m.int(8);
        let i8p = e.m.ptr(i8t);
        let handle_ty = e.m.named_struct("dx.types.Handle", vec![i8p]);
        let props_ty = e.m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let f_heap = e.m.declare("dx.op.createHandleFromHeap", handle_ty, &[i32t, i32t, i1t, i1t], Some(Attr::ReadNone));
        let f_annot = e.m.declare("dx.op.annotateHandle", handle_ty, &[i32t, handle_ty, props_ty], Some(Attr::ReadNone));
        let op218 = e.m.i32(218);
        let op216 = e.m.i32(216);
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        let bf = e.m.bool(false);
        let gc_kind = e.m.i32(11 | 0x1000 | 0x4000);
        let gc_props = e.m.aggregate(props_ty, &[gc_kind, k0]);
        let r = e.m.call(e.entry, f_heap, vec![op218, k0, bf, bf]);
        let h_gc = e.m.call(e.entry, f_annot, vec![op216, r, gc_props]);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, h_gc, k0, k1, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, h_gc, k4, k1, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 6. Non-dominating value (defined in sibling block, referenced inside store 0)
        let mut e = make_env();
        let left = e.m.new_block();
        let right = e.m.new_block();
        let op93 = e.m.i32(93);
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        let tid = e.m.call(e.entry, e.tid_fn, vec![op93, k0]);
        let cond = e.m.cmp(e.entry, pred::NE, tid, k0);
        e.m.terminate(e.entry, Term::CondBr(cond, left, right));
        let non_dom_val = e.m.bin(left, Bin::Add, tid, k1);
        e.m.terminate(left, Term::Ret);
        emit_store_i32(&mut e.m, e.raw_store_i32, right, e.uav, k0, non_dom_val, 1, 4);
        emit_store_i32(&mut e.m, e.raw_store_i32, right, e.uav, k4, k1, 1, 4);
        e.m.terminate(right, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);

        // 7. Exceeding RAW_FUSE_MAX_WINDOW (> 64 instructions apart) vetoed
        let mut e = make_env();
        let op93 = e.m.i32(93);
        let k0 = e.m.i32(0);
        let k4 = e.m.i32(4);
        let k1 = e.m.i32(1);
        let mut acc = e.m.call(e.entry, e.tid_fn, vec![op93, k0]);
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k0, acc, 1, 4);
        for _ in 0..=RAW_FUSE_MAX_WINDOW {
            acc = e.m.bin(e.entry, Bin::Add, acc, k1);
        }
        emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, k4, acc, 1, 4);
        e.m.terminate(e.entry, Term::Ret);
        let eff = e.m.effects();
        assert_eq!(e.m.fuse_raw_stores(&eff, None).fused_groups, 0);
    }

    #[test]
    fn store_fuse_excluded_from_module_and_all_passes() {
        assert_eq!(MODULE & RAW_STORE_FUSE, 0);
        assert_eq!(ALL & RAW_STORE_FUSE, 0);
        assert_eq!(ALL & BOUNDED_BIAS, 0);

        let build = || {
            let mut e = make_env();
            let k0 = e.m.i32(0);
            let k4 = e.m.i32(4);
            let k1 = e.m.i32(1);
            let k2 = e.m.i32(2);
            let op40 = e.m.i32(40);
            let lim = e.m.i32(0x7fff_ffc0);
            let c0 = e.m.call(e.entry, e.umin_fn, vec![op40, k0, lim]);
            let c4 = e.m.call(e.entry, e.umin_fn, vec![op40, k4, lim]);
            emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, c0, k1, 1, 4);
            emit_store_i32(&mut e.m, e.raw_store_i32, e.entry, e.uav, c4, k2, 1, 4);
            e.m.terminate(e.entry, Term::Ret);
            e
        };

        let mut e_all = build();
        e_all.m.optimise(ALL);
        assert_eq!(raw_stores_in(&e_all.m, e_all.entry).len(), 2);

        let mut e_fused = build();
        e_fused.m.optimise(ALL | RAW_STORE_FUSE);
        let stores = raw_stores_in(&e_fused.m, e_fused.entry);
        assert_eq!(stores.len(), 1);
        assert_eq!(stores[0].0, 3);
        assert_eq!(stores[0].1, 4);
        assert_ne!(e_all.m.write(), e_fused.m.write());
    }
}
