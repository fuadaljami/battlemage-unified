//! Total-invariant-ALU Loop-Invariant Code Motion (`ALU_LICM` / `INTEL_ALU_LICM`).
//!
//! Adapted under `ASTRA_GATE2_CACHE_FULL.md` (`Coroq LICM`, lines 26 & 152):
//! - Reducible, single-entry natural loops only (dominating backedges grouped by
//!   header; every block in the loop must be dominated by the header and free of
//!   irreducible cycles in `G \ backedges`).
//! - Hoists ONLY strictly total, pure, loop-invariant scalar ALU operations whose
//!   operands all dominate the preheader:
//!   - Integer `Add` / `Sub` / `Mul` / `And` / `Or` / `Xor` (no `nsw`/`nuw`/`exact`
//!     flags exist in `bitcode::Op::Bin`).
//!   - Integer shifts (`Shl` / `LShr` / `AShr`) ONLY when the shift amount is a
//!     proven constant strictly less than the integer bit width.
//!   - Integer comparisons (`pred::EQ..=pred::SLE` on integer operands).
//!   - `Select` on scalar integer/float data types (never handles/pointers/structs).
//!   - `ZExt` / `SExt` / `Trunc` on integer types, and `Bitcast` between scalar
//!     integer/float data types.
//! - Hard vetoes: variable or out-of-range shifts (`>= bit_width`), `UDiv`/`SDiv`/
//!   `URem`, FP-to-int and int-to-FP casts, FP arithmetic/compares, `Const::Undef`,
//!   CBVs, handles, loads, stores, atomics, wave/quad/derivative ops, barriers,
//!   all calls, irreducible loops, and non-dominating operands.
//! - Xe2 GRF pressure guard: caps newly live-across-loop dwords hoisted at
//!   `<= MAX_LOOP_LIVE_DWORDS` (8) per loop and `<= MAX_FUNC_LIVE_DWORDS` (24)
//!   per function, excluding internal intermediates whose only users are also hoisted.

use super::super::{Bin, Cast, Module, Op, Term, Ty, TypeDef, V, for_each_operand, successors};
use super::{Tree, dominates};

/// Maximum newly live-across-loop dwords hoisted per natural loop.
const MAX_LOOP_LIVE_DWORDS: u32 = 8;
/// Maximum total newly live-across-loop dwords hoisted per function.
const MAX_FUNC_LIVE_DWORDS: u32 = 24;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LicmStats {
    pub hoisted: usize,
    pub live_dwords: u32,
    pub preheaders_split: usize,
}

#[derive(Clone, Copy)]
enum User {
    Inst(u32),
    Term,
}

fn is_scalar_data(m: &Module, ty: Ty) -> bool {
    matches!(
        m.types[ty.0 as usize],
        TypeDef::Int(_) | TypeDef::Half | TypeDef::Float | TypeDef::Double
    )
}

fn dword_size(m: &Module, ty: Ty) -> u32 {
    match m.types[ty.0 as usize] {
        TypeDef::Int(bits) => bits.div_ceil(32).max(1),
        TypeDef::Half | TypeDef::Float => 1,
        TypeDef::Double => 2,
        _ => 1,
    }
}

/// Marks every reachable block that belongs to a cycle after removing all
/// dominating backedges (`u -> v` where `v` dominates `u`).
///
/// By Hecht & Ullman's reducibility theorem, a natural loop `L(h)` is free of
/// irreducible cycles iff no block of `L(h)` lies on a cycle in `G \ backedges`.
fn irreducible_nodes(m: &Module, tree: &Tree) -> Vec<bool> {
    let n = m.blocks.len();
    let mut in_cycle = vec![false; n];
    let mut index = vec![u32::MAX; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut next_index = 0u32;

    // Iterative Tarjan SCC over reachable blocks with non-backedge successors.
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    for &start in &tree.order {
        if index[start] != u32::MAX {
            continue;
        }
        index[start] = next_index;
        lowlink[start] = next_index;
        next_index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some((u, edge_i)) = call_stack.last_mut() {
            let u = *u;
            let succs = successors(m.blocks[u].term);
            if *edge_i < succs.len() {
                let v = succs[*edge_i];
                *edge_i += 1;
                if tree.idom[v] == usize::MAX || dominates(&tree.idom, v, u) {
                    continue;
                }
                if index[v] == u32::MAX {
                    index[v] = next_index;
                    lowlink[v] = next_index;
                    next_index += 1;
                    tarjan_stack.push(v);
                    on_stack[v] = true;
                    call_stack.push((v, 0));
                } else if on_stack[v] {
                    lowlink[u] = lowlink[u].min(index[v]);
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[u]);
                }
                if lowlink[u] == index[u] {
                    let mut scc = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == u {
                            break;
                        }
                    }
                    if scc.len() >= 2 {
                        for w in scc {
                            in_cycle[w] = true;
                        }
                    }
                }
            }
        }
    }
    in_cycle
}

impl Module {
    /// Whether instruction `id` is a strictly total, pure scalar ALU operation
    /// safe to hoist speculatively out of a reducible natural loop.
    fn is_total_invariant_alu(&self, id: u32) -> bool {
        let inst = &self.insts[id as usize];
        let mut operands_clean = true;
        for_each_operand(&inst.op, |v| {
            if matches!(v, V::Global(_) | V::Func(_)) || self.is_undef(v) {
                operands_clean = false;
            }
        });
        if !operands_clean {
            return false;
        }
        match &inst.op {
            Op::Bin(op, a, b) => {
                let Some(bits) = self.int_bits(inst.ty) else {
                    return false;
                };
                if self.int_bits(self.type_of(*a)) != Some(bits)
                    || self.int_bits(self.type_of(*b)) != Some(bits)
                {
                    return false;
                }
                match op {
                    Bin::Add | Bin::Sub | Bin::Mul | Bin::And | Bin::Or | Bin::Xor => true,
                    Bin::Shl | Bin::LShr | Bin::AShr => {
                        self.int_k(*b).is_some_and(|(_, k)| k < u64::from(bits))
                    }
                    Bin::UDiv | Bin::SDiv | Bin::URem => false,
                }
            }
            Op::Cmp(p, a, b) => {
                (32..=41).contains(p)
                    && self.int_bits(inst.ty) == Some(1)
                    && self.int_bits(self.type_of(*a)).is_some()
                    && self.type_of(*a) == self.type_of(*b)
            }
            Op::Select(c, t, f) => {
                self.int_bits(self.type_of(*c)) == Some(1)
                    && is_scalar_data(self, inst.ty)
                    && self.type_of(*t) == inst.ty
                    && self.type_of(*f) == inst.ty
            }
            Op::Cast(cast, src) => match cast {
                Cast::ZExt | Cast::SExt | Cast::Trunc => {
                    self.int_bits(inst.ty).is_some()
                        && self.int_bits(self.type_of(*src)).is_some()
                }
                Cast::Bitcast => {
                    is_scalar_data(self, inst.ty) && is_scalar_data(self, self.type_of(*src))
                }
                Cast::FpToUi | Cast::FpToSi | Cast::UiToFp | Cast::SiToFp | Cast::FpTrunc => false,
            },
            _ => false,
        }
    }

