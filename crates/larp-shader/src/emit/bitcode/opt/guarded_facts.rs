//! [`FOLD`](super::FOLD): monotone guarded-demand simplification of `select`
//! chains and `and` guards (`Module::simplify_guarded_uses`).
//!
//! A value's demand is two small sets of `i1` values: those known `true` and
//! those known `false` in every lane where the value is read. Using a monotone
//! lattice instead of a single-polar domain preserves facts when a `select`
//! is reached both as the false arm of another `select` and unguarded.
//!
//! Transfer, from a demand `d = (T, F)`:
//! - `select(c, t, f)`: `c` gets `d`; `t` gets `(T + conj(c), F)`; `f` gets
//!   `(T, F + disj(c))`, where `conj` splits an `and` tree into its leaves and
//!   `disj` an `or` tree. When `d` already says which way `c` goes, only that
//!   arm is read, with `d`, and `c` gets nothing known.
//! - `and(a, b)` (`i1`): `a` gets `d`, `b` gets `(T + conj(a), F)` (operands
//!   in id order) only when `b` passes the bounded defined-leaf poison-free
//!   cone check (loads and `Effect::Reads` calls are NOT treated as defined
//!   leaves, so false `a` can never expose poison in `b`).
//! - a phi: the facts whose definition strictly dominates the phi's block
//!   (`gb != b`), on every incoming value.
//! - a pure per-lane operation that cannot trap or touch neighbor lanes: `d` on
//!   every operand; any other: nothing.
//!
//! Every transfer only adds facts up to [`MAX_SET`], computing a sound,
//! deterministic post-fixpoint (work-list order matters only when [`MAX_SET`]
//! saturates, and termination is guaranteed because each value's demand strictly
//! shrinks).

use super::super::{Bin, Cast, Const, Func, Module, Op, Term, TypeDef, V, for_each_operand};
use super::{Effect, dominates, map_operands, mask};

const MAX_SET: usize = 8;

/// Small sorted set of `i1` instruction ids; an insert into a full set is
/// dropped (fewer facts: still exact).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Set {
    items: [u32; MAX_SET],
    len: u8,
}

impl Set {
    const EMPTY: Self = Self {
        items: [0; MAX_SET],
        len: 0,
    };

    fn as_slice(&self) -> &[u32] {
        &self.items[..self.len as usize]
    }

    fn contains(&self, id: u32) -> bool {
        self.as_slice().binary_search(&id).is_ok()
    }

    fn insert(&mut self, id: u32) {
        if let Err(pos) = self.as_slice().binary_search(&id)
            && (self.len as usize) < MAX_SET
        {
            let len = self.len as usize;
            self.items.copy_within(pos..len, pos + 1);
            self.items[pos] = id;
            self.len += 1;
        }
    }

    /// The leaves of `v`'s tree of `bin` (`and` or `or`), at most 8 deep.
    fn leaves(insts: &[super::super::Inst], v: V, bin: Bin) -> Self {
        let mut out = Self::EMPTY;
        let mut stack = [(v, 8u8); 16];
        let mut sp = 1usize;
        while sp > 0 {
            sp -= 1;
            let (cur, depth) = stack[sp];
            let V::Inst(id) = cur else { continue };
            match insts[id as usize].op {
                Op::Bin(b, x, y) if b == bin && depth > 0 && sp + 2 <= stack.len() => {
                    stack[sp] = (y, depth - 1);
                    stack[sp + 1] = (x, depth - 1);
                    sp += 2;
                }
                _ => out.insert(id),
            }
        }
        out
    }

    fn intersect(self, other: Self) -> Self {
        let mut out = Self::EMPTY;
        for &id in self.as_slice() {
            if other.contains(id) {
                out.items[out.len as usize] = id;
                out.len += 1;
            }
        }
        out
    }

    fn union(mut self, other: Self) -> Self {
        for &id in other.as_slice() {
            self.insert(id);
        }
        self
    }

    fn filter_dom(self, def_block: &[usize], idom: &[usize], b: usize) -> Self {
        let mut out = Self::EMPTY;
        for &id in self.as_slice() {
            let gb = def_block[id as usize];
            if gb != usize::MAX && gb != b && dominates(idom, gb, b) {
                out.items[out.len as usize] = id;
                out.len += 1;
            }
        }
        out
    }
}

