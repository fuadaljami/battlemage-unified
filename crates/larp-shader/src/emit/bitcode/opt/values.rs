//! Bounded integer `VALUES` pass (`ASTRA_V09_PHASE2_SHADER_GATE.md` §4d).
//!
//! Tracks defined integer SSA values of width `<= 32` bits with at most [`MANY`]
//! (`16`) concrete candidates before widening to `ANY` (unknown).
//!
//! Strictly obeys Astra Gate 2A §4d:
//! - Defined integer SSA only (`Op::Bin`, `Op::Cmp`, `Op::Select`, `Op::Cast`
//!   of `ZExt | SExt | Trunc`, and `Op::Phi` with same-definition edge filtering).
//! - All calls (including wave/quad ballots, `waveReadLaneFirst`, `rayQuery`,
//!   loads, stores, atomics, barriers), `Const::Undef`, unsafe shifts (`>= bits`),
//!   and division/remainder by zero are conservatively treated as `ANY` (opaque).
//! - Never replaces calls, terminators, or provisional non-converged values.

use super::super::{Bin, Cast, Module, Op, Term, V, pred};
use super::{int_bin, int_cmp, mask, signed};

/// Maximum concrete candidate values tracked per integer SSA value.
const MANY: usize = 16;

/// How often a loop-header phi may grow before checking whether a loop test
/// bounds it.
const GROWN: u8 = 4;

/// Maximum depth when inspecting a branch condition for edge refinement.
const DEPTH: u32 = 8;

/// Sorted set of up to [`MANY`] concrete `u32` values, or `ANY` (`n == u8::MAX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Values {
    n: u8,
    v: [u32; MANY],
}

impl Values {
    const NONE: Self = Self {
        n: 0,
        v: [0; MANY],
    };
    const ANY: Self = Self {
        n: u8::MAX,
        v: [0; MANY],
    };

    fn one(x: u32) -> Self {
        let mut s = Self::NONE;
        s.add(x);
        s
    }

    fn either() -> Self {
        let mut s = Self::one(0);
        s.add(1);
        s
    }

    fn any(&self) -> bool {
        self.n == u8::MAX
    }

    fn list(&self) -> &[u32] {
        if self.any() {
            &[]
        } else {
            &self.v[..usize::from(self.n)]
        }
    }

    fn only(&self) -> Option<u32> {
        match self.list() {
            &[x] => Some(x),
            _ => None,
        }
    }

    fn has(&self, x: u32) -> bool {
        self.any() || self.list().contains(&x)
    }

    fn add(&mut self, x: u32) {
        if self.any() {
            return;
        }
        let n = usize::from(self.n);
        let Err(at) = self.v[..n].binary_search(&x) else {
            return;
        };
        if n == MANY {
            *self = Self::ANY;
            return;
        }
        self.v.copy_within(at..n, at + 1);
        self.v[at] = x;
        self.n += 1;
    }

    fn join(&mut self, other: &Self) {
        if other.any() {
            *self = Self::ANY;
            return;
        }
        for &x in other.list() {
            self.add(x);
        }
    }

    /// For `i1`: `ANY` represents `{0, 1}`.
    fn bit(self) -> Self {
        if self.any() { Self::either() } else { self }
    }

    /// Cartesian image under `f`; `NONE` if either input is `NONE`, `ANY` if
    /// either input is `ANY` or `f` yields `None` (undefined/unsafe) on any pair.
    fn with(&self, other: &Self, f: impl Fn(u32, u32) -> Option<u32>) -> Self {
        if self.n == 0 || other.n == 0 {
            return Self::NONE;
        }
        if self.any() || other.any() {
            return Self::ANY;
        }
        let mut r = Self::NONE;
        for &x in self.list() {
            for &y in other.list() {
                match f(x, y) {
                    Some(z) => r.add(z),
                    None => return Self::ANY,
                }
            }
        }
        r
    }
}

struct Walk<'a> {
    m: &'a Module,
    seen: Vec<Values>,
}