    /// Checks that all PHIs in loop header `header` have well-formed reachable
    /// incoming edges matching `outside_preds` and `back_preds` so splitting a
    /// preheader can repair every PHI losslessly.
    fn header_phis_splittable(
        &self,
        header: usize,
        outside_preds: &[usize],
        back_preds: &[usize],
        tree: &Tree,
    ) -> bool {
        for &phi_id in &self.blocks[header].phis {
            let Op::Phi(incoming) = &self.insts[phi_id as usize].op else {
                return false;
            };
            let mut seen_out = vec![false; outside_preds.len()];
            let mut back_count = 0usize;
            for &(_, from) in incoming {
                if tree.idom.get(from).copied().unwrap_or(usize::MAX) == usize::MAX {
                    continue;
                }
                if let Some(idx) = outside_preds.iter().position(|&p| p == from) {
                    if seen_out[idx] {
                        return false;
                    }
                    seen_out[idx] = true;
                } else if back_preds.contains(&from) {
                    back_count += 1;
                } else {
                    return false;
                }
            }
            if !seen_out.iter().all(|&s| s) || back_count != back_preds.len() {
                return false;
            }
        }
        true
    }

    /// Inserts a dedicated preheader block `ph` collecting all `outside_preds`
    /// edges into `header`, repairing every header PHI (adding a preheader PHI
    /// only when outside incoming values differ).
    fn split_loop_preheader(
        &mut self,
        header: usize,
        outside_preds: &[usize],
        tree: &Tree,
    ) -> usize {
        let ph = self.new_block();
        self.terminate(ph, Term::Br(header));

        for &p in outside_preds {
            self.blocks[p].term = match self.blocks[p].term {
                Some(Term::Br(t)) if t == header => Some(Term::Br(ph)),
                Some(Term::CondBr(c, t, f)) => Some(Term::CondBr(
                    c,
                    if t == header { ph } else { t },
                    if f == header { ph } else { f },
                )),
                other => other,
            };
        }

        let header_phis = self.blocks[header].phis.clone();
        for phi_id in header_phis {
            let phi_ty = self.insts[phi_id as usize].ty;
            let Op::Phi(incoming) = self.insts[phi_id as usize].op.clone() else {
                continue;
            };
            let mut out_inc: Vec<(V, usize)> = Vec::with_capacity(outside_preds.len());
            let mut back_inc: Vec<(V, usize)> = Vec::new();
            for (v, from) in incoming {
                if tree.idom.get(from).copied().unwrap_or(usize::MAX) == usize::MAX {
                    continue;
                }
                if outside_preds.contains(&from) {
                    out_inc.push((v, from));
                } else {
                    back_inc.push((v, from));
                }
            }
            let first_val = out_inc[0].0;
            let merged_out = if out_inc.iter().all(|&(v, _)| v == first_val) {
                first_val
            } else {
                let ph_phi = self.phi(ph, phi_ty);
                self.set_phi(ph_phi, out_inc);
                ph_phi
            };
            back_inc.push((merged_out, ph));
            self.insts[phi_id as usize].op = Op::Phi(back_inc);
        }

        ph
    }