/// What is known where a value is read: `None` = not read at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Facts {
    t: Set,
    f: Set,
}

impl Facts {
    const NONE: Self = Self {
        t: Set::EMPTY,
        f: Set::EMPTY,
    };

    fn known(&self) -> bool {
        self.t.len > 0 || self.f.len > 0
    }
}

fn join(a: Option<Facts>, b: Facts) -> Facts {
    match a {
        None => b,
        Some(a) => Facts {
            t: a.t.intersect(b.t),
            f: a.f.intersect(b.f),
        },
    }
}

type Insts = [super::super::Inst];

fn implied_true(insts: &Insts, v: V, s: &Set, depth: u8) -> bool {
    let V::Inst(id) = v else { return false };
    if s.contains(id) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match insts[id as usize].op {
        Op::Bin(Bin::And, a, b) => {
            implied_true(insts, a, s, depth - 1) && implied_true(insts, b, s, depth - 1)
        }
        Op::Bin(Bin::Or, a, b) => {
            implied_true(insts, a, s, depth - 1) || implied_true(insts, b, s, depth - 1)
        }
        _ => false,
    }
}

/// `v` is false: one of its `and` leaves is a known-false value, all of its
/// `or` leaves are, or it is `xor(x, true)` with `x` known true.
fn implied_false(m: &Module, v: V, d: &Facts, depth: u8) -> bool {
    let V::Inst(id) = v else { return false };
    if d.f.contains(id) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    let inst = &m.insts[id as usize];
    match inst.op {
        Op::Bin(Bin::And, a, b) => {
            implied_false(m, a, d, depth - 1) || implied_false(m, b, d, depth - 1)
        }
        Op::Bin(Bin::Or, a, b) => {
            implied_false(m, a, d, depth - 1) && implied_false(m, b, d, depth - 1)
        }
        Op::Bin(Bin::Xor, a, b) if matches!(m.types[inst.ty.0 as usize], TypeDef::Int(1)) => {
            let is_true = |x: V| match x {
                V::Const(c) => matches!(
                    m.consts.get(c as usize),
                    Some((t, Const::Int(k)))
                        if matches!(m.types[t.0 as usize], TypeDef::Int(1)) && (*k & 1) != 0
                ),
                _ => false,
            };
            (is_true(b) && implied_true(&m.insts, a, &d.t, depth - 1))
                || (is_true(a) && implied_true(&m.insts, b, &d.t, depth - 1))
        }
        _ => false,
    }
}

fn implied_cond(m: &Module, c: V, d: &Facts) -> Option<bool> {
    if !d.known() {
        return None;
    }
    if implied_true(&m.insts, c, &d.t, 8) {
        Some(true)
    } else if implied_false(m, c, d, 8) {
        Some(false)
    } else {
        None
    }
}

/// `c` itself first (a set that is full keeps it), then its leaves.
fn atoms(insts: &Insts, c: V, bin: Bin) -> Set {
    let mut s = Set::EMPTY;
    if let V::Inst(id) = c {
        s.insert(id);
    }
    s.union(Set::leaves(insts, c, bin))
}

fn arm_true(insts: &Insts, d: Facts, c: V) -> Facts {
    Facts {
        t: d.t.union(atoms(insts, c, Bin::And)),
        f: d.f,
    }
}

fn arm_false(insts: &Insts, d: Facts, c: V) -> Facts {
    Facts {
        t: d.t,
        f: d.f.union(atoms(insts, c, Bin::Or)),
    }
}

fn is_i1_and(m: &Module, i: u32) -> Option<(V, V)> {
    match m.insts[i as usize].op {
        Op::Bin(Bin::And, a, b)
            if matches!(m.types[m.insts[i as usize].ty.0 as usize], TypeDef::Int(1)) =>
        {
            Some((a, b))
        }
        _ => None,
    }
}