impl Walk<'_> {
    fn bits(&self, v: V) -> Option<u32> {
        self.m.int_bits(self.m.type_of(v)).filter(|&b| b <= 32)
    }

    fn of(&self, v: V) -> Values {
        match v {
            V::Inst(i) => self.seen[i as usize],
            _ => match self.bits(v).and_then(|_| self.m.int_k(v)) {
                Some((_, k)) => Values::one(k as u32),
                // Undef, floats, globals, funcs, >32-bit ints: always unknown.
                None => Values::ANY,
            },
        }
    }

    fn bin(op: Bin, bits: u32, a: &Values, b: &Values) -> Values {
        a.with(b, |x, y| {
            int_bin(op, bits, u64::from(x), u64::from(y)).map(|r| r as u32)
        })
    }

    fn cmp(p: u8, bits: Option<u32>, a: &Values, b: &Values) -> Values {
        match bits {
            Some(bits) if (pred::EQ..=pred::SLE).contains(&p) => a
                .with(b, |x, y| {
                    Some(u32::from(int_cmp(p, bits, u64::from(x), u64::from(y))))
                })
                .bit(),
            _ => Values::either(),
        }
    }

    /// Evaluates one non-phi instruction. All calls (wave, quad, memory,
    /// loads, ray queries) and memory ops return `Values::ANY`.
    fn made(&self, i: u32) -> Values {
        let inst = &self.m.insts[i as usize];
        let Some(bits) = self.bits(V::Inst(i)) else {
            return Values::ANY;
        };
        let r = match inst.op {
            Op::Bin(op, a, b) if bits == 1 => {
                Self::bin(op, 1, &self.of(a).bit(), &self.of(b).bit())
            }
            Op::Bin(op, a, b) => Self::bin(op, bits, &self.of(a), &self.of(b)),
            Op::Cmp(p, a, b) => Self::cmp(p, self.bits(a), &self.of(a), &self.of(b)),
            Op::Select(c, t, f) => {
                let c = self.of(c).bit();
                let mut r = Values::NONE;
                if c.has(1) {
                    r.join(&self.of(t));
                }
                if c.has(0) {
                    r.join(&self.of(f));
                }
                r
            }
            Op::Cast(op @ (Cast::ZExt | Cast::SExt | Cast::Trunc), x) => match self.bits(x) {
                Some(from) if !self.of(x).any() => {
                    let mut r = Values::NONE;
                    for &xv in self.of(x).list() {
                        let xv = u64::from(xv);
                        let xv = if op == Cast::SExt {
                            signed(from, xv) as u64
                        } else {
                            xv
                        };
                        r.add((xv & mask(bits)) as u32);
                    }
                    r
                }
                _ => Values::ANY,
            },
            // Calls (including wave/quad ballots, first-lane reads, loads, ray
            // queries), loads, atomics, extracts, bitcasts: strictly opaque.
            _ => Values::ANY,
        };
        if bits == 1 { r.bit() } else { r }
    }

    /// Pure SSA edge refinement for condition `c` when `v == x` at the end of
    /// a block. Never looks through phis or wave/quad calls.
    fn when(&self, c: V, v: V, x: u32, depth: u32) -> Values {
        if c == v {
            return Values::one(x);
        }
        let all = self.of(c).bit();
        let (V::Inst(i), Some(depth)) = (c, depth.checked_sub(1)) else {
            return all;
        };
        match self.m.insts[i as usize].op {
            Op::Bin(op, a, b) => Self::bin(
                op,
                1,
                &self.when(a, v, x, depth),
                &self.when(b, v, x, depth),
            ),
            Op::Cmp(p, a, b) => {
                let side = |o: V| if o == v { Values::one(x) } else { self.of(o) };
                Self::cmp(p, self.bits(a), &side(a), &side(b))
            }
            _ => all,
        }
    }

    /// Collects pure integer comparisons directly in condition `c`.
    /// Wave/quad calls remain opaque.
    fn compared(&self, c: V, out: &mut Vec<(V, V)>, depth: u32) {
        let (V::Inst(i), Some(depth)) = (c, depth.checked_sub(1)) else {
            return;
        };
        match self.m.insts[i as usize].op {
            Op::Bin(_, a, b) => {
                self.compared(a, out, depth);
                self.compared(b, out, depth);
            }
            Op::Cmp(_, a, b) => out.extend([(a, b), (b, a)]),
            _ => {}
        }
    }

    fn stops(&self, i: u32, now: &Values, tested: &[Vec<(V, V)>]) -> bool {
        let Op::Phi(incoming) = &self.m.insts[i as usize].op else {
            return false;
        };
        let &[low, .., high] = now.list() else {
            return true;
        };
        let far = u64::from(high - low) * MANY as u64 / (now.list().len() as u64 - 1);
        incoming.iter().any(|&(v, from)| {
            tested[from].iter().filter(|t| t.0 == v).any(|t| {
                let near = |&k: &u32| u64::from(k.abs_diff(low).min(k.abs_diff(high))) <= far;
                self.of(t.1).list().iter().any(near)
            })
        })
    }

    fn joined(&self, i: u32, b: usize, runs: &[bool], tested: &[Vec<(V, V)>]) -> Values {
        let Op::Phi(incoming) = &self.m.insts[i as usize].op else {
            return Values::ANY;
        };
        if self.bits(V::Inst(i)).is_none() {
            return Values::ANY;
        }
        let mut r = Values::NONE;
        for &(v, from) in incoming {
            if !runs[from] {
                continue;
            }
            let there = self.of(v);
            match self.m.blocks[from].term {
                Some(Term::CondBr(c, t, f)) if t != f => {
                    let side = u32::from(t == b);
                    if !self.of(c).bit().has(side) {
                        continue;
                    }
                    if there.any() || !tested[from].iter().any(|t| t.0 == v) {
                        r.join(&there);
                        continue;
                    }
                    for &x in there.list() {
                        if self.when(c, v, x, DEPTH).has(side) {
                            r.add(x);
                        }
                    }
                }
                _ => r.join(&there),
            }
        }
        r
    }
}