    /// [`ALU_LICM`]: hoists total, pure, loop-invariant scalar ALU instructions
    /// out of reducible single-entry natural loops subject to Xe2 GRF live-dword caps.
    pub(super) fn hoist_invariant_alu(&mut self) -> LicmStats {
        let mut stats = LicmStats::default();
        if self.blocks.len() < 2 {
            return stats;
        }

        let mut visited_headers = vec![false; self.blocks.len()];
        let mut func_live_dwords = 0u32;

        'refresh: loop {
            if func_live_dwords >= MAX_FUNC_LIVE_DWORDS {
                break;
            }
            if visited_headers.len() < self.blocks.len() {
                visited_headers.resize(self.blocks.len(), false);
            }

            let tree = self.dominator_tree();
            let n_blocks = self.blocks.len();
            let mut dom_depth = vec![0usize; n_blocks];
            for &b in &tree.order {
                if b != 0 {
                    dom_depth[b] = dom_depth[tree.idom[b]] + 1;
                }
            }
            let in_cycle = irreducible_nodes(self, &tree);

            struct NaturalLoop {
                header: usize,
                dom_depth: usize,
                rpo_num: usize,
                outside_preds: Vec<usize>,
                back_preds: Vec<usize>,
                in_loop: Vec<bool>,
                blocks: Vec<usize>,
            }

            let mut loops: Vec<NaturalLoop> = Vec::new();
            for &h in tree.order.iter().skip(1) {
                if visited_headers[h] || in_cycle[h] {
                    continue;
                }
                let mut back_preds = Vec::new();
                let mut outside_preds = Vec::new();
                let mut dup_outside = false;
                for &p in &tree.preds[h] {
                    if dominates(&tree.idom, h, p) {
                        if !back_preds.contains(&p) {
                            back_preds.push(p);
                        }
                    } else if outside_preds.contains(&p) {
                        dup_outside = true;
                    } else {
                        outside_preds.push(p);
                    }
                }
                if back_preds.is_empty() || outside_preds.is_empty() || dup_outside {
                    continue;
                }
                // Check for duplicate backedges from the same block too (e.g. `CondBr(_, h, h)`),
                // and verify single-entry natural loop membership.
                let mut in_loop = vec![false; n_blocks];
                in_loop[h] = true;
                let mut work = Vec::new();
                for &bp in &back_preds {
                    if !in_loop[bp] {
                        in_loop[bp] = true;
                        work.push(bp);
                    }
                }
                let mut reducible = true;
                while let Some(b) = work.pop() {
                    if in_cycle[b] || !dominates(&tree.idom, h, b) {
                        reducible = false;
                        break;
                    }
                    for &p in &tree.preds[b] {
                        if !in_loop[p] {
                            if !dominates(&tree.idom, h, p) {
                                reducible = false;
                                break;
                            }
                            in_loop[p] = true;
                            work.push(p);
                        }
                    }
                    if !reducible {
                        break;
                    }
                }
                if !reducible {
                    continue;
                }
                // Double-check every non-header loop block has all reachable predecessors
                // inside the loop and is free of irreducible cycles.
                let blocks: Vec<usize> = tree
                    .order
                    .iter()
                    .copied()
                    .filter(|&b| in_loop[b])
                    .collect();
                let single_entry = blocks.iter().all(|&b| {
                    !in_cycle[b]
                        && dominates(&tree.idom, h, b)
                        && (b == h || tree.preds[b].iter().all(|&p| in_loop[p]))
                });
                if !single_entry {
                    continue;
                }
                loops.push(NaturalLoop {
                    header: h,
                    dom_depth: dom_depth[h],
                    rpo_num: tree.number[h],
                    outside_preds,
                    back_preds,
                    in_loop,
                    blocks,
                });
            }

            if loops.is_empty() {
                break;
            }
            // Process outermost loops first so multi-level invariants hoist directly
            // to the outermost preheader without creating redundant inner preheaders.
            loops.sort_unstable_by_key(|l| (l.dom_depth, l.rpo_num));

            let n_insts = self.insts.len();
            let mut def_block = vec![usize::MAX; n_insts];
            let mut def_pos = vec![0usize; n_insts];
            for &b in &tree.order {
                for &p in &self.blocks[b].phis {
                    def_block[p as usize] = b;
                    def_pos[p as usize] = 0;
                }
                for (pos, &id) in self.blocks[b].body.iter().enumerate() {
                    def_block[id as usize] = b;
                    def_pos[id as usize] = pos + 1;
                }
            }

            for lp in loops {
                if func_live_dwords >= MAX_FUNC_LIVE_DWORDS {
                    break 'refresh;
                }
                let h = lp.header;
                visited_headers[h] = true;

                let pre_dom = tree.idom[h];
                if pre_dom == usize::MAX || pre_dom == h {
                    continue;
                }

                let reuse_pre = (lp.outside_preds.len() == 1
                    && matches!(self.blocks[lp.outside_preds[0]].term, Some(Term::Br(t)) if t == h))
                .then_some(lp.outside_preds[0]);

                if reuse_pre.is_none() {
                    // Splitting requires unique incoming entries per reachable predecessor.
                    let raw_back_count = tree.preds[h]
                        .iter()
                        .filter(|&&p| dominates(&tree.idom, h, p))
                        .count();
                    if raw_back_count != lp.back_preds.len()
                        || !self.header_phis_splittable(h, &lp.outside_preds, &lp.back_preds, &tree)
                    {
                        continue;
                    }
                }

                // 1. Maximal set of total loop-invariant ALU ops in `lp`.
                let mut in_h = vec![false; n_insts];
                let mut h_list: Vec<u32> = Vec::new();
                for _ in 0..8 {
                    let mut grew = false;
                    for &b in &lp.blocks {
                        for &id in &self.blocks[b].body {
                            if in_h[id as usize] || !self.is_total_invariant_alu(id) {
                                continue;
                            }
                            let mut inv = true;
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(src) = v {
                                    if in_h[src as usize] {
                                        return;
                                    }
                                    let sb = def_block[src as usize];
                                    if sb == usize::MAX
                                        || lp.in_loop[sb]
                                        || !dominates(&tree.idom, sb, pre_dom)
                                    {
                                        inv = false;
                                    }
                                }
                            });
                            if inv {
                                in_h[id as usize] = true;
                                h_list.push(id);
                                grew = true;
                            }
                        }
                    }
                    if !grew {
                        break;
                    }
                }
                if h_list.is_empty() {
                    continue;
                }

                // 2. Collect reachable users of `H` instructions and prune dead invariants.
                let mut users: Vec<Vec<User>> = vec![Vec::new(); h_list.len()];
                let mut h_slot = vec![u32::MAX; n_insts];
                for (idx, &id) in h_list.iter().enumerate() {
                    h_slot[id as usize] = idx as u32;
                }
                for &b in &tree.order {
                    let blk = &self.blocks[b];
                    for &uid in blk.phis.iter().chain(&blk.body) {
                        for_each_operand(&self.insts[uid as usize].op, |v| {
                            if let V::Inst(src) = v {
                                let slot = h_slot[src as usize];
                                if slot != u32::MAX {
                                    users[slot as usize].push(User::Inst(uid));
                                }
                            }
                        });
                    }
                    if let Some(Term::CondBr(V::Inst(src), ..)) = blk.term {
                        let slot = h_slot[src as usize];
                        if slot != u32::MAX {
                            users[slot as usize].push(User::Term);
                        }
                    }
                }

                let mut roots: Vec<usize> = Vec::new();
                for (idx, us) in users.iter().enumerate() {
                    let has_outside = us.iter().any(|&u| match u {
                        User::Term => true,
                        User::Inst(uid) => !in_h[uid as usize],
                    });
                    if has_outside {
                        roots.push(idx);
                    }
                }
                if roots.is_empty() {
                    continue;
                }

                // Build each root's backward slice in `H` and skip zero-ALU cast-only slices
                // (standalone Bitcast/Trunc/ZExt that only extend live ranges for 0 ALU savings).
                let mut root_slices: Vec<(usize, Vec<usize>, usize)> =
                    Vec::with_capacity(roots.len());
                let mut useful_h = vec![false; h_list.len()];
                for &r in &roots {
                    let mut seen = vec![false; h_list.len()];
                    let mut slice = Vec::new();
                    let mut st = vec![r];
                    seen[r] = true;
                    while let Some(cur) = st.pop() {
                        slice.push(cur);
                        let cid = h_list[cur];
                        for_each_operand(&self.insts[cid as usize].op, |v| {
                            if let V::Inst(src) = v {
                                let s = h_slot[src as usize];
                                if s != u32::MAX && !seen[s as usize] {
                                    seen[s as usize] = true;
                                    st.push(s as usize);
                                }
                            }
                        });
                    }
                    let real_alu = slice
                        .iter()
                        .filter(|&&s| {
                            !matches!(
                                self.insts[h_list[s] as usize].op,
                                Op::Cast(Cast::Bitcast | Cast::Trunc | Cast::ZExt, _)
                            )
                        })
                        .count();
                    if real_alu == 0 {
                        continue;
                    }
                    for &s in &slice {
                        useful_h[s] = true;
                    }
                    root_slices.push((r, slice, real_alu));
                }
                if root_slices.is_empty() {
                    continue;
                }

