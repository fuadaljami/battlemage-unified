//! Constant-slot sparse LDS compaction (`INTEL_LDS_COMPACT`).
//!
//! Adapted under `ASTRA_GATE2_CACHE_FULL.md` (`T4 residual write-only / constant LDS`,
//! lines 19 & 106–116):
//! - Runs ONLY on compute shaders (`!pixel && mesh.is_none() && threads.is_some()`)
//!   with zero synthetic LDS scratch (`!lds_synthetic`: excludes mesh, `pair_lanes`,
//!   wave64 exchange/batch/halves/gone_slot, and rayquery synthetic LDS).
//! - Matches ONLY a sole uninitialized `addrspace(3)` `[N x i32]` global array where
//!   EVERY user across ALL blocks (reachable and unreachable) is a direct two-index
//!   constant in-bounds `Gep(arr, global, [0, k])` feeding plain `i32` `Load`/`Store`.
//! - Hard vetoes (bails completely unchanged on ANY match):
//!   - 0 or >1 `addrspace(3)` globals, initialized global, or non-`[N x i32]` type
//!   - Any metadata reference to the global
//!   - Any unpruned unreachable user of the global or its GEPs
//!   - Any dynamic GEP index, out-of-bounds index, or non-zero first GEP index
//!   - Any `AtomicRmw` or `CmpXchg`
//!   - Any subword RMW / pointer `Cast` (`Bitcast` to `i8*`/`i16*`, etc.) / chained GEP
//!   - Any pointer escape (`Phi`, `Select`, `Call`, storing pointer, terminator use)
//! - Preserves EVERY `dx.op.barrier` untouched.
//! - Treats any guard redirecting an idle read to slot 0 as a real read (slot 0 retained).
//! - Strips unobserved write-only constant slots (and the whole array if 0 slots are read),
//!   remaps retained read slots to their dense rank in sorted order, and atomically rebuilds
//!   the global array type, global pointer type, GEP types/indices, `Shader.lds`, and
//!   `Shader.lds_dwords`. Never invents a compute PSV byte field.

use super::super::{MdDef, Module, Op, Term, TypeDef, V, for_each_operand};
use super::map_operands;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LdsCompactResult {
    pub orig_dwords: u32,
    pub new_dwords: u32,
    pub stores_stripped: usize,
    pub new_global: Option<V>,
}