fn can_propagate(m: &Module, funcs: &[Func], effects: &[Effect], i: u32) -> bool {
    let inst = &m.insts[i as usize];
    match &inst.op {
        Op::Bin(op, _, _) => match m.types[inst.ty.0 as usize] {
            TypeDef::Float | TypeDef::Double => {
                matches!(op, Bin::Add | Bin::Sub | Bin::Mul | Bin::SDiv | Bin::URem)
            }
            TypeDef::Int(_) => {
                matches!(op, Bin::Add | Bin::Sub | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
            }
            _ => false,
        },
        Op::Cast(cast, _) => matches!(
            cast,
            Cast::Trunc | Cast::ZExt | Cast::SExt | Cast::UiToFp | Cast::SiToFp | Cast::Bitcast
        ),
        Op::Cmp(..) | Op::Extract(..) | Op::Select(..) => true,
        Op::Call(f, args) => {
            if effects[*f as usize] != Effect::Pure {
                return false;
            }
            let name = funcs[*f as usize].name.as_str();
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            m.is_speculatable_pure_call(name, args)
        }
        _ => false,
    }
}

fn const_is_defined(m: &Module, c: u32, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    match m.consts.get(c as usize) {
        Some((_, Const::Int(_) | Const::Float(_))) => true,
        Some((_, Const::Aggregate(fields))) => {
            fields.iter().all(|&id| const_is_defined(m, id, depth - 1))
        }
        Some((_, Const::Undef)) | None => false,
    }
}

/// Bounded defined-leaf poison-free cone check for eager `and(a, b)` refinement.
/// Unlike select-arm demand (where `select` masks unselected poison), eager
/// `and(false, poison)` yields `poison`: loads and `Effect::Reads` calls are
/// NOT accepted as unconditionally defined leaves (`ASTRA_BATCH_2_SHADERS.md` Item 6.4).
fn is_poison_free_cone(m: &Module, effects: &[Effect], v: V, depth: u8) -> bool {
    match v {
        V::Global(_) | V::Func(_) => true,
        V::Const(c) => const_is_defined(m, c, depth),
        V::Inst(id) => {
            if depth == 0 {
                return false;
            }
            let inst = &m.insts[id as usize];
            if let Op::Call(f, _) = &inst.op {
                let name = m.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if matches!(
                    name,
                    "threadId.i32"
                        | "threadIdInGroup.i32"
                        | "groupId.i32"
                        | "flattenedThreadIdInGroup.i32"
                ) {
                    return true;
                }
            }
            if !can_propagate(m, &m.funcs, effects, id) {
                return false;
            }
            let mut ok = true;
            for_each_operand(&inst.op, |op_v| {
                if ok {
                    ok = is_poison_free_cone(m, effects, op_v, depth - 1);
                }
            });
            ok
        }
    }
}

impl Module {
    /// Monotone guarded-demand simplification over `select` chains and `and` guards.
    pub(super) fn simplify_guarded_uses(&mut self) -> bool {
        if self.blocks.is_empty() || self.insts.is_empty() {
            return false;
        }
        let tree = self.dominator_tree();
        let effects = self.effects();
        let mut def_block = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_block[i as usize] = b;
            }
        }

        let mut demand: Vec<Option<Facts>> = vec![None; self.insts.len()];
        let mut in_work = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let push = |demand: &mut [Option<Facts>],
                    in_work: &mut [bool],
                    work: &mut Vec<u32>,
                    v: V,
                    d: Facts| {
            if let V::Inst(idx) = v {
                let u = idx as usize;
                if def_block[u] != usize::MAX {
                    let merged = join(demand[u], d);
                    if Some(merged) != demand[u] {
                        demand[u] = Some(merged);
                        if !in_work[u] {
                            in_work[u] = true;
                            work.push(idx);
                        }
                    }
                }
            }
        };

        for &b in &tree.order {
            for &i in &self.blocks[b].body {
                if self.has_effect(&effects, i) {
                    push(&mut demand, &mut in_work, &mut work, V::Inst(i), Facts::NONE);
                }
            }
            if let Some(Term::CondBr(c, ..)) = self.blocks[b].term {
                push(&mut demand, &mut in_work, &mut work, c, Facts::NONE);
            }
        }

        while let Some(i) = work.pop() {
            in_work[i as usize] = false;
            let Some(d) = demand[i as usize] else { continue };
            if let Some((a, b)) = is_i1_and(self, i) {
                let (first, second) = if a <= b { (a, b) } else { (b, a) };
                push(&mut demand, &mut in_work, &mut work, first, d);
                let sd = if is_poison_free_cone(self, &effects, second, 8) {
                    arm_true(&self.insts, d, first)
                } else {
                    d
                };
                push(&mut demand, &mut in_work, &mut work, second, sd);
                continue;
            }
            match &self.insts[i as usize].op {
                &Op::Select(c, t, f) => {
                    if let Some(want) = implied_cond(self, c, &d) {
                        push(&mut demand, &mut in_work, &mut work, c, Facts::NONE);
                        push(&mut demand, &mut in_work, &mut work, if want { t } else { f }, d);
                    } else {
                        push(&mut demand, &mut in_work, &mut work, c, d);
                        let td = arm_true(&self.insts, d, c);
                        let fd = arm_false(&self.insts, d, c);
                        push(&mut demand, &mut in_work, &mut work, t, td);
                        push(&mut demand, &mut in_work, &mut work, f, fd);
                    }
                }
                Op::Phi(inc) => {
                    let pb = def_block[i as usize];
                    let prop = Facts {
                        t: d.t.filter_dom(&def_block, &tree.idom, pb),
                        f: d.f.filter_dom(&def_block, &tree.idom, pb),
                    };
                    for &(v, _) in inc {
                        push(&mut demand, &mut in_work, &mut work, v, prop);
                    }
                }
                op => {
                    let prop = if can_propagate(self, &self.funcs, &effects, i) {
                        d
                    } else {
                        Facts::NONE
                    };
                    for_each_operand(op, |v| {
                        push(&mut demand, &mut in_work, &mut work, v, prop);
                    });
                }
            }
        }

        let (true_k, false_k) = (self.bool(true), self.bool(false));
        let subst = |m: &Module, mut v: V, d: &Facts| -> V {
            if !d.known() {
                return v;
            }
            while let V::Inst(s) = v
                && let Op::Select(c, t, f) = m.insts[s as usize].op
                && let Some(want) = implied_cond(m, c, d)
            {
                v = if want { t } else { f };
            }
            match implied_cond(m, v, d) {
                Some(true) => true_k,
                Some(false) => false_k,
                None => v,
            }
        };
        let mut changed = false;

        // Phis first, then bodies in reverse dominator order and reverse
        // instruction order: every consumer reads a select's operands before
        // that select is rewritten.
        for &b in &tree.order {
            for n in 0..self.blocks[b].phis.len() {
                let p = self.blocks[b].phis[n];
                let Some(d) = demand[p as usize] else { continue };
                let pd = Facts {
                    t: d.t.filter_dom(&def_block, &tree.idom, b),
                    f: d.f.filter_dom(&def_block, &tree.idom, b),
                };
                if !pd.known() {
                    continue;
                }
                let Op::Phi(ref inc) = self.insts[p as usize].op else {
                    continue;
                };
                let mut updated: Option<Vec<(V, usize)>> = None;
                for (idx, &(v, _)) in inc.iter().enumerate() {
                    let nv = subst(self, v, &pd);
                    if nv != v {
                        updated.get_or_insert_with(|| inc.clone())[idx].0 = nv;
                    }
                }
                if let Some(buf) = updated {
                    self.insts[p as usize].op = Op::Phi(buf);
                    changed = true;
                }
            }
        }

        for &b in tree.order.iter().rev() {
            for n in (0..self.blocks[b].body.len()).rev() {
                let i = self.blocks[b].body[n];
                let Some(d) = demand[i as usize] else { continue };
                if let Some((a, b2)) = is_i1_and(self, i) {
                    let (a_first, first, second) =
                        if a <= b2 { (true, a, b2) } else { (false, b2, a) };
                    let sd = if is_poison_free_cone(self, &effects, second, 8) {
                        arm_true(&self.insts, d, first)
                    } else {
                        d
                    };
                    let nfirst = subst(self, first, &d);
                    let nsecond = subst(self, second, &sd);
                    let (na, nb) = if a_first {
                        (nfirst, nsecond)
                    } else {
                        (nsecond, nfirst)
                    };
                    if (na, nb) != (a, b2) {
                        self.insts[i as usize].op = Op::Bin(Bin::And, na, nb);
                        changed = true;
                    }
                    continue;
                }
                match self.insts[i as usize].op {
                    Op::Select(c, t, f) => {
                        if implied_cond(self, c, &d).is_some() {
                            // Every live consumer unwraps `i` directly.
                            continue;
                        }
                        let td = arm_true(&self.insts, d, c);
                        let fd = arm_false(&self.insts, d, c);
                        let nc = subst(self, c, &d);
                        let nt = subst(self, t, &td);
                        let nf = subst(self, f, &fd);
                        if (nc, nt, nf) != (c, t, f) {
                            self.insts[i as usize].op = Op::Select(nc, nt, nf);
                            changed = true;
                        }
                    }
                    _ => {
                        if !d.known() || !can_propagate(self, &self.funcs, &effects, i) {
                            continue;
                        }
                        let mut op = self.insts[i as usize].op.clone();
                        let mut inst_changed = false;
                        map_operands(&mut op, |v| {
                            let nv = subst(self, v, &d);
                            inst_changed |= nv != v;
                            nv
                        });
                        if inst_changed {
                            self.insts[i as usize].op = op;
                            changed = true;
                        }
                    }
                }
            }
        }
        changed |= self.simplify_defined_int_projections(&tree.order, &effects);
        changed
    }

    /// Conservative upper bound of bits that may be `1` in a defined lane-local
    /// integer expression (`depth`-bounded). Never inspects wave/memory/effect
    /// calls, floats, or `undef` (returns full width mask when unknown).
    fn possible_one_bits(&self, v: V, bits: u32, depth: u8) -> u64 {
        let all = mask(bits);
        if let Some((kb, kv)) = self.int_k(v)
            && kb == bits
        {
            return kv & all;
        }
        let V::Inst(id) = v else { return all };
        if depth == 0 {
            return all;
        }
        match self.insts[id as usize].op {
            Op::Bin(Bin::And, a, b) => {
                self.possible_one_bits(a, bits, depth - 1)
                    & self.possible_one_bits(b, bits, depth - 1)
            }
            Op::Bin(Bin::Or, a, b) => {
                (self.possible_one_bits(a, bits, depth - 1)
                    | self.possible_one_bits(b, bits, depth - 1))
                    & all
            }
            Op::Bin(Bin::Shl, a, b) => {
                if let Some((_, s)) = self.int_k(b)
                    && s < u64::from(bits)
                {
                    (self.possible_one_bits(a, bits, depth - 1) << s) & all
                } else {
                    all
                }
            }
            Op::Bin(Bin::LShr, a, b) => {
                if let Some((_, s)) = self.int_k(b)
                    && s < u64::from(bits)
                {
                    self.possible_one_bits(a, bits, depth - 1) >> s
                } else {
                    all
                }
            }
            Op::Cast(Cast::ZExt, x) => {
                if let Some(from) = self.int_bits(self.type_of(x))
                    && from <= bits
                {
                    self.possible_one_bits(x, from, depth - 1) & mask(from)
                } else {
                    all
                }
            }
            Op::Select(_, t, f) => {
                (self.possible_one_bits(t, bits, depth - 1)
                    | self.possible_one_bits(f, bits, depth - 1))
                    & all
            }
            _ => all,
        }
    }

    /// True when defined lane-local integer values `n` and `o` are provably
    /// bit-for-bit identical on every bit set in `demand_mask` (e.g., `n` is
    /// a halfword overwrite `(o & ~M) | (x & M)` disjoint from `demand_mask`).
    fn agrees_on_mask(&self, n: V, o: V, bits: u32, demand_mask: u64, depth: u8) -> bool {
        if demand_mask == 0 || n == o {
            return true;
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(id) = n else { return false };
        match self.insts[id as usize].op {
            Op::Bin(Bin::Or, a, b) => {
                if (self.possible_one_bits(a, bits, depth - 1) & demand_mask) == 0
                    && self.agrees_on_mask(b, o, bits, demand_mask, depth - 1)
                {
                    return true;
                }
                if (self.possible_one_bits(b, bits, depth - 1) & demand_mask) == 0
                    && self.agrees_on_mask(a, o, bits, demand_mask, depth - 1)
                {
                    return true;
                }
                false
            }
            Op::Bin(Bin::And, a, b) => {
                if let Some((_, k)) = self.int_k(b)
                    && (demand_mask & !k) == 0
                {
                    return self.agrees_on_mask(a, o, bits, demand_mask, depth - 1);
                }
                if let Some((_, k)) = self.int_k(a)
                    && (demand_mask & !k) == 0
                {
                    return self.agrees_on_mask(b, o, bits, demand_mask, depth - 1);
                }
                false
            }
            Op::Select(_, t, f) => {
                self.agrees_on_mask(t, o, bits, demand_mask, depth - 1)
                    && self.agrees_on_mask(f, o, bits, demand_mask, depth - 1)
            }
            _ => false,
        }
    }

    /// Defined lane-local integer bit-projection simplifications
    /// (`ASTRA_V09_PHASE2_SHADER_GATE.md` §2):
    /// - Strips disjoint `or` arms under a constant `and` mask or `lshr` shift
    ///   (e.g., low/high halfword projections from packed `(L & 0xffff) | ((H & 0xffff) << 16)`).
    /// - Eliminates a `select(P, N, O)` under a demanded bit mask `K` ONLY when
    ///   `N` and `O` provably agree on every bit in `K`, preserving `O` on
    ///   inactive lanes and never touching `f16` conversions, wave ops, loads,
    ///   or potentially undef/poison values.
    fn simplify_defined_int_projections(&mut self, order: &[usize], effects: &[Effect]) -> bool {
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any = false;

        for &b in order {
            for idx in 0..self.blocks[b].body.len() {
                let id = self.blocks[b].body[idx];
                let ty = self.insts[id as usize].ty;
                let Some(bits) = self.int_bits(ty).filter(|&w| w <= 32) else {
                    continue;
                };
                let all = mask(bits);
                match self.insts[id as usize].op {
                    Op::Bin(Bin::And, a, b2) => {
                        let Some((src, mask_v, k)) = self
                            .int_k(b2)
                            .map(|(_, k)| (a, b2, k & all))
                            .or_else(|| self.int_k(a).map(|(_, k)| (b2, a, k & all)))
                        else {
                            continue;
                        };
                        if !is_poison_free_cone(self, effects, src, 8) {
                            continue;
                        }
                        let mut cur = src;
                        // Unwrap disjoint `or` / agreeing `select` layers under mask `k`.
                        for _ in 0..8 {
                            let V::Inst(sid) = cur else { break };
                            match self.insts[sid as usize].op {
                                Op::Bin(Bin::Or, x, y) => {
                                    if (self.possible_one_bits(x, bits, 6) & k) == 0 {
                                        cur = y;
                                    } else if (self.possible_one_bits(y, bits, 6) & k) == 0 {
                                        cur = x;
                                    } else {
                                        break;
                                    }
                                }
                                Op::Select(_, t, f) => {
                                    if self.agrees_on_mask(t, f, bits, k, 6) {
                                        cur = f;
                                    } else if self.agrees_on_mask(f, t, bits, k, 6) {
                                        cur = t;
                                    } else {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                        if (self.possible_one_bits(cur, bits, 6) & (all & !k)) == 0 {
                            repl[id as usize] = Some(cur);
                            any = true;
                        } else if cur != src {
                            self.insts[id as usize].op = Op::Bin(Bin::And, cur, mask_v);
                            any = true;
                        }
                    }
                    Op::Bin(Bin::LShr, src, shift) => {
                        let Some((_, s)) = self.int_k(shift) else {
                            continue;
                        };
                        if s == 0 || s >= u64::from(bits) {
                            continue;
                        }
                        if !is_poison_free_cone(self, effects, src, 8) {
                            continue;
                        }
                        let demand = (all.wrapping_shl(s as u32)) & all;
                        let mut cur = src;
                        for _ in 0..8 {
                            let V::Inst(sid) = cur else { break };
                            match self.insts[sid as usize].op {
                                Op::Bin(Bin::Or, x, y) => {
                                    if (self.possible_one_bits(x, bits, 6) & demand) == 0 {
                                        cur = y;
                                    } else if (self.possible_one_bits(y, bits, 6) & demand) == 0 {
                                        cur = x;
                                    } else {
                                        break;
                                    }
                                }
                                Op::Select(_, t, f) => {
                                    if self.agrees_on_mask(t, f, bits, demand, 6) {
                                        cur = f;
                                    } else if self.agrees_on_mask(f, t, bits, demand, 6) {
                                        cur = t;
                                    } else {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                        if cur != src {
                            self.insts[id as usize].op = Op::Bin(Bin::LShr, cur, shift);
                            any = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        if repl.iter().any(Option::is_some) {
            for blk in &mut self.blocks {
                blk.body.retain(|&i| repl[i as usize].is_none());
            }
            self.rewrite_values(&repl);
        }
        any
    }
}

#[cfg(test)]
mod projection_tests {
    use super::super::super::{Attr, Bin, Module, Op, Term, V, pred};

    #[test]
    fn halfword_pack_and_guarded_other_half_preserve_exact_bits() {
        // Exhaustive check of Astra Gate 2A §2 algebraic rule over all 65,536 halfword pairs
        // plus `O = 0xdeadbeef`, `L = 0x3c00` low-write under predicate `P`.
        for h in 0u32..=0xFFFF {
            let l = h ^ 0xA55A;
            let packed = (l & 0xFFFF) | ((h & 0xFFFF) << 16);
            assert_eq!(packed & 0xFFFF, l);
            assert_eq!(packed >> 16, h);
        }
        let old = 0xDEAD_BEEFu32;
        let low_write = (old & 0xFFFF_0000) | 0x3C00;
        assert_eq!(low_write, 0xDEAD_3C00);
        // Active P -> 0xdead3c00, inactive P -> 0xdeadbeef; high half is 0xdead in both!
        assert_eq!(low_write >> 16, old >> 16);
        assert_eq!(old >> 16, 0xDEAD);

        // Build IR: `n = (o & 0xffff0000) | (l & 0xffff)`, `sel = select(p, n, o)`,
        // high projection `lshr(sel, 16)` folds to `lshr(o, 16)`, while low projection
        // `and(sel, 0xffff)` MUST stay dependent on `sel` (so inactive lanes keep `o`).
        let mut m = Module::default();
        let i32t = m.int(32);
        let i1t = m.int(1);
        let void = m.void();
        let b = m.new_block();
        let sink = m.declare("sink", void, &[i32t, i32t], Some(Attr::NoUnwind));
        let k_hi = m.i32(0xFFFF_0000);
        let k_lo = m.i32(0x0000_FFFF);
        let k16 = m.i32(16);
        let o = m.i32(0xDEAD_BEEF);
        let l = m.i32(0x0000_3C00);
        let tid = m.declare("dx.op.threadId.i32", i32t, &[i32t, i32t], Some(Attr::ReadNone));
        let op93 = m.i32(93);
        let k0 = m.i32(0);
        let lane = m.call(b, tid, vec![op93, k0]);
        let p = m.cmp(b, pred::EQ, lane, k0);
        let keep_hi = m.bin(b, Bin::And, o, k_hi);
        let masked_l = m.bin(b, Bin::And, l, k_lo);
        let n = m.bin(b, Bin::Or, keep_hi, masked_l);
        let sel = m.select(b, p, n, o);
        let hi_proj = m.bin(b, Bin::LShr, sel, k16);
        let lo_proj = m.bin(b, Bin::And, sel, k_lo);
        let _ = m.call(b, sink, vec![hi_proj, lo_proj]);
        m.terminate(b, Term::Ret);
        let _ = i1t;

        assert!(m.simplify_guarded_uses());
        let V::Inst(hi_id) = hi_proj else { unreachable!() };
        assert!(
            matches!(m.insts[hi_id as usize].op, Op::Bin(Bin::LShr, src, _) if src == o),
            "high projection of low-only guarded write must unwrap select directly to `o`"
        );
        let V::Inst(lo_id) = lo_proj else { unreachable!() };
        assert!(
            matches!(m.insts[lo_id as usize].op, Op::Bin(Bin::And, src, _) if src == sel),
            "low projection must keep guarded select so inactive lanes retain `o`"
        );
    }

    #[test]
    fn refuses_wave_op_and_undef_in_bit_projections() {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let b = m.new_block();
        let rla = m.declare("dx.op.waveReadLaneAt.i32", i32t, &[i32t, i32t, i32t], Some(Attr::NoUnwind));
        let sink = m.declare("sink", void, &[i32t, i32t], Some(Attr::NoUnwind));
        let op117 = m.i32(117);
        let k0 = m.i32(0);
        let k_lo = m.i32(0xFFFF);
        let k_hi = m.i32(0xFFFF_0000);
        let u = m.undef(i32t);
        let w = m.call(b, rla, vec![op117, k0, k0]);
        let or_w = m.bin(b, Bin::Or, w, k_hi);
        let proj_w = m.bin(b, Bin::And, or_w, k_lo);
        let or_u = m.bin(b, Bin::Or, u, k_hi);
        let proj_u = m.bin(b, Bin::And, or_u, k_lo);
        let _ = m.call(b, sink, vec![proj_w, proj_u]);
        m.terminate(b, Term::Ret);

        assert!(
            !m.simplify_guarded_uses(),
            "wave ops and undef must never be folded by bit projections"
        );
    }
}