                // 3. Xe2 GRF pressure guard: exact live-across-loop dwords for any subset `sel`.
                let live_dwords_of = |sel: &[bool]| -> u32 {
                    let mut total = 0u32;
                    for (idx, &id) in h_list.iter().enumerate() {
                        if !sel[idx] {
                            continue;
                        }
                        let escapes = users[idx].iter().any(|&u| match u {
                            User::Term => true,
                            User::Inst(uid) => {
                                let s = h_slot[uid as usize];
                                s == u32::MAX || !sel[s as usize]
                            }
                        });
                        if escapes {
                            total = total.saturating_add(dword_size(self, self.insts[id as usize].ty));
                        }
                    }
                    total
                };

                let remaining_budget = MAX_LOOP_LIVE_DWORDS.min(MAX_FUNC_LIVE_DWORDS - func_live_dwords);
                let all_live_dwords = live_dwords_of(&useful_h);
                let (selected_mask, chosen_live_dwords) = if all_live_dwords <= remaining_budget {
                    (useful_h, all_live_dwords)
                } else {
                    // Greedily pack highest-value invariant chains within the remaining live-dword budget.
                    root_slices.sort_unstable_by(|a, b| {
                        b.2.cmp(&a.2)
                            .then_with(|| b.1.len().cmp(&a.1.len()))
                            .then_with(|| h_list[a.0].cmp(&h_list[b.0]))
                    });

                    let mut selected = vec![false; h_list.len()];
                    let mut cur_live = 0u32;
                    for (_, slice, _) in root_slices {
                        let mut trial = selected.clone();
                        let mut added = false;
                        for &s in &slice {
                            if !trial[s] {
                                trial[s] = true;
                                added = true;
                            }
                        }
                        if !added {
                            continue;
                        }
                        let trial_live = live_dwords_of(&trial);
                        if trial_live <= remaining_budget {
                            selected = trial;
                            cur_live = trial_live;
                        }
                    }
                    (selected, cur_live)
                };