impl Module {
    /// Compacts or strips a sole uninitialized `addrspace(3)` `[N x i32]` global
    /// when every user is a direct constant in-bounds two-index GEP feeding plain
    /// `i32` `Load`/`Store`. Returns `None` if ineligible or already dense with no
    /// unobserved writes (leaving the module byte-for-byte unchanged).
    pub(crate) fn compact_constant_lds(&mut self, run_dce: bool) -> Option<LdsCompactResult> {
        if self.blocks.is_empty() || self.globals.is_empty() {
            return None;
        }

        // 1. Require a sole uninitialized addrspace(3) `[orig_len x i32]` global.
        let mut as3_gid: Option<usize> = None;
        for (i, g) in self.globals.iter().enumerate() {
            if g.space == 3 {
                if as3_gid.is_some() {
                    return None;
                }
                as3_gid = Some(i);
            }
        }
        let gid = as3_gid?;
        let g = &self.globals[gid];
        if g.init.is_some() {
            return None;
        }
        let arr_ty = g.ty;
        let TypeDef::Array(orig_len, elem_ty) = self.types[arr_ty.0 as usize] else {
            return None;
        };
        if orig_len == 0 || self.types[elem_ty.0 as usize] != TypeDef::Int(32) {
            return None;
        }
        if self.types[g.ptr.0 as usize] != TypeDef::Ptr(arr_ty, 3) {
            return None;
        }
        let g_val = V::Global(gid as u32);

        // Reject if any metadata node references this global.
        for md in &self.mds {
            if let MdDef::Value(_, v) = md
                && *v == g_val
            {
                return None;
            }
        }

        let reached = self.reached();
        let n_insts = self.insts.len();

        // 2. Validate EVERY user of `g_val` across ALL blocks (reachable + unreachable).
        //    Only direct two-index constant in-bounds GEP `[0, k]` yielding `i32 addrspace(3)*`
        //    in reachable blocks is permitted.
        let mut gep_slot: Vec<Option<u32>> = vec![None; n_insts];
        let mut gep_ids: Vec<(usize, u32, u32)> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            for &phi_id in &blk.phis {
                let mut uses_g = false;
                for_each_operand(&self.insts[phi_id as usize].op, |v| {
                    if v == g_val {
                        uses_g = true;
                    }
                });
                if uses_g {
                    return None;
                }
            }
            for &id in &blk.body {
                let mut uses_g = false;
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if v == g_val {
                        uses_g = true;
                    }
                });
                if !uses_g {
                    continue;
                }
                // Unpruned unreachable user -> bail unchanged.
                if !reached[b] {
                    return None;
                }
                let inst = &self.insts[id as usize];
                let Op::Gep(gep_arr_ty, ptr, idx) = &inst.op else {
                    return None;
                };
                if *gep_arr_ty != arr_ty || *ptr != g_val || idx.len() != 2 {
                    return None;
                }
                if self.types[inst.ty.0 as usize] != TypeDef::Ptr(elem_ty, 3) {
                    return None;
                }
                if self.int_k(idx[0]) != Some((32, 0)) {
                    return None;
                }
                let Some((32, slot_u64)) = self.int_k(idx[1]) else {
                    return None;
                };
                if slot_u64 >= u64::from(orig_len) {
                    return None;
                }
                let slot = slot_u64 as u32;
                gep_slot[id as usize] = Some(slot);
                gep_ids.push((b, id, slot));
            }
            if let Some(Term::CondBr(c, ..)) = blk.term
                && c == g_val
            {
                return None;
            }
        }

        // 3. Validate EVERY user of every GEP across ALL blocks (reachable + unreachable).
        //    Only plain `i32` Load or plain `i32` Store (pointer in slot 0, never value)
        //    in reachable blocks is permitted. Atomics, CmpXchg, pointer bitcasts/subword
        //    casts, chained GEPs, phis, selects, and calls all bail unchanged.
        let mut read_slots: Vec<u32> = Vec::new();
        let mut stores: Vec<(usize, u32, u32)> = Vec::new(); // (block, store_id, slot)
        for (b, blk) in self.blocks.iter().enumerate() {
            for &phi_id in &blk.phis {
                let mut uses_gep = false;
                for_each_operand(&self.insts[phi_id as usize].op, |v| {
                    if let V::Inst(src) = v
                        && gep_slot[src as usize].is_some()
                    {
                        uses_gep = true;
                    }
                });
                if uses_gep {
                    return None;
                }
            }
            for &uid in &blk.body {
                let mut referenced_gep: Option<(u32, u32)> = None;
                let mut ref_count = 0usize;
                for_each_operand(&self.insts[uid as usize].op, |v| {
                    if let V::Inst(src) = v
                        && let Some(slot) = gep_slot[src as usize]
                    {
                        referenced_gep = Some((src, slot));
                        ref_count += 1;
                    }
                });
                let Some((gep_id, slot)) = referenced_gep else {
                    continue;
                };
                if !reached[b] || ref_count != 1 {
                    return None;
                }
                let inst = &self.insts[uid as usize];
                match inst.op {
                    Op::Load(p) if p == V::Inst(gep_id) && inst.ty == elem_ty => {
                        read_slots.push(slot);
                    }
                    Op::Store(p, val)
                        if p == V::Inst(gep_id)
                            && val != V::Inst(gep_id)
                            && self.type_of(val) == elem_ty =>
                    {
                        stores.push((b, uid, slot));
                    }
                    _ => return None,
                }
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = blk.term
                && gep_slot[c as usize].is_some()
            {
                return None;
            }
        }

        read_slots.sort_unstable();
        read_slots.dedup();
        let new_len = read_slots.len() as u32;

        // Count unobserved write-only stores (to slots with no Load anywhere).
        let unobserved_stores: Vec<(usize, u32)> = stores
            .iter()
            .filter_map(|&(b, sid, slot)| {
                read_slots.binary_search(&slot).is_err().then_some((b, sid))
            })
            .collect();
        let dead_geps: Vec<(usize, u32)> = gep_ids
            .iter()
            .filter_map(|&(b, id, slot)| {
                read_slots.binary_search(&slot).is_err().then_some((b, id))
            })
            .collect();

        if new_len == orig_len && unobserved_stores.is_empty() && dead_geps.is_empty() {
            return None;
        }

        // 4. Atomic mutation: strip unobserved stores/GEPs and either strip the global
        //    completely (`new_len == 0`) or rebuild `[new_len x i32]` + remap every
        //    retained GEP's type and dense rank index. Barriers are NEVER touched.
        let mut drop_inst = vec![false; n_insts];
        for &(_, sid) in &unobserved_stores {
            drop_inst[sid as usize] = true;
        }
        for &(_, gid_inst) in &dead_geps {
            drop_inst[gid_inst as usize] = true;
        }
        if !unobserved_stores.is_empty() || !dead_geps.is_empty() {
            for blk in &mut self.blocks {
                blk.body
                    .retain(|&id| (id as usize) >= drop_inst.len() || !drop_inst[id as usize]);
            }
        }

        if new_len == 0 {
            // Whole-array strip: remove the sole AS3 global and renumber higher globals.
            self.globals.remove(gid);
            let removed = gid as u32;
            let renumber = |v: V| match v {
                V::Global(g) if g > removed => V::Global(g - 1),
                other => other,
            };
            for inst in &mut self.insts {
                map_operands(&mut inst.op, renumber);
            }
            for md in &mut self.mds {
                if let MdDef::Value(_, v) = md {
                    *v = renumber(*v);
                }
            }
        } else if new_len < orig_len {
            let new_arr_ty = self.array(new_len, elem_ty);
            let new_ptr_ty = self.ptr_in(new_arr_ty, 3);
            self.globals[gid].ty = new_arr_ty;
            self.globals[gid].ptr = new_ptr_ty;

            for &(_, gep_id, old_slot) in &gep_ids {
                let Ok(rank) = read_slots.binary_search(&old_slot) else {
                    continue;
                };
                let new_idx = self.i32(rank as u32);
                if let Op::Gep(gep_ty, _, idx) = &mut self.insts[gep_id as usize].op {
                    *gep_ty = new_arr_ty;
                    idx[1] = new_idx;
                }
            }
        }

        let stores_stripped = unobserved_stores.len();
        if stores_stripped > 0 && run_dce {
            let effects = self.effects();
            self.drop_dead_insts(&effects);
            self.drop_unused_functions();
            self.drop_unused_tables();
        }

        let new_global = if new_len == 0 {
            None
        } else {
            self.globals
                .iter()
                .position(|g| g.space == 3 && g.init.is_none())
                .map(|i| V::Global(i as u32))
        };

        Some(LdsCompactResult {
            orig_dwords: orig_len,
            new_dwords: new_len,
            stores_stripped,
            new_global,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::{Attr, Bin, Cast, Rmw, pred};
    use crate::emit::lower::{INTEL_LDS_COMPACT, TEST_INTEL_FORMS};
    use crate::emit::shader::{Mesh, Shader};

    fn make_cs_shader(lds_dwords: u32) -> Shader {
        let mut s = Shader::new(false);
        s.threads = Some([64, 1, 1]);
        s.lds_dwords = lds_dwords;
        s
    }

    fn as3_array_len(m: &Module) -> Option<u32> {
        m.globals.iter().find_map(|g| {
            (g.space == 3 && g.init.is_none()).then(|| match m.types[g.ty.0 as usize] {
                TypeDef::Array(n, _) => n,
                _ => panic!("expected array global"),
            })
        })
    }

    fn barrier_count(m: &Module) -> usize {
        m.blocks
            .iter()
            .flat_map(|b| b.body.iter())
            .filter(|&&id| {
                matches!(
                    &m.insts[id as usize].op,
                    Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.barrier"
                )
            })
            .count()
    }

    fn lds_gep_indices(m: &Module) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for blk in &m.blocks {
            for &id in &blk.body {
                if let Op::Gep(ty, V::Global(g), idx) = &m.insts[id as usize].op
                    && m.globals[*g as usize].space == 3
                {
                    let TypeDef::Array(arr_n, _) = m.types[ty.0 as usize] else {
                        panic!("expected array type in GEP");
                    };
                    let k = m.int_k(idx[1]).unwrap().1 as u32;
                    out.push((arr_n, k));
                }
            }
        }
        out
    }

    #[test]
    fn lds_compact_remaps_sparse_slots_strips_unobserved_writes_and_preserves_barriers() {
        let mut s = make_cs_shader(512);
        let lds = s.lds();
        let void = s.t.void;
        let i32t = s.t.i32;
        let b = s.entry;
        let k0 = s.m.i32(0);
        let k50 = s.m.i32(50);
        let k128 = s.m.i32(128);
        let k256 = s.m.i32(256);
        let k9 = s.m.i32(9);
        let tid = s.op(b, "threadId.i32", Attr::ReadNone, i32t, 93, &[k0]);
        let dead_val = s.m.bin(b, Bin::Xor, tid, k50);

        // Write sparse slots 0, 50 (unobserved!), 128, 256
        let p0 = s.m.element(b, lds, k0);
        let p50 = s.m.element(b, lds, k50);
        let p128 = s.m.element(b, lds, k128);
        let p256 = s.m.element(b, lds, k256);
        s.m.store(b, p0, tid);
        s.m.store(b, p50, dead_val);
        s.m.store(b, p128, tid);
        s.m.store(b, p256, tid);
        s.op(b, "barrier", Attr::NoDuplicate, void, 80, &[k9]);

        // Read slots 0, 128, 256 (plus an idle-read guard redirecting to slot 0 counts as real read!)
        let r0 = s.m.load(b, p0);
        let r128 = s.m.load(b, p128);
        let r256 = s.m.load(b, p256);
        let sum = s.m.bin(b, Bin::Add, r0, r128);
        let sum = s.m.bin(b, Bin::Add, sum, r256);
        let uav = s.root_uav_handle(0);
        let iu = s.m.undef(i32t);
        let m1 = s.m.i8(1);
        let k4 = s.m.i32(4);
        s.op(b, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[uav, k0, iu, sum, iu, iu, iu, m1, k4]);
        s.m.terminate(b, Term::Ret);

        let res = s.m.compact_constant_lds(true).expect("should compact");
        assert_eq!(res.orig_dwords, 512);
        assert_eq!(res.new_dwords, 3);
        assert_eq!(res.stores_stripped, 1);
        assert_eq!(as3_array_len(&s.m), Some(3));
        assert_eq!(barrier_count(&s.m), 1, "barrier MUST remain untouched");
        let geps = lds_gep_indices(&s.m);
        assert_eq!(geps, vec![(3, 0), (3, 1), (3, 2)]);
        let _ = s.m.write();
    }

    #[test]
    fn lds_compact_strips_whole_array_when_all_writes_unobserved_and_preserves_const_tables() {
        let mut s = make_cs_shader(256);
        let lds = s.lds();
        // Add an unrelated constant global AFTER `lds` to test global renumbering!
        let i32t = s.t.i32;
        let void = s.t.void;
        let tbl_ty = s.m.array(2, i32t);
        let c11 = s.m.i32(11);
        let c22 = s.m.i32(22);
        let agg = s.m.aggregate(tbl_ty, &[c11, c22]);
        let tbl = s.m.constant_global("const_tbl", agg);
        let b = s.entry;
        let k0 = s.m.i32(0);
        let k1 = s.m.i32(1);
        let k9 = s.m.i32(9);
        let k64 = s.m.i32(64);
        let p64 = s.m.element(b, lds, k64);
        s.m.store(b, p64, c11);
        s.op(b, "barrier", Attr::NoDuplicate, void, 80, &[k9]);
        // Read from constant table and store to UAV so `tbl` stays live and must be renumbered 1 -> 0.
        let tp = s.m.element(b, tbl, k1);
        let tv = s.m.load(b, tp);
        let uav = s.root_uav_handle(0);
        let iu = s.m.undef(i32t);
        let m1 = s.m.i8(1);
        let k4 = s.m.i32(4);
        s.op(b, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[uav, k0, iu, tv, iu, iu, iu, m1, k4]);
        s.m.terminate(b, Term::Ret);

        let res = s.m.compact_constant_lds(true).expect("should strip whole array");
        assert_eq!(res.orig_dwords, 256);
        assert_eq!(res.new_dwords, 0);
        assert_eq!(res.stores_stripped, 1);
        assert_eq!(res.new_global, None);
        assert_eq!(as3_array_len(&s.m), None);
        assert_eq!(s.m.globals.len(), 1, "constant table must survive");
        assert_eq!(s.m.globals[0].name, "const_tbl");
        assert_eq!(barrier_count(&s.m), 1, "barrier MUST stay intact");
        let _ = s.m.write();
    }

    #[test]
    fn lds_compact_vetoes_dynamic_index_atomic_escape_phi_subword_and_unreachable() {
        // 1. Dynamic index veto
        {
            let mut s = make_cs_shader(64);
            let lds = s.lds();
            let b = s.entry;
            let k0 = s.m.i32(0);
            let i32t = s.t.i32;
            let tid = s.op(b, "threadId.i32", Attr::ReadNone, i32t, 93, &[k0]);
            let p = s.m.element(b, lds, tid);
            s.m.store(b, p, k0);
            s.m.terminate(b, Term::Ret);
            assert!(s.m.compact_constant_lds(false).is_none());
            assert_eq!(as3_array_len(&s.m), Some(64));
        }

        // 2. AtomicRmw veto
        {
            let mut s = make_cs_shader(64);
            let lds = s.lds();
            let b = s.entry;
            let k0 = s.m.i32(0);
            let k1 = s.m.i32(1);
            let p = s.m.element(b, lds, k0);
            s.m.atomic(b, Rmw::Add, p, k1);
            s.m.terminate(b, Term::Ret);
            assert!(s.m.compact_constant_lds(false).is_none());
            assert_eq!(as3_array_len(&s.m), Some(64));
        }

        // 3. CmpXchg veto
        {
            let mut s = make_cs_shader(64);
            let lds = s.lds();
            let b = s.entry;
            let k0 = s.m.i32(0);
            let k1 = s.m.i32(1);
            let p = s.m.element(b, lds, k0);
            s.m.cmpxchg(b, p, k0, k1);
            s.m.terminate(b, Term::Ret);
            assert!(s.m.compact_constant_lds(false).is_none());
        }

        // 4. Escaped pointer via PHI veto
        {
            let mut s = make_cs_shader(64);
            let lds = s.lds();
            let b0 = s.entry;
            let b1 = s.m.new_block();
            let b2 = s.m.new_block();
            let join = s.m.new_block();
            let k0 = s.m.i32(0);
            let k4 = s.m.i32(4);
            let i32t = s.t.i32;
            let tid = s.op(b0, "threadId.i32", Attr::ReadNone, i32t, 93, &[k0]);
            let c = s.m.cmp(b0, pred::NE, tid, k0);
            s.m.terminate(b0, Term::CondBr(c, b1, b2));
            let p1 = s.m.element(b1, lds, k0);
            s.m.terminate(b1, Term::Br(join));
            let p2 = s.m.element(b2, lds, k4);
            s.m.terminate(b2, Term::Br(join));
            let ptr_ty = s.m.ptr_in(i32t, 3);
            let phi = s.m.phi(join, ptr_ty);
            s.m.set_phi(phi, vec![(p1, b1), (p2, b2)]);
            s.m.store(join, phi, k0);
            s.m.terminate(join, Term::Ret);
            assert!(s.m.compact_constant_lds(false).is_none());
        }

        // 5. Subword RMW / pointer bitcast veto (`i32 addrspace(3)*` -> `i16 addrspace(3)*`)
        {
            let mut s = make_cs_shader(64);
            let lds = s.lds();
            let b = s.entry;
            let k0 = s.m.i32(0);
            let i16t = s.m.int(16);
            let i16p = s.m.ptr_in(i16t, 3);
            let p = s.m.element(b, lds, k0);
            let sub = s.m.cast(b, Cast::Bitcast, p, i16p);
            let _ = s.m.load(b, sub);
            s.m.terminate(b, Term::Ret);
            assert!(s.m.compact_constant_lds(false).is_none());
        }

        // 6. Unpruned unreachable user veto
        {
            let mut s = make_cs_shader(64);
            let lds = s.lds();
            let b = s.entry;
            let dead = s.m.new_block();
            let k0 = s.m.i32(0);
            let p0 = s.m.element(b, lds, k0);
            s.m.store(b, p0, k0);
            s.m.terminate(b, Term::Ret);
            // Unreachable block accesses LDS -> must bail unchanged!
            let pd = s.m.element(dead, lds, k0);
            let _ = s.m.load(dead, pd);
            s.m.terminate(dead, Term::Ret);
            assert!(s.m.compact_constant_lds(false).is_none());
        }
    }

    #[test]
    fn lds_compact_excludes_mesh_pixel_synthetic_and_non_intel() {
        struct FormsGuard(Option<u32>);
        impl FormsGuard {
            fn set(v: Option<u32>) -> Self {
                let prev = TEST_INTEL_FORMS.replace(v);
                Self(prev)
            }
        }
        impl Drop for FormsGuard {
            fn drop(&mut self) {
                TEST_INTEL_FORMS.set(self.0);
            }
        }

        let build = |pixel: bool, synthetic: bool| {
            let mut s = Shader::new(pixel);
            if !pixel {
                s.threads = Some([64, 1, 1]);
            }
            s.lds_dwords = 128;
            s.lds_synthetic = synthetic;
            let lds = s.lds();
            let b = s.entry;
            let k0 = s.m.i32(0);
            let k64 = s.m.i32(64);
            let k1 = s.m.i32(1);
            let p0 = s.m.element(b, lds, k0);
            let p64 = s.m.element(b, lds, k64);
            s.m.store(b, p0, k1);
            s.m.store(b, p64, k1);
            let r0 = s.m.load(b, p0);
            let r64 = s.m.load(b, p64);
            let sum = s.m.bin(b, Bin::Add, r0, r64);
            let uav = s.root_uav_handle(0);
            let i32t = s.t.i32;
            let void = s.t.void;
            let iu = s.m.undef(i32t);
            let m1 = s.m.i8(1);
            let k4 = s.m.i32(4);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &[uav, k0, iu, sum, iu, iu, iu, m1, k4]);
            s.m.terminate(b, Term::Ret);
            s
        };

        // 1. Non-Intel (`intel_forms == 0`): 0-delta (no compaction)
        let bytes_non_intel = {
            let _g = FormsGuard::set(Some(0));
            build(false, false).finish()
        };
        let bytes_intel = {
            let _g = FormsGuard::set(Some(INTEL_LDS_COMPACT));
            build(false, false).finish()
        };
        assert_ne!(
            bytes_non_intel, bytes_intel,
            "INTEL_LDS_COMPACT must compact on Intel compute shader"
        );

        // 2. Synthetic scratch (`lds_synthetic == true`, e.g. lane-pair / wave64 exchange): untouched!
        let bytes_synth_off = {
            let _g = FormsGuard::set(Some(0));
            build(false, true).finish()
        };
        let bytes_synth_on = {
            let _g = FormsGuard::set(Some(INTEL_LDS_COMPACT));
            build(false, true).finish()
        };
        assert_eq!(
            bytes_synth_off, bytes_synth_on,
            "synthetic LDS scratch (lane-pair/exchange) must never be compacted"
        );

        // 3. Pixel shader (`pixel == true`): untouched!
        let bytes_ps_off = {
            let _g = FormsGuard::set(Some(0));
            build(true, false).finish()
        };
        let bytes_ps_on = {
            let _g = FormsGuard::set(Some(INTEL_LDS_COMPACT));
            build(true, false).finish()
        };
        assert_eq!(
            bytes_ps_off, bytes_ps_on,
            "pixel shaders must never run compute LDS compaction"
        );

        // 4. Mesh shader (`mesh.is_some()`): untouched!
        let build_mesh = || {
            let mut s = build(false, false);
            s.mesh = Some(Mesh {
                max_vertices: 64,
                max_primitives: 64,
                topology: 2,
            });
            s
        };
        let bytes_ms_off = {
            let _g = FormsGuard::set(Some(0));
            build_mesh().finish()
        };
        let bytes_ms_on = {
            let _g = FormsGuard::set(Some(INTEL_LDS_COMPACT));
            build_mesh().finish()
        };
        assert_eq!(
            bytes_ms_off, bytes_ms_on,
            "mesh shaders must never run compute LDS compaction"
        );
    }
}