impl Module {
    /// Bounded integer `VALUES` pass: replaces defined integer SSA values
    /// proven to hold a single constant (and `select`s whose condition holds a
    /// single constant) in modules with a constant-initialized loop counter.
    pub(super) fn fold_few_values(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let tree = self.dominator_tree();
        let counts = tree.order.iter().any(|&b| {
            let again = |p: usize| super::dominates(&tree.idom, b, p);
            tree.preds[b].iter().any(|&p| again(p))
                && self.blocks[b].phis.iter().any(|&p| {
                    matches!(&self.insts[p as usize].op, Op::Phi(incoming)
                        if incoming.iter().any(|&(v, from)| tree.idom[from] != usize::MAX
                            && !again(from)
                            && self.int_k(v).is_some()))
                })
        });
        if !counts {
            return false;
        }

        let mut walk = Walk {
            m: &*self,
            seen: vec![Values::NONE; self.insts.len()],
        };
        let tested: Vec<Vec<(V, V)>> = self
            .blocks
            .iter()
            .map(|blk| {
                let mut out = Vec::new();
                if let Some(Term::CondBr(c, ..)) = blk.term {
                    walk.compared(c, &mut out, DEPTH);
                }
                out
            })
            .collect();
        let heads: Vec<bool> = (0..self.blocks.len())
            .map(|b| {
                tree.preds[b]
                    .iter()
                    .any(|&p| super::dominates(&tree.idom, b, p))
            })
            .collect();
        let mut grown = vec![0u8; self.insts.len()];
        let mut runs = vec![false; self.blocks.len()];
        runs[0] = true;

        let mut again = true;
        while again {
            again = false;
            for &b in &tree.order {
                if !runs[b] {
                    continue;
                }
                let blk = &self.blocks[b];
                for (n, &i) in blk.phis.iter().chain(&blk.body).enumerate() {
                    let was = walk.seen[i as usize];
                    if was.any() {
                        continue;
                    }
                    let new = if n < blk.phis.len() {
                        walk.joined(i, b, &runs, &tested)
                    } else {
                        walk.made(i)
                    };
                    let mut now = was;
                    now.join(&new);
                    if now != was {
                        if n < blk.phis.len() && heads[b] && !now.any() {
                            grown[i as usize] += 1;
                            if grown[i as usize] >= GROWN && !walk.stops(i, &now, &tested) {
                                now = Values::ANY;
                            }
                        }
                        walk.seen[i as usize] = now;
                        again = true;
                    }
                }
                let to = match blk.term {
                    Some(Term::Br(t)) => [Some(t), None],
                    Some(Term::CondBr(c, t, f)) => {
                        let c = walk.of(c).bit();
                        [c.has(1).then_some(t), c.has(0).then_some(f)]
                    }
                    _ => [None, None],
                };
                for t in to.into_iter().flatten() {
                    again |= !runs[t];
                    runs[t] = true;
                }
            }
        }

        enum Is {
            Number(u32),
            Value(V),
        }
        let mut found: Vec<(u32, Is)> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !runs[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                // Never replace calls (wave/quad/memory/effects) or memory ops.
                if matches!(
                    self.insts[i as usize].op,
                    Op::Call(..) | Op::Load(..) | Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..)
                ) {
                    continue;
                }
                if let Some(x) = walk.seen[i as usize].only() {
                    found.push((i, Is::Number(x)));
                } else if let Op::Select(c, t, f) = self.insts[i as usize].op
                    && let Some(side) = walk.of(c).only()
                {
                    found.push((i, Is::Value(if side != 0 { t } else { f })));
                }
            }
        }
        if found.is_empty() {
            return false;
        }
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        for (i, is) in found {
            repl[i as usize] = Some(match is {
                Is::Number(x) => {
                    let ty = self.insts[i as usize].ty;
                    let bits = self.int_bits(ty).expect("an integer");
                    self.k(ty, bits, u64::from(x))
                }
                Is::Value(v) => v,
            });
        }
        for blk in &mut self.blocks {
            blk.body.retain(|&i| repl[i as usize].is_none());
            blk.phis.retain(|&i| repl[i as usize].is_none());
        }
        self.rewrite_values(&repl);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{Attr, Bin, Cast, Module, Op, Term, V, pred};

    fn resolve_value(m: &Module, v: V) -> Option<u32> {
        m.int_k(v).map(|(_, k)| k as u32)
    }

    #[test]
    fn folds_indexed_select_outside_bounded_loop_0_to_11() {
        // Loop counter i = 0..11 (exits when i + 1 == 12); checks `i == 12`
        // (always false -> select collapses to old) while `i == 5` stays live.
        let mut m = Module::default();
        let i32t = m.int(32);
        let i1t = m.int(1);
        let void = m.void();
        let entry = m.new_block();
        let head = m.new_block();
        let exit = m.new_block();

        let sink = m.declare("sink", void, &[i32t, i32t], Some(Attr::NoUnwind));
        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k5 = m.i32(5);
        let k12 = m.i32(12);
        let old_v = m.i32(0x1111);
        let new_v = m.i32(0x2222);

        m.terminate(entry, Term::Br(head));
        let phi_i = m.phi(head, i32t);
        let is_12 = m.cmp(head, pred::EQ, phi_i, k12);
        let sel_12 = m.select(head, is_12, new_v, old_v);
        let is_5 = m.cmp(head, pred::EQ, phi_i, k5);
        let sel_5 = m.select(head, is_5, new_v, old_v);
        let _ = m.call(head, sink, vec![sel_12, sel_5]);
        let next = m.bin(head, Bin::Add, phi_i, k1);
        let cont = m.cmp(head, pred::NE, next, k12);
        m.set_phi(phi_i, vec![(k0, entry), (next, head)]);
        m.terminate(head, Term::CondBr(cont, head, exit));
        m.terminate(exit, Term::Ret);
        let _ = i1t;

        assert!(m.fold_few_values());
        let call_args = m.blocks[head]
            .body
            .iter()
            .find_map(|&id| match &m.insts[id as usize].op {
                Op::Call(_, args) => Some(args.clone()),
                _ => None,
            })
            .expect("sink call preserved");
        assert_eq!(resolve_value(&m, call_args[0]), Some(0x1111), "i == 12 select must fold to old");
        assert!(
            matches!(call_args[1], V::Inst(id) if matches!(m.insts[id as usize].op, Op::Select(..))),
            "i == 5 select must remain live"
        );
    }

    #[test]
    fn widens_at_17_values_and_keeps_select_live() {
        // Counter 0..16 (17 values > MANY=16): widens to ANY, so `i == 20` is NOT folded.
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let entry = m.new_block();
        let head = m.new_block();
        let exit = m.new_block();

        let sink = m.declare("sink", void, &[i32t], Some(Attr::NoUnwind));
        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k17 = m.i32(17);
        let k20 = m.i32(20);
        let a = m.i32(10);
        let b = m.i32(20);

        m.terminate(entry, Term::Br(head));
        let phi_i = m.phi(head, i32t);
        let eq20 = m.cmp(head, pred::EQ, phi_i, k20);
        let sel = m.select(head, eq20, a, b);
        let _ = m.call(head, sink, vec![sel]);
        let next = m.bin(head, Bin::Add, phi_i, k1);
        let cont = m.cmp(head, pred::NE, next, k17);
        m.set_phi(phi_i, vec![(k0, entry), (next, head)]);
        m.terminate(head, Term::CondBr(cont, head, exit));
        m.terminate(exit, Term::Ret);

        assert!(!m.fold_few_values(), "17-value loop must widen to ANY and leave select untouched");
    }

    #[test]
    fn treats_wave_ballot_first_lane_and_rayquery_proceed_as_opaque() {
        let mut m = Module::default();
        let i32t = m.int(32);
        let i1t = m.int(1);
        let void = m.void();
        let entry = m.new_block();
        let head = m.new_block();
        let exit = m.new_block();

        let ballot = m.declare("dx.op.waveAnyTrue", i1t, &[i32t, i1t], Some(Attr::NoUnwind));
        let rlf = m.declare("dx.op.waveReadLaneFirst.i32", i32t, &[i32t, i32t], Some(Attr::NoUnwind));
        let proceed = m.declare("dx.op.rayQuery_Proceed", i1t, &[i32t, i32t], Some(Attr::NoUnwind));
        let sink = m.declare("sink", void, &[i32t, i32t, i32t], Some(Attr::NoUnwind));

        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k4 = m.i32(4);
        let kt = m.bool(true);
        let op113 = m.i32(113);
        let op118 = m.i32(118);
        let op180 = m.i32(180);

        m.terminate(entry, Term::Br(head));
        let phi_i = m.phi(head, i32t);
        // Even with constant `true` or bounded `phi_i`, wave/query calls MUST stay opaque!
        let b_res = m.call(head, ballot, vec![op113, kt]);
        let r_res = m.call(head, rlf, vec![op118, k1]);
        let p_res = m.call(head, proceed, vec![op180, k0]);
        let s_b = m.select(head, b_res, k1, k0);
        let eq_r = m.cmp(head, pred::EQ, r_res, k1);
        let s_r = m.select(head, eq_r, k1, k0);
        let s_p = m.select(head, p_res, k1, k0);
        let _ = m.call(head, sink, vec![s_b, s_r, s_p]);
        let next = m.bin(head, Bin::Add, phi_i, k1);
        let cont = m.cmp(head, pred::NE, next, k4);
        m.set_phi(phi_i, vec![(k0, entry), (next, head)]);
        m.terminate(head, Term::CondBr(cont, head, exit));
        m.terminate(exit, Term::Ret);

        assert!(!m.fold_few_values(), "waveAnyTrue, waveReadLaneFirst, and rayQuery_Proceed must stay opaque");
        let proceed_count = m.blocks[head]
            .body
            .iter()
            .filter(|&&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if m.funcs[f as usize].name == "dx.op.rayQuery_Proceed"))
            .count();
        assert_eq!(proceed_count, 1);
    }

    #[test]
    fn respects_i16_sext_wrap_and_unsafe_shift_widening() {
        let mut m = Module::default();
        let i32t = m.int(32);
        let i16t = m.int(16);
        let void = m.void();
        let entry = m.new_block();
        let head = m.new_block();
        let exit = m.new_block();
        let sink = m.declare("sink", void, &[i32t, i32t], Some(Attr::NoUnwind));

        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k3 = m.i32(3);
        let k32 = m.i32(32);
        let kneg1 = m.i32(u32::MAX);

        m.terminate(entry, Term::Br(head));
        let phi_i = m.phi(head, i32t);
        // Signed extension of 0xFFFF in i16 must give -1 (0xFFFF_FFFF), NOT 0xFFFF.
        let neg_base = m.bin(head, Bin::Sub, phi_i, k3); // {-3, -2, -1}
        let trunc16 = m.cast(head, Cast::Trunc, neg_base, i16t);
        let sext32 = m.cast(head, Cast::SExt, trunc16, i32t);
        let is_neg = m.cmp(head, pred::SLT, sext32, k0); // always true!
        let sel_sext = m.select(head, is_neg, k1, k0);
        // Unsafe shift by 32 on i32 must yield ANY, never a bogus constant.
        let bad_shl = m.bin(head, Bin::Shl, phi_i, k32);
        let eq_bad = m.cmp(head, pred::EQ, bad_shl, k0);
        let sel_bad = m.select(head, eq_bad, k1, kneg1);
        let _ = m.call(head, sink, vec![sel_sext, sel_bad]);

        let next = m.bin(head, Bin::Add, phi_i, k1);
        let cont = m.cmp(head, pred::NE, next, k3);
        m.set_phi(phi_i, vec![(k0, entry), (next, head)]);
        m.terminate(head, Term::CondBr(cont, head, exit));
        m.terminate(exit, Term::Ret);

        assert!(m.fold_few_values());
        let call_args = m.blocks[head]
            .body
            .iter()
            .find_map(|&id| match &m.insts[id as usize].op {
                Op::Call(_, args) => Some(args.clone()),
                _ => None,
            })
            .expect("sink call preserved");
        assert_eq!(resolve_value(&m, call_args[0]), Some(1), "sext(trunc(-3..-1)) < 0 must fold to 1");
        assert!(
            matches!(call_args[1], V::Inst(id) if matches!(m.insts[id as usize].op, Op::Select(..))),
            "unsafe shift by 32 must widen to ANY and keep select live"
        );
    }
}