                let mut selected_ids: Vec<u32> = h_list
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, &id)| selected_mask[idx].then_some(id))
                    .collect();
                if selected_ids.is_empty() {
                    continue;
                }

                // Order hoisted instructions by RPO block order + in-block position so
                // every operand precedes its user.
                selected_ids.sort_unstable_by_key(|&id| {
                    (tree.number[def_block[id as usize]], def_pos[id as usize])
                });

                let mut is_selected = vec![false; n_insts];
                for &id in &selected_ids {
                    is_selected[id as usize] = true;
                }

                let (preheader, did_split) = match reuse_pre {
                    Some(pre) => (pre, false),
                    None => (self.split_loop_preheader(h, &lp.outside_preds, &tree), true),
                };

                for &b in &lp.blocks {
                    self.blocks[b].body.retain(|&id| !is_selected[id as usize]);
                }
                for &id in &selected_ids {
                    self.blocks[preheader].body.push(id);
                }

                stats.hoisted += selected_ids.len();
                stats.live_dwords += chosen_live_dwords;
                func_live_dwords += chosen_live_dwords;

                if did_split {
                    stats.preheaders_split += 1;
                    // Refresh dominator tree, RPO, and def positions for remaining loops.
                    continue 'refresh;
                } else {
                    // Keep `def_block` / `def_pos` accurate for inner loops within this round.
                    let base_pos = self.blocks[preheader].body.len() - selected_ids.len();
                    for (k, &id) in selected_ids.iter().enumerate() {
                        def_block[id as usize] = preheader;
                        def_pos[id as usize] = base_pos + k + 1;
                    }
                }
            }

            break;
        }

        #[cfg(debug_assertions)]
        if stats.hoisted > 0 {
            self.assert_ssa_dominance();
        }
        stats
    }

    /// Debug/test verifier: every reachable instruction operand dominates its use,
    /// and every reachable header PHI matches reachable predecessors.
    #[cfg(any(debug_assertions, test))]
    pub(super) fn assert_ssa_dominance(&self) {
        let tree = self.dominator_tree();
        let n_insts = self.insts.len();
        let mut def_block = vec![usize::MAX; n_insts];
        let mut def_pos = vec![0usize; n_insts];
        for &b in &tree.order {
            for &p in &self.blocks[b].phis {
                def_block[p as usize] = b;
                def_pos[p as usize] = 0;
            }
            for (pos, &id) in self.blocks[b].body.iter().enumerate() {
                def_block[id as usize] = b;
                def_pos[id as usize] = pos + 1;
            }
        }
        for &b in &tree.order {
            let blk = &self.blocks[b];
            assert!(blk.term.is_some(), "LICM left unterminated block {b}");
            for &p in &blk.phis {
                let Op::Phi(inc) = &self.insts[p as usize].op else {
                    panic!("non-phi in phis list");
                };
                for &(v, from) in inc {
                    if tree.idom.get(from).copied().unwrap_or(usize::MAX) == usize::MAX {
                        continue;
                    }
                    assert!(
                        tree.preds[b].contains(&from),
                        "PHI {p} in block {b} names non-predecessor {from}"
                    );
                    if let V::Inst(src) = v {
                        let sb = def_block[src as usize];
                        assert!(
                            sb != usize::MAX && dominates(&tree.idom, sb, from),
                            "PHI {p} operand {src} (block {sb}) does not dominate pred {from}"
                        );
                    }
                }
            }
            for (pos, &id) in blk.body.iter().enumerate() {
                let use_pos = pos + 1;
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(src) = v {
                        let sb = def_block[src as usize];
                        assert!(sb != usize::MAX, "use of undefined inst {src} in block {b}");
                        if sb == b {
                            assert!(
                                def_pos[src as usize] < use_pos,
                                "in-block forward ref {src} -> {id} in block {b}"
                            );
                        } else {
                            assert!(
                                dominates(&tree.idom, sb, b),
                                "operand {src} (block {sb}) does not dominate use {id} (block {b})"
                            );
                        }
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(src), ..)) = blk.term {
                let sb = def_block[src as usize];
                assert!(
                    sb != usize::MAX && dominates(&tree.idom, sb, b),
                    "terminator cond {src} (block {sb}) does not dominate block {b}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::{Attr, Rmw, pred};
    use crate::emit::bitcode::opt::{ALL, ALU_LICM, MODULE};

    /// Helper: builds a minimal module with a `dx.op.threadId.i32` call in entry block
    /// producing an opaque runtime `i32` `x` (and optionally a second `y`) plus a
    /// side-effecting `sink(i32)` call to keep values live.
    fn setup_env() -> (Module, usize, V, V, V) {
        let mut m = Module::default();
        let void = m.void();
        let i32t = m.int(32);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let tid_fn = m.declare("dx.op.threadId.i32", i32t, &[i32t, i32t], Some(Attr::ReadNone));
        let sink_fn = m.declare("dx.op.sink.i32", void, &[i32t], Some(Attr::NoUnwind));
        let entry = m.new_block();
        let op = m.i32(93);
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let x = m.call(entry, tid_fn, vec![op, c0]);
        let y = m.call(entry, tid_fn, vec![op, c1]);
        (m, entry, x, y, sink_fn)
    }

    fn inst_block(m: &Module, v: V) -> Option<usize> {
        let V::Inst(id) = v else { return None };
        m.blocks
            .iter()
            .position(|b| b.phis.contains(&id) || b.body.contains(&id))
    }

    #[test]
    fn licm_hoists_total_invariant_alu_chain() {
        let (mut m, entry, x, y, sink) = setup_env();
        let i32t = m.int(32);
        let header = m.new_block();
        let exit = m.new_block();
        m.terminate(entry, Term::Br(header));

        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k4 = m.i32(4);
        let k16 = m.i32(16);
        let i_phi = m.phi(header, i32t);
        // Loop-invariant chain: add -> mul -> xor -> shl(const < 32) -> icmp -> select -> zext -> trunc -> bitcast
        let inv_add = m.bin(header, Bin::Add, x, k4);
        let inv_mul = m.bin(header, Bin::Mul, inv_add, y);
        let inv_xor = m.bin(header, Bin::Xor, inv_mul, k1);
        let inv_shl = m.bin(header, Bin::Shl, inv_xor, k4);
        let inv_cmp = m.cmp(header, pred::IULT, inv_shl, k16);
        let inv_zext = m.cast(header, Cast::ZExt, inv_cmp, i32t);
        let inv_sel = m.select(header, inv_cmp, inv_shl, inv_zext);
        let f32t = m.float();
        let inv_bc_f = m.cast(header, Cast::Bitcast, inv_sel, f32t);
        let inv_bc_i = m.cast(header, Cast::Bitcast, inv_bc_f, i32t);
        // Loop-variant consumer
        let var_sum = m.bin(header, Bin::Add, i_phi, inv_bc_i);
        m.call(header, sink, vec![var_sum]);
        let next_i = m.bin(header, Bin::Add, i_phi, k1);
        m.set_phi(i_phi, vec![(k0, entry), (next_i, header)]);
        let cond = m.cmp(header, pred::IULT, next_i, k16);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);

        let stats = m.hoist_invariant_alu();
        assert_eq!(stats.hoisted, 9);
        // Only the final root `inv_bc_i` is live across the loop (1 dword); intermediates are dead at preheader exit.
        assert_eq!(stats.live_dwords, 1);
        assert_eq!(stats.preheaders_split, 0);
        for v in [
            inv_add, inv_mul, inv_xor, inv_shl, inv_cmp, inv_zext, inv_sel, inv_bc_f, inv_bc_i,
        ] {
            assert_eq!(inst_block(&m, v), Some(entry));
        }
        assert_eq!(inst_block(&m, var_sum), Some(header));
        m.assert_ssa_dominance();
        let _ = m.write();
    }

    #[test]
    fn licm_splits_multi_entry_preheader_and_repairs_phis() {
        let (mut m, entry, x, y, sink) = setup_env();
        let i32t = m.int(32);
        let left = m.new_block();
        let right = m.new_block();
        let header = m.new_block();
        let exit = m.new_block();

        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k7 = m.i32(7);
        let k10 = m.i32(10);
        let branch_c = m.cmp(entry, pred::NE, x, k0);
        m.terminate(entry, Term::CondBr(branch_c, left, right));
        let left_v = m.bin(left, Bin::Add, x, k1);
        m.terminate(left, Term::Br(header));
        let right_v = m.bin(right, Bin::Add, y, k7);
        m.terminate(right, Term::Br(header));

        // Two phis in header: one differs across left/right, one is identical (`k0`).
        let val_phi = m.phi(header, i32t);
        let cnt_phi = m.phi(header, i32t);
        let inv = m.bin(header, Bin::Mul, x, y);
        let sum = m.bin(header, Bin::Add, val_phi, inv);
        m.call(header, sink, vec![sum]);
        let next_cnt = m.bin(header, Bin::Add, cnt_phi, k1);
        m.set_phi(val_phi, vec![(left_v, left), (right_v, right), (sum, header)]);
        m.set_phi(cnt_phi, vec![(k0, left), (k0, right), (next_cnt, header)]);
        let keep = m.cmp(header, pred::IULT, next_cnt, k10);
        m.terminate(header, Term::CondBr(keep, header, exit));
        m.terminate(exit, Term::Ret);

        let stats = m.hoist_invariant_alu();
        assert_eq!(stats.hoisted, 1);
        assert_eq!(stats.preheaders_split, 1);
        let ph = inst_block(&m, inv).expect("inv hoisted");
        assert_ne!(ph, header);
        assert_ne!(ph, entry);
        // `val_phi` needed a preheader phi; `cnt_phi` reused `k0` directly (1 phi in `ph`).
        assert_eq!(m.blocks[ph].phis.len(), 1);
        assert!(matches!(m.blocks[left].term, Some(Term::Br(t)) if t == ph));
        assert!(matches!(m.blocks[right].term, Some(Term::Br(t)) if t == ph));
        assert!(matches!(m.blocks[ph].term, Some(Term::Br(t)) if t == header));
        m.assert_ssa_dominance();
        let _ = m.write();
    }

    #[test]
    fn licm_vetoes_unsafe_shifts_div_rem_fp_casts_and_fp_ops() {
        let (mut m, entry, x, y, sink) = setup_env();
        let i32t = m.int(32);
        let f32t = m.float();
        let header = m.new_block();
        let exit = m.new_block();
        let fx = m.cast(entry, Cast::Bitcast, x, f32t);
        let fy = m.cast(entry, Cast::Bitcast, y, f32t);
        m.terminate(entry, Term::Br(header));

        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k31 = m.i32(31);
        let k32 = m.i32(32);
        let k33 = m.i32(33);
        let i_phi = m.phi(header, i32t);

        // Positive: constant shift strictly < 32
        let ok_shl = m.bin(header, Bin::Shl, x, k31);
        // Negatives: variable shift, shift == 32, shift > 32
        let bad_var_shl = m.bin(header, Bin::Shl, x, y);
        let bad_eq_lshr = m.bin(header, Bin::LShr, x, k32);
        let bad_gt_ashr = m.bin(header, Bin::AShr, x, k33);
        // Negatives: UDiv, SDiv, URem
        let bad_udiv = m.bin(header, Bin::UDiv, x, y);
        let bad_sdiv = m.bin(header, Bin::SDiv, x, y);
        let bad_urem = m.bin(header, Bin::URem, x, y);
        // Negatives: FP-to-int, int-to-FP, FP arithmetic, FP compare
        let bad_fptoui = m.cast(header, Cast::FpToUi, fx, i32t);
        let bad_fptosi = m.cast(header, Cast::FpToSi, fx, i32t);
        let bad_uitofp = m.cast(header, Cast::UiToFp, x, f32t);
        let bad_sitofp = m.cast(header, Cast::SiToFp, x, f32t);
        let bad_fadd = m.bin(header, Bin::Add, fx, fy);
        let bad_fcmp = m.cmp(header, pred::OLT, fx, fy);

        for v in [
            ok_shl, bad_var_shl, bad_eq_lshr, bad_gt_ashr, bad_udiv, bad_sdiv, bad_urem,
            bad_fptoui, bad_fptosi,
        ] {
            m.call(header, sink, vec![v]);
        }
        let u_bits = m.cast(header, Cast::Bitcast, bad_uitofp, i32t);
        let s_bits = m.cast(header, Cast::Bitcast, bad_sitofp, i32t);
        let f_bits = m.cast(header, Cast::Bitcast, bad_fadd, i32t);
        let c_bits = m.cast(header, Cast::ZExt, bad_fcmp, i32t);
        for v in [u_bits, s_bits, f_bits, c_bits] {
            m.call(header, sink, vec![v]);
        }

        let next_i = m.bin(header, Bin::Add, i_phi, k1);
        m.set_phi(i_phi, vec![(k0, entry), (next_i, header)]);
        let cond = m.cmp(header, pred::IULT, next_i, k32);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);

        let stats = m.hoist_invariant_alu();
        assert_eq!(stats.hoisted, 1, "only ok_shl (const < 32) may hoist");
        assert_eq!(inst_block(&m, ok_shl), Some(entry));
        for v in [
            bad_var_shl,
            bad_eq_lshr,
            bad_gt_ashr,
            bad_udiv,
            bad_sdiv,
            bad_urem,
            bad_fptoui,
            bad_fptosi,
            bad_uitofp,
            bad_sitofp,
            bad_fadd,
            bad_fcmp,
        ] {
            assert_eq!(inst_block(&m, v), Some(header), "must NOT hoist vetoed op");
        }
        m.assert_ssa_dominance();
    }

    #[test]
    fn licm_vetoes_cbv_handle_load_store_atomic_wave_barrier_calls() {
        let (mut m, entry, x, y, sink) = setup_env();
        let void = m.void();
        let i1t = m.int(1);
        let i32t = m.int(32);
        let i8t = m.int(8);
        let i8p = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![i8p]);
        let cbv_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32t; 4]);
        let arr = m.array(4, i32t);
        let lds = m.global("lds", arr, 3);
        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k8 = m.i32(8);
        let k9 = m.i32(9);
        let f_handle = m.declare(
            "dx.op.createHandleFromHeap",
            handle_ty,
            &[i32t, i32t, i1t, i1t],
            Some(Attr::ReadNone),
        );
        let f_cbv = m.declare(
            "dx.op.cbufferLoadLegacy.i32",
            cbv_ret,
            &[i32t, handle_ty, i32t],
            Some(Attr::ReadOnly),
        );
        let f_wave = m.declare("dx.op.waveGetLaneIndex", i32t, &[i32t], Some(Attr::ReadNone));
        let f32t = m.float();
        let f_deriv = m.declare("dx.op.unary.f32", f32t, &[i32t, f32t], Some(Attr::ReadNone));
        let f_barrier = m.declare("dx.op.barrier", void, &[i32t, i32t], Some(Attr::NoDuplicate));
        let b_false = m.bool(false);
        let op218 = m.i32(218);
        let op59 = m.i32(59);
        let op111 = m.i32(111);
        let op83 = m.i32(83);
        let op80 = m.i32(80);
        let fx_entry = m.cast(entry, Cast::Bitcast, x, f32t);
        let h_entry = m.call(entry, f_handle, vec![op218, k0, b_false, b_false]);
        let ptr = m.element(entry, lds, k0);
        let header = m.new_block();
        let exit = m.new_block();
        m.terminate(entry, Term::Br(header));

        let i_phi = m.phi(header, i32t);
        let h_loop = m.call(header, f_handle, vec![op218, k1, b_false, b_false]);
        let h_sel_cond = m.cmp(header, pred::NE, x, k0);
        // Handle select must also be vetoed even if operands dominate entry.
        let h_sel = m.select(header, h_sel_cond, h_entry, h_entry);
        let cbv = m.call(header, f_cbv, vec![op59, h_sel, k0]);
        let cbv_x = m.extract(header, cbv, 0);
        let wave = m.call(header, f_wave, vec![op111]);
        let deriv = m.call(header, f_deriv, vec![op83, fx_entry]);
        let deriv_i = m.cast(header, Cast::Bitcast, deriv, i32t);
        m.call(header, f_barrier, vec![op80, k9]);
        let ld = m.load(header, ptr);
        m.store(header, ptr, x);
        let atom = m.atomic(header, Rmw::Add, ptr, y);
        m.call(header, sink, vec![cbv_x]);
        m.call(header, sink, vec![wave]);
        m.call(header, sink, vec![deriv_i]);
        m.call(header, sink, vec![ld]);
        m.call(header, sink, vec![atom]);
        let _ = h_loop;

        let next_i = m.bin(header, Bin::Add, i_phi, k1);
        m.set_phi(i_phi, vec![(k0, entry), (next_i, header)]);
        let cond = m.cmp(header, pred::IULT, next_i, k8);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);

        let stats = m.hoist_invariant_alu();
        // Only `h_sel_cond` (pure integer cmp) can hoist; none of handle/select(handle)/cbv/wave/deriv/barrier/load/store/atomic.
        assert_eq!(stats.hoisted, 1);
        assert_eq!(inst_block(&m, h_sel_cond), Some(entry));
        for v in [h_loop, h_sel, cbv, cbv_x, wave, deriv, deriv_i, ld, atom] {
            assert_eq!(inst_block(&m, v), Some(header));
        }
        m.assert_ssa_dominance();
    }

    #[test]
    fn licm_vetoes_irreducible_loop_and_non_dominating_operand() {
        // 1. Classic two-entry irreducible loop (entry -> a, entry -> b, a <-> b, a -> c -> a).
        let (mut m, entry, x, y, sink) = setup_env();
        let a = m.new_block();
        let b = m.new_block();
        let c = m.new_block();
        let exit = m.new_block();
        let k0 = m.i32(0);
        let c_ent = m.cmp(entry, pred::NE, x, k0);
        m.terminate(entry, Term::CondBr(c_ent, a, b));

        let inv_a = m.bin(a, Bin::Add, x, y);
        m.call(a, sink, vec![inv_a]);
        let c_a = m.cmp(a, pred::IULT, x, y);
        m.terminate(a, Term::CondBr(c_a, b, c));

        let inv_b = m.bin(b, Bin::Xor, x, y);
        m.call(b, sink, vec![inv_b]);
        m.terminate(b, Term::Br(a));

        let inv_c = m.bin(c, Bin::Mul, x, y);
        m.call(c, sink, vec![inv_c]);
        let c_c = m.cmp(c, pred::EQ, x, y);
        m.terminate(c, Term::CondBr(c_c, a, exit));
        m.terminate(exit, Term::Ret);

        let stats = m.hoist_invariant_alu();
        assert_eq!(stats.hoisted, 0, "irreducible loop (even with inner backedge c->a) must not hoist");
        assert_eq!(inst_block(&m, inv_a), Some(a));
        assert_eq!(inst_block(&m, inv_b), Some(b));
        assert_eq!(inst_block(&m, inv_c), Some(c));

        // 2. Non-dominating operand: loop header has two outside preds `p1`, `p2`;
        //    value defined in `p1` (and merged via header phi) does not dominate preheader.
        let (mut m2, e2, x2, y2, sink2) = setup_env();
        let i32t = m2.int(32);
        let p1 = m2.new_block();
        let p2 = m2.new_block();
        let h2 = m2.new_block();
        let ex2 = m2.new_block();
        let z2 = m2.i32(0);
        let one2 = m2.i32(1);
        let lim2 = m2.i32(4);
        let br2 = m2.cmp(e2, pred::NE, x2, z2);
        m2.terminate(e2, Term::CondBr(br2, p1, p2));
        let only_p1 = m2.bin(p1, Bin::Add, x2, one2);
        m2.terminate(p1, Term::Br(h2));
        m2.terminate(p2, Term::Br(h2));
        let phi_v = m2.phi(h2, i32t);
        let phi_i = m2.phi(h2, i32t);
        let dep_phi = m2.bin(h2, Bin::Xor, phi_v, y2);
        m2.call(h2, sink2, vec![dep_phi]);
        let ni = m2.bin(h2, Bin::Add, phi_i, one2);
        m2.set_phi(phi_v, vec![(only_p1, p1), (y2, p2), (phi_v, h2)]);
        m2.set_phi(phi_i, vec![(z2, p1), (z2, p2), (ni, h2)]);
        let keep2 = m2.cmp(h2, pred::IULT, ni, lim2);
        m2.terminate(h2, Term::CondBr(keep2, h2, ex2));
        m2.terminate(ex2, Term::Ret);

        let stats2 = m2.hoist_invariant_alu();
        assert_eq!(stats2.hoisted, 0, "operand defined by header phi must not hoist");
        assert_eq!(inst_block(&m2, dep_phi), Some(h2));
    }

    #[test]
    fn licm_enforces_grf_live_dword_pressure_cap() {
        let (mut m, entry, x, y, sink) = setup_env();
        let i32t = m.int(32);
        let header = m.new_block();
        let exit = m.new_block();
        m.terminate(entry, Term::Br(header));

        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k16 = m.i32(16);
        let i_phi = m.phi(header, i32t);
        let mut roots = Vec::new();
        // 12 independent invariant live-outs (> MAX_LOOP_LIVE_DWORDS = 8).
        for k in 1..=12u32 {
            let ck = m.i32(k);
            let t1 = m.bin(header, Bin::Add, x, ck);
            let t2 = m.bin(header, Bin::Xor, t1, y);
            roots.push(t2);
            let v = m.bin(header, Bin::Add, i_phi, t2);
            m.call(header, sink, vec![v]);
        }
        let next_i = m.bin(header, Bin::Add, i_phi, k1);
        m.set_phi(i_phi, vec![(k0, entry), (next_i, header)]);
        let cond = m.cmp(header, pred::IULT, next_i, k16);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);

        let stats = m.hoist_invariant_alu();
        assert_eq!(stats.live_dwords, MAX_LOOP_LIVE_DWORDS);
        assert_eq!(stats.hoisted, (MAX_LOOP_LIVE_DWORDS as usize) * 2);
        let hoisted_roots = roots
            .iter()
            .filter(|&&r| inst_block(&m, r) == Some(entry))
            .count();
        assert_eq!(hoisted_roots, MAX_LOOP_LIVE_DWORDS as usize);
        m.assert_ssa_dominance();
        let _ = m.write();
    }

    #[test]
    fn licm_skips_zero_alu_cast_slices_under_budget() {
        // 1. Loop with standalone Bitcast and Trunc->ZExt (real_alu == 0) alongside a real ALU
        //    chain ending in Bitcast (real_alu == 1), well within remaining_budget.
        let (mut m, entry, x, y, sink) = setup_env();
        let i32t = m.int(32);
        let i16t = m.int(16);
        let f32t = m.float();
        let header = m.new_block();
        let exit = m.new_block();
        m.terminate(entry, Term::Br(header));

        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k4 = m.i32(4);
        let k16 = m.i32(16);
        let i_phi = m.phi(header, i32t);

        // Zero-ALU standalone cast chains: must NOT hoist.
        let solo_bc_f = m.cast(header, Cast::Bitcast, x, f32t);
        let solo_bc_i = m.cast(header, Cast::Bitcast, solo_bc_f, i32t);
        let solo_trunc = m.cast(header, Cast::Trunc, y, i16t);
        let solo_zext = m.cast(header, Cast::ZExt, solo_trunc, i32t);

        // Real-ALU chain ending in casts: MUST hoist together.
        let inv_add = m.bin(header, Bin::Add, x, k4);
        let inv_bc_f = m.cast(header, Cast::Bitcast, inv_add, f32t);
        let inv_bc_i = m.cast(header, Cast::Bitcast, inv_bc_f, i32t);

        let v1 = m.bin(header, Bin::Add, i_phi, solo_bc_i);
        let v2 = m.bin(header, Bin::Add, v1, solo_zext);
        let v3 = m.bin(header, Bin::Add, v2, inv_bc_i);
        m.call(header, sink, vec![v3]);
        let next_i = m.bin(header, Bin::Add, i_phi, k1);
        m.set_phi(i_phi, vec![(k0, entry), (next_i, header)]);
        let cond = m.cmp(header, pred::IULT, next_i, k16);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);

        let stats = m.hoist_invariant_alu();
        assert_eq!(stats.hoisted, 3, "only real-ALU chain (add + 2 bitcasts) should hoist");
        assert_eq!(stats.live_dwords, 1);
        for v in [solo_bc_f, solo_bc_i, solo_trunc, solo_zext] {
            assert_eq!(inst_block(&m, v), Some(header), "zero-ALU cast must remain in loop");
        }
        for v in [inv_add, inv_bc_f, inv_bc_i] {
            assert_eq!(inst_block(&m, v), Some(entry), "real-ALU chain must hoist");
        }
        m.assert_ssa_dominance();
        let _ = m.write();

        // 2. Loop with ONLY standalone Bitcast/Trunc/ZExt: nothing hoists and no preheader split.
        let (mut m2, e2, x2, y2, sink2) = setup_env();
        let i32t2 = m2.int(32);
        let i16t2 = m2.int(16);
        let f32t2 = m2.float();
        let h2 = m2.new_block();
        let ex2 = m2.new_block();
        m2.terminate(e2, Term::Br(h2));
        let z2 = m2.i32(0);
        let one2 = m2.i32(1);
        let lim2 = m2.i32(8);
        let phi2 = m2.phi(h2, i32t2);
        let bc2 = m2.cast(h2, Cast::Bitcast, x2, f32t2);
        let bc2_i = m2.cast(h2, Cast::Bitcast, bc2, i32t2);
        let tr2 = m2.cast(h2, Cast::Trunc, y2, i16t2);
        let ze2 = m2.cast(h2, Cast::ZExt, tr2, i32t2);
        let s2 = m2.bin(h2, Bin::Add, phi2, bc2_i);
        let s2b = m2.bin(h2, Bin::Add, s2, ze2);
        m2.call(h2, sink2, vec![s2b]);
        let ni2 = m2.bin(h2, Bin::Add, phi2, one2);
        m2.set_phi(phi2, vec![(z2, e2), (ni2, h2)]);
        let c2 = m2.cmp(h2, pred::IULT, ni2, lim2);
        m2.terminate(h2, Term::CondBr(c2, h2, ex2));
        m2.terminate(ex2, Term::Ret);

        let stats2 = m2.hoist_invariant_alu();
        assert_eq!(stats2, LicmStats::default());
        for v in [bc2, bc2_i, tr2, ze2] {
            assert_eq!(inst_block(&m2, v), Some(h2));
        }
        m2.assert_ssa_dominance();
    }

    #[test]
    fn licm_excluded_from_module_and_all_passes() {
        assert_eq!(MODULE & ALU_LICM, 0);
        assert_eq!(ALL & ALU_LICM, 0);

        let build = || {
            let (mut m, entry, x, y, sink) = setup_env();
            let i32t = m.int(32);
            let header = m.new_block();
            let exit = m.new_block();
            m.terminate(entry, Term::Br(header));
            let k0 = m.i32(0);
            let k1 = m.i32(1);
            let k8 = m.i32(8);
            let i_phi = m.phi(header, i32t);
            let inv = m.bin(header, Bin::Mul, x, y);
            let sum = m.bin(header, Bin::Add, i_phi, inv);
            m.call(header, sink, vec![sum]);
            let next_i = m.bin(header, Bin::Add, i_phi, k1);
            m.set_phi(i_phi, vec![(k0, entry), (next_i, header)]);
            let cond = m.cmp(header, pred::IULT, next_i, k8);
            m.terminate(header, Term::CondBr(cond, header, exit));
            m.terminate(exit, Term::Ret);
            (m, entry, header, inv)
        };

        let (mut m_all, entry_a, header_a, inv_a) = build();
        m_all.optimise(ALL);
        assert_eq!(
            inst_block(&m_all, inv_a),
            Some(header_a),
            "optimise(ALL) must NOT run ALU_LICM"
        );
        let _ = entry_a;

        let (mut m_licm, entry_b, _header_b, inv_b) = build();
        m_licm.optimise(ALL | ALU_LICM);
        assert_eq!(
            inst_block(&m_licm, inv_b),
            Some(entry_b),
            "optimise(ALL | ALU_LICM) must hoist invariant ALU"
        );
        assert_ne!(m_all.write(), m_licm.write());
    }
}
