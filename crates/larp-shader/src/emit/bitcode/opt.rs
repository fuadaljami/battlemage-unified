//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//! - [`FIXED`]: a read of a buffer the program cannot change gives the
//!   result of the same read in a block above it (one every path to it has
//!   run), as a value without an effect does: in a program that stores to
//!   no buffer, every buffer read; in any program, the reads of the host's
//!   own tables (the lists of view slots, the views' shifts and strides).
//!   The handles and bounds made from a slot so read are then one value
//!   for [`REUSE`]. A read whose first place is inside a branch or a loop
//!   stays there. Not by the view's kind alone: a program can hold a
//!   writable view of memory its read-only views lie in (one of the whole
//!   graphics heap, where its constants are).
//!
//! Which passes run is `emit::shader_opt()` (`LARP_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::hash::{Hash, Hasher};

use super::{
    Attr, Bin, Cast, Const, Func, FxHashMap, FxHasher, Inst, MdDef, Module, Op, Term, Ty, TypeDef,
    V, for_each_operand, pred, successors,
};
use crate::emit::shader::{ROOT_CBV_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES};

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub const LOADS: u32 = 16;
/// One read for one place of a buffer the program cannot change, over the
/// blocks above it.
pub const FIXED: u32 = 64;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | FIXED;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST;
/// Intel-gated (`INTEL_RAW_LOAD_FUSE`, `C2`) fusion of consecutive same-block
/// `rawBufferLoad` instructions into wider 2..=4 dword `align = 4` loads.
/// Intentionally excluded from [`MODULE`] and [`ALL`] so non-Intel hosts and
/// default `shader_opt()` (`127`) have 0-byte DXIL and cache-key delta.
pub const RAW_FUSE: u32 = 1024;
/// Only requested with RAW_FUSE by the native Intel form. Outside MODULE and ALL.
pub const BOUNDED_BIAS: u32 = 4096;
/// Requested only by Shader::table_passes, outside MODULE and ALL.
pub const HOST_TABLE_HOIST: u32 = 1 << 13;
pub const HOST_TABLE_LCA: u32 = 1 << 14;
/// Intel-gated (`INTEL_LEGACY_MUL_CONST`, `S1a`) exact `Saturate(legacy_mul)` folding
/// and Tier-1 `SignZeroObs` elimination of nonzero normal constant `-0.0` scrubbers.
/// Intentionally excluded from [`MODULE`] and [`ALL`] so non-Intel hosts have 0-byte DXIL delta.
pub const LEGACY_MUL_CLEAN: u32 = 1 << 15;

/// A scalar load's guarded byte address, with the proof specific to its raw SRV.
struct BiasProof {
    clamp: u32,
    sum: V,
    bias: V,
    max: u32,
    delta: Option<u32>,
}

#[derive(Clone, Copy)]
struct HeapLimits {
    title: u32,
    heap: u32,
}

/// Maximum same-block instruction distance from an anchor `rawBufferLoad` to
/// any load fused into it, keeping fused multi-dword live ranges short to avoid
/// Xe2 GRF spills.
const RAW_FUSE_MAX_WINDOW: usize = 64;

/// [`Module::heap_index_kinds`]: the index of a heap handle that is not marked non-uniform.
const UNIFORM_INDEX: u8 = 1;
/// [`Module::heap_index_kinds`]: the index of a heap handle marked non-uniform.
const NON_UNIFORM_INDEX: u8 = 2;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    pub discard: bool,
    pub uav_writes: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
    /// Native 16-bit types (`half` / `i16`) used in final IR.
    pub native_16bit: bool,
}

const EMPTY_SLOT: u32 = u32::MAX;

/// Result of looking up (and inserting on miss) an instruction in [`InstSet`].
#[derive(Debug)]
enum Lookup {
    /// Identical earlier instruction already present in the set.
    Hit(V),
    /// Newly inserted with this hash (pass `(hash, inst_idx)` to [`InstSet::remove`]).
    Inserted(u64),
    /// Instruction kind is not value-numbered (Phi, Store, AtomicRmw, CmpXchg).
    Unkeyable,
}

/// Open-addressed hash set of instruction indices (`u32`) keyed by structural
/// value-numbering equality over `insts` and `types`, with backward-shift
/// deletion (zero tombstones, zero `Key`/`Vec<V>` heap allocations).
#[derive(Default)]
struct InstSet {
    slots: Vec<(u64, u32)>,
    len: usize,
}

#[inline]
fn inst_key_hash(insts: &[Inst], types: &[TypeDef], i: u32) -> Option<u64> {
    let inst = &insts[i as usize];
    let mut h = FxHasher::default();
    match &inst.op {
        Op::Bin(op, a, b) => {
            // Integer sums, products and bit operations whichever way round;
            // float ones as written (which NaN an operation of two NaNs gives
            // is the hardware's choice by operand).
            let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[inst.ty.0 as usize], TypeDef::Int(_));
            let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
            h.add(0);
            h.add(u64::from(*op as u8));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Cast(op, v) => {
            h.add(1);
            h.add(u64::from(*op as u8));
            h.add(u64::from(inst.ty.0));
            v.hash(&mut h);
        }
        Op::Cmp(p, a, b) => {
            h.add(2);
            h.add(u64::from(*p));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Select(c, t, f) => {
            h.add(3);
            c.hash(&mut h);
            t.hash(&mut h);
            f.hash(&mut h);
        }
        Op::Extract(a, n) => {
            h.add(4);
            a.hash(&mut h);
            h.add(u64::from(*n));
        }
        Op::Call(f, args) => {
            h.add(5);
            h.add(u64::from(*f));
            h.add(args.len() as u64);
            for a in args {
                a.hash(&mut h);
            }
        }
        Op::Gep(ty, p, idx) => {
            h.add(6);
            h.add(u64::from(ty.0));
            p.hash(&mut h);
            h.add(idx.len() as u64);
            for x in idx {
                x.hash(&mut h);
            }
        }
        Op::Load(p) => {
            h.add(7);
            p.hash(&mut h);
        }
        _ => return None,
    }
    Some(h.finish())
}

#[inline]
fn inst_key_eq(insts: &[Inst], types: &[TypeDef], a_idx: u32, b_idx: u32) -> bool {
    let ia = &insts[a_idx as usize];
    let ib = &insts[b_idx as usize];
    match (&ia.op, &ib.op) {
        (Op::Bin(op1, x1, y1), Op::Bin(op2, x2, y2)) => {
            if op1 != op2 {
                return false;
            }
            let c1 = matches!(op1, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[ia.ty.0 as usize], TypeDef::Int(_));
            let c2 = matches!(op2, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[ib.ty.0 as usize], TypeDef::Int(_));
            let (x1, y1) = if c1 && y1 < x1 { (*y1, *x1) } else { (*x1, *y1) };
            let (x2, y2) = if c2 && y2 < x2 { (*y2, *x2) } else { (*x2, *y2) };
            x1 == x2 && y1 == y2
        }
        (Op::Cast(op1, v1), Op::Cast(op2, v2)) => op1 == op2 && ia.ty == ib.ty && v1 == v2,
        (Op::Cmp(p1, x1, y1), Op::Cmp(p2, x2, y2)) => p1 == p2 && x1 == x2 && y1 == y2,
        (Op::Select(c1, t1, f1), Op::Select(c2, t2, f2)) => c1 == c2 && t1 == t2 && f1 == f2,
        (Op::Extract(x1, n1), Op::Extract(x2, n2)) => x1 == x2 && n1 == n2,
        (Op::Call(f1, args1), Op::Call(f2, args2)) => f1 == f2 && args1 == args2,
        (Op::Gep(ty1, p1, idx1), Op::Gep(ty2, p2, idx2)) => {
            ty1 == ty2 && p1 == p2 && idx1 == idx2
        }
        (Op::Load(p1), Op::Load(p2)) => p1 == p2,
        _ => false,
    }
}

impl InstSet {
    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(16);
        let mask = new_cap - 1;
        let mut next = vec![(0u64, EMPTY_SLOT); new_cap];
        for &(h, cur) in &self.slots {
            if cur == EMPTY_SLOT {
                continue;
            }
            let mut idx = (h as usize) & mask;
            while next[idx].1 != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            next[idx] = (h, cur);
        }
        self.slots = next;
    }

    fn get_or_insert(&mut self, insts: &[Inst], types: &[TypeDef], i: u32) -> Lookup {
        let Some(hash) = inst_key_hash(insts, types, i) else {
            return Lookup::Unkeyable;
        };
        if !self.slots.is_empty() {
            let mask = self.slots.len() - 1;
            let mut idx = (hash as usize) & mask;
            loop {
                let (h, cur) = self.slots[idx];
                if cur == EMPTY_SLOT {
                    if (self.len + 1) * 10 < self.slots.len() * 7 {
                        self.slots[idx] = (hash, i);
                        self.len += 1;
                        return Lookup::Inserted(hash);
                    }
                    break;
                }
                if h == hash && inst_key_eq(insts, types, cur, i) {
                    return Lookup::Hit(V::Inst(cur));
                }
                idx = (idx + 1) & mask;
            }
        }
        self.grow();
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        while self.slots[idx].1 != EMPTY_SLOT {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = (hash, i);
        self.len += 1;
        Lookup::Inserted(hash)
    }

    fn remove(&mut self, hash: u64, i: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let cur = self.slots[idx].1;
            debug_assert_ne!(cur, EMPTY_SLOT, "InstSet::remove of absent entry");
            if cur == EMPTY_SLOT {
                return;
            }
            if cur == i {
                break;
            }
            idx = (idx + 1) & mask;
        }
        let mut hole = idx;
        let mut next = (hole + 1) & mask;
        loop {
            let (h, cur) = self.slots[next];
            if cur == EMPTY_SLOT {
                break;
            }
            let ideal = (h as usize) & mask;
            let dist_hole = hole.wrapping_sub(ideal) & mask;
            let dist_next = next.wrapping_sub(ideal) & mask;
            if dist_hole < dist_next {
                self.slots[hole] = (h, cur);
                hole = next;
            }
            next = (next + 1) & mask;
        }
        self.slots[hole] = (0, EMPTY_SLOT);
        self.len -= 1;
    }

    #[inline]
    fn clear(&mut self) {
        if self.len > 0 {
            self.slots.fill((0, EMPTY_SLOT));
            self.len = 0;
        }
    }
}

/// Precomputed per-function flags for [`Module::merge`]'s [`FIXED`] pass so
/// instruction loops compare integer IDs instead of matching `dx.op.` strings.
struct FixedFuncs {
    buf_load: Vec<bool>,
    annotate: Option<u32>,
    binding: Option<u32>,
}

/// Precomputed per-function category for [`Module::usage`].
#[derive(Clone, Copy)]
enum UsageCall {
    Other,
    Discard,
    Write,
    Wave,
    Heap,
    Atomic64,
    TypedLoad,
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    idom: Vec<usize>,
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there
/// (direct-indexed by instruction ID: `0 = unknown, 1 = false, 2 = true`), and
/// comparisons (by their operands) with a known outcome, backed by flat undo
/// stacks to avoid per-block heap allocations during the dominator-tree walk.
struct Facts {
    bits: Vec<u8>,
    bits_undo: Vec<u32>,
    compares: FxHashMap<(u8, V, V), bool>,
    compares_undo: Vec<(u8, V, V)>,
}

impl Facts {
    fn new(num_insts: usize) -> Self {
        Self {
            bits: vec![0; num_insts],
            bits_undo: Vec::new(),
            compares: FxHashMap::default(),
            compares_undo: Vec::new(),
        }
    }
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        let effects = (passes & (FOLD | REUSE | FACTS | LOADS | FIXED | DEAD | RAW_FUSE) != 0)
            .then(|| self.effects());
        let mut dead_clean = false;
        if passes & (FOLD | REUSE | FACTS | LOADS | FIXED) != 0 {
            let effects = effects.as_deref().expect("effects computed");
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            for _ in 0..4 {
                let mut changed = self.merge(passes, effects);
                let mut reached = None;
                if passes & FOLD != 0 {
                    changed |= self.retype_float_phis();
                    let pruned = self.prune();
                    changed |= pruned;
                    if changed {
                        dead_clean = false;
                    }
                    if passes & DEAD != 0 && !dead_clean {
                        // Drop dead ALU and unread phis first so dead diamonds
                        // become empty trampolines for `simplify_cfg`.
                        reached = Some(self.drop_dead_insts(effects));
                        dead_clean = true;
                    }
                    let simplified = self.simplify_cfg(reached);
                    if simplified {
                        dead_clean = false;
                    }
                    changed |= simplified;
                } else if changed {
                    dead_clean = false;
                }
                if !changed {
                    break;
                }
            }
        }
        if passes & HOST_TABLE_HOIST != 0 && self.hoist_tables(passes & HOST_TABLE_LCA != 0) {
            if let Some(effects) = effects.as_deref() {
                self.merge(passes & (REUSE | FIXED | LOADS), effects);
            }
            dead_clean = false;
        }
        if passes & RAW_FUSE != 0 {
            let effects = effects.as_deref().expect("effects computed");
            let limits = (passes & BOUNDED_BIAS != 0).then(|| HeapLimits {
                title: crate::emit::view_title_limit(),
                heap: crate::emit::view_heap_limit(),
            });
            if self.fuse_raw_loads(effects, limits) {
                dead_clean = false;
            }
        }
        if passes & LEGACY_MUL_CLEAN != 0 && self.clean_legacy_mul() {
            dead_clean = false;
        }
        if passes & DEAD != 0 {
            if !dead_clean {
                let effects = effects.as_deref().expect("effects computed");
                self.drop_dead_insts(effects);
            }
            self.drop_unused_functions();
            self.drop_unused_tables();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            idom,
            order,
            children,
            preds,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits[i as usize] != 0 {
            return;
        }
        facts.bits[i as usize] = if holds { 2 } else { 1 };
        facts.bits_undo.push(i);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, depth - 1);
                self.learn(b, true, facts, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, depth - 1);
                self.learn(b, false, facts, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, depth - 1);
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    facts.compares_undo.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// Whether constant `v` (`from -> to`) can be bitcast without emitting an instruction.
    fn can_const_bitcast(&self, v: V, from: Ty, to: Ty) -> bool {
        let V::Const(c) = v else { return false };
        let Some(to_ty) = self.types.get(to.0 as usize) else {
            return false;
        };
        let to_float = matches!(to_ty, TypeDef::Float);
        match self.consts.get(c as usize).map(|(_, k)| k) {
            Some(Const::Int(bits)) if to_float && self.int_bits(from) == Some(32) => {
                let b32 = *bits as u32;
                !((b32 & 0x7fc0_0000) == 0x7f80_0000 && (b32 & 0x003f_ffff) != 0)
            }
            Some(Const::Float(_)) if self.int_bits(to) == Some(32) => true,
            Some(Const::Undef) => true,
            _ => false,
        }
    }

    /// Whether `v` (`from -> to`) can be reinterpreted without emitting a bitcast instruction.
    fn can_free_bitcast(&self, v: V, from: Ty, to: Ty) -> bool {
        if let V::Inst(j) = v
            && let Op::Cast(Cast::Bitcast, z) = self.insts[j as usize].op
            && self.type_of(z) == to
        {
            return true;
        }
        self.can_const_bitcast(v, from, to)
    }

    /// Constant bitcast `from -> to` without emitting an instruction,
    /// rejecting signaling-NaN integer bit patterns into `f32`.
    fn const_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
        let V::Const(c) = v else { return None };
        let to_float = matches!(self.types.get(to.0 as usize)?, TypeDef::Float);
        match self.consts.get(c as usize)?.1 {
            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                let b32 = bits as u32;
                if (b32 & 0x7fc0_0000) == 0x7f80_0000 && (b32 & 0x003f_ffff) != 0 {
                    return None;
                }
                Some(self.f32(b32))
            }
            Const::Float(bits) if self.int_bits(to) == Some(32) => {
                Some(self.int_const(to, i64::from(bits as i32)))
            }
            Const::Undef => Some(self.undef(to)),
            _ => None,
        }
    }

    /// Reinterprets `v` (`from -> to`) for free when `v` is an inverse bitcast
    /// from `to` or a bitcastable constant.
    fn free_bitcast(&mut self, v: V, from: Ty, to: Ty) -> Option<V> {
        if let V::Inst(j) = v
            && let Op::Cast(Cast::Bitcast, z) = self.insts[j as usize].op
            && self.type_of(z) == to
        {
            return Some(z);
        }
        self.const_bitcast(v, from, to)
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    _ => None,
                }
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) =
                    (&self.consts[x as usize].1, &self.consts[y as usize].1)
                else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                // or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    return Some(x);
                }
                None
            }
            Op::Select(c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                let mut inner = false;
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1)
                    && self.int_k(t).is_some_and(|k| k.1 == 1)
                    && self.int_k(f).is_some_and(|k| k.1 == 0)
                {
                    return Some(c);
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        let is_i32_f32_pair = (self.int_bits(from) == Some(32)
                            && self.types[ty.0 as usize] == TypeDef::Float)
                            || (self.types[from.0 as usize] == TypeDef::Float
                                && self.int_bits(ty) == Some(32));
                        if is_i32_f32_pair
                            && let V::Inst(s) = x
                            && let Op::Select(c, a, b) = self.insts[s as usize].op
                            && self.can_free_bitcast(a, from, ty)
                            && self.can_free_bitcast(b, from, ty)
                            // Preserve med3's integer NaN fixup on Intel.
                            && !(self.int_bits(from) == Some(32) && crate::emit::lower::exact_f16())
                        {
                            let a2 = self.free_bitcast(a, from, ty).expect("pre-checked a");
                            let b2 = self.free_bitcast(b, from, ty).expect("pre-checked b");
                            self.insts[i as usize].op = Op::Select(c, a2, b2);
                            *changed = true;
                            return None;
                        }
                        self.const_bitcast(x, from, ty)
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    /// Whether the program holds a store to a buffer or an atomic (texture
    /// stores change no buffer).
    fn stores_to_buffers(&self) -> bool {
        let is_store: Vec<bool> = self
            .funcs
            .iter()
            .map(|f| {
                let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
                name.starts_with("bufferStore")
                    || name.starts_with("rawBufferStore")
                    || name.starts_with("atomic")
            })
            .collect();
        if !is_store.iter().any(|&s| s) {
            return false;
        }
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            matches!(self.insts[i as usize].op, Op::Call(f, _) if is_store[f as usize])
        })
    }

    fn fixed_funcs(&self) -> FixedFuncs {
        let mut buf_load = Vec::with_capacity(self.funcs.len());
        let mut annotate = None;
        let mut binding = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            let name = f.name.as_str();
            let short = name.strip_prefix("dx.op.").unwrap_or(name);
            buf_load.push(short.starts_with("rawBufferLoad") || short.starts_with("bufferLoad"));
            if name == "dx.op.annotateHandle" {
                annotate = Some(idx as u32);
            } else if name == "dx.op.createHandleFromBinding" {
                binding = Some(idx as u32);
            }
        }
        FixedFuncs { buf_load, annotate, binding }
    }

    /// [`FIXED`]: whether `i` reads a buffer the program cannot change:
    /// any buffer read where the program stores to none (`every`), else a
    /// read of one of the host's own tables, which no view of the title's
    /// lies in.
    fn fixed_read(&self, i: u32, every: bool, ff: &FixedFuncs) -> bool {
        let call = |v: V, expected_fn: Option<u32>| -> Option<&[V]> {
            let target = expected_fn?;
            let V::Inst(a) = v else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            (*f == target).then_some(&args[..])
        };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        if !ff.buf_load[*f as usize] {
            return false;
        }
        if every {
            return true;
        }
        // The handle's binding: (first, last, space, class), class 0 an SRV.
        let binding = || -> Option<bool> {
            let annotated = call(*args.get(1)?, ff.annotate)?;
            let made = call(*annotated.get(1)?, ff.binding)?;
            let V::Const(bind) = *made.get(1)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
                return None;
            };
            let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
                Const::Int(x) => Some(x as u64 & 0xffff_ffff),
                _ => None,
            };
            let tables = [SLOT_TABLES, SLOT_SHIFTS, SLOT_STRIDES].map(u64::from);
            Some(tables.contains(&field(0)?) && field(2)? == u64::from(ROOT_CBV_SPACE) && field(3)? == 0)
        };
        binding().unwrap_or(false)
    }

    /// Per instruction: how the handles `createHandleFromHeap` makes with it as their index
    /// take it, [`UNIFORM_INDEX`] and [`NON_UNIFORM_INDEX`] (0: none does).
    ///
    /// A buffer's size query gets a handle of its own with a non-uniform index (the lowering's
    /// `size_view_handle`: AMD's `amdxc64` crashes, null read at 0x8, when a `getDimensions`
    /// shares a uniform heap handle with the buffer's loads). Its index is computed apart from
    /// the loads' handle's, the same way: one value for both, after a merge of the two, crashes
    /// the same compiler again (22 compute programs of the title on an RX 9070 XT, 25.x
    /// drivers). [`Self::merge`] keeps two such indices apart.
    fn heap_index_kinds(&self) -> Vec<u8> {
        let mut kinds = vec![0u8; self.insts.len()];
        for inst in &self.insts {
            let Op::Call(f, args) = &inst.op else { continue };
            if !self.funcs.get(*f as usize).is_some_and(|f| f.name.starts_with("dx.op.createHandleFromHeap")) {
                continue;
            }
            // (opcode, index, samplerHeap, nonUniformIndex)
            let (Some(&V::Inst(index)), Some(&flag)) = (args.get(1), args.get(3)) else {
                continue;
            };
            kinds[index as usize] |= match self.int_k(flag) {
                Some((_, 0)) => UNIFORM_INDEX,
                _ => NON_UNIFORM_INDEX,
            };
        }
        kinds
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`FIXED`]: one walk over the
    /// dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32, effects: &[Effect]) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let mut index_kinds = self.heap_index_kinds();
        // Two values that index handles of different kinds stay two (see
        // `heap_index_kinds`); a merge makes the kept one index both kinds.
        let kinds_apart = |kinds: &[u8], i: u32, first: V| {
            let V::Inst(f) = first else { return false };
            let (a, b) = (kinds[i as usize], kinds[f as usize]);
            a != 0 && b != 0 && a != b
        };
        // A value kept apart from the first of its key (by kind, above) is the
        // first of its own kind for that key: later equal values of that kind
        // merge into it rather than each staying apart. One map for `known`
        // (undone as the walk leaves a block, like `known`), one for the
        // block's reads and one for its joins (both cleared with theirs).
        let mut alt_known: FxHashMap<(u32, u8), u32> = FxHashMap::default();
        let mut alt_known_undo: Vec<(u32, u8)> = Vec::new();
        let mut alt_read: FxHashMap<(u32, u8), u32> = FxHashMap::default();
        let mut alt_joins: FxHashMap<(u32, u8), u32> = FxHashMap::default();
        let tree = self.dominator_tree();
        let fixed = (passes & FIXED != 0).then(|| (!self.stores_to_buffers(), self.fixed_funcs()));
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known = InstSet::default();
        let mut known_undo: Vec<(u64, u32)> = Vec::new();
        // The reads of the block being walked since its last store.
        let mut read = InstSet::default();
        let mut facts = Facts::new(self.insts.len());
        let mut joins: FxHashMap<Vec<(usize, V)>, V> = FxHashMap::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(usize, usize, usize, usize),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(known_mark, bits_mark, cmp_mark, alt_mark) => {
                    for (hash, idx) in known_undo.drain(known_mark..) {
                        known.remove(hash, idx);
                    }
                    for key in alt_known_undo.drain(alt_mark..) {
                        alt_known.remove(&key);
                    }
                    for idx in facts.bits_undo.drain(bits_mark..) {
                        facts.bits[idx as usize] = 0;
                    }
                    for k in facts.compares_undo.drain(cmp_mark..) {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let known_mark = known_undo.len();
            let bits_mark = facts.bits_undo.len();
            let cmp_mark = facts.compares_undo.len();
            let alt_mark = alt_known_undo.len();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, 8);
            }
            let has_bits = !facts.bits_undo.is_empty();
            let known_bit = |facts_bits: &[u8], v: V| match v {
                V::Inst(idx) => match facts_bits[idx as usize] {
                    2 => yes,
                    1 => no,
                    _ => v,
                },
                _ => v,
            };
            read.clear();
            alt_read.clear();
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                joins.clear();
                alt_joins.clear();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = Vec::with_capacity(incoming.len() + 1);
                    for &(v, from) in incoming {
                        key.push((from, resolve(&repl, v)));
                    }
                    key.sort_unstable();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) if !kinds_apart(&index_kinds, p, first) => {
                            if let V::Inst(f) = first {
                                index_kinds[f as usize] |= index_kinds[p as usize];
                            }
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        Some(&first) => {
                            // Apart by kind: the first of this kind, if any.
                            let V::Inst(f) = first else { unreachable!() };
                            let slot = (f, index_kinds[p as usize]);
                            match alt_joins.get(&slot) {
                                Some(&r) => {
                                    repl[p as usize] = Some(V::Inst(r));
                                    changed = true;
                                }
                                None => {
                                    alt_joins.insert(slot, p);
                                }
                            }
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    if !has_bits {
                        return v;
                    }
                    let bit = known_bit(&facts.bits, v);
                    changed |= bit != v;
                    bit
                });
                if !facts.compares.is_empty()
                    && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(effects, i);
                let unchanging = match class {
                    Effect::Pure => passes & REUSE != 0,
                    Effect::Reads => fixed
                        .as_ref()
                        .is_some_and(|(every, ff)| self.fixed_read(i, *every, ff)),
                    _ => false,
                };
                if unchanging {
                    match known.get_or_insert(&self.insts, &self.types, i) {
                        Lookup::Hit(first) if !kinds_apart(&index_kinds, i, first) => {
                            if let V::Inst(f) = first {
                                index_kinds[f as usize] |= index_kinds[i as usize];
                            }
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        Lookup::Hit(first) => {
                            // Apart by kind: the first of this kind, if any.
                            let V::Inst(f) = first else { unreachable!() };
                            let slot = (f, index_kinds[i as usize]);
                            if let Some(&r) = alt_known.get(&slot) {
                                repl[i as usize] = Some(V::Inst(r));
                                changed = true;
                                continue;
                            }
                            alt_known.insert(slot, i);
                            alt_known_undo.push(slot);
                        }
                        Lookup::Inserted(hash) => known_undo.push((hash, i)),
                        Lookup::Unkeyable => {}
                    }
                }
                // Reads of memory, and wave operations (the same lanes run
                // the whole block): the block's own earlier one.
                if passes & LOADS != 0
                    && matches!(class, Effect::Reads | Effect::Lanes)
                    && let Lookup::Hit(first) = read.get_or_insert(&self.insts, &self.types, i)
                {
                    if !kinds_apart(&index_kinds, i, first) {
                        if let V::Inst(f) = first {
                            index_kinds[f as usize] |= index_kinds[i as usize];
                        }
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    // Apart by kind: the first of this kind, if any.
                    let V::Inst(f) = first else { unreachable!() };
                    let slot = (f, index_kinds[i as usize]);
                    if let Some(&r) = alt_read.get(&slot) {
                        repl[i as usize] = Some(V::Inst(r));
                        changed = true;
                        continue;
                    }
                    alt_read.insert(slot, i);
                }
                if class == Effect::Writes {
                    read.clear();
                    alt_read.clear();
                }
                kept.push(i);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = resolve(&repl, c);
                let c = if has_bits { known_bit(&facts.bits, c) } else { c };
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(known_mark, bits_mark, cmp_mark, alt_mark));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// Simplifies the CFG in place by folding identical-target conditional
    /// branches (`CondBr(_, t, t)` -> `Br(t)`), threading empty phi-free
    /// trampolines into phi-free targets, and coalescing single-predecessor
    /// unconditional chains (`a: Br(b)` into `a`).
    fn simplify_cfg(&mut self, reached: Option<Vec<bool>>) -> bool {
        let n = self.blocks.len();
        if n <= 1 {
            return false;
        }
        let mut reached = reached.unwrap_or_else(|| self.reached());
        let mut pred_count = vec![0usize; n];
        for b in 0..n {
            if !reached[b] {
                continue;
            }
            for &s in successors(self.blocks[b].term).iter() {
                pred_count[s] += 1;
            }
        }
        let resolve_opt = |repl: &[Option<V>], v: V| -> V {
            if repl.is_empty() { v } else { resolve(repl, v) }
        };
        let mut repl: Vec<Option<V>> = Vec::new();
        let mut phi_marks = vec![0u32; self.insts.len()];
        let mut phi_gen = 0u32;
        let mut any_changed = false;
        let mut any_phi_replaced = false;

        loop {
            let mut round = false;

            // 1. Fold `CondBr(_, t, t)` -> `Br(t)` when every phi in `t`
            // agrees on a single incoming value for `b`.
            for b in 0..n {
                if !reached[b] {
                    continue;
                }
                let Some(Term::CondBr(_, t, f)) = self.blocks[b].term else {
                    continue;
                };
                if t != f {
                    continue;
                }
                let mut can_fold = true;
                for &p in &self.blocks[t].phis {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        can_fold = false;
                        break;
                    };
                    let mut vals = incoming
                        .iter()
                        .filter(|&&(_, from)| from == b)
                        .map(|&(v, _)| resolve_opt(&repl, v));
                    if let Some(first) = vals.next()
                        && !vals.all(|v| v == first)
                    {
                        can_fold = false;
                        break;
                    }
                }
                if !can_fold {
                    continue;
                }
                for &p in &self.blocks[t].phis {
                    if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                        let mut kept_one = false;
                        incoming.retain(|&(_, from)| {
                            if from == b {
                                if kept_one {
                                    return false;
                                }
                                kept_one = true;
                            }
                            true
                        });
                    }
                }
                self.blocks[b].term = Some(Term::Br(t));
                pred_count[t] -= 1;
                round = true;
                any_changed = true;
            }

            // 2. Coalesce single-predecessor unconditional fallthrough `a -> b`.
            for a in 0..n {
                if !reached[a] {
                    continue;
                }
                while let Some(Term::Br(b)) = self.blocks[a].term {
                    if b == 0 || b == a || pred_count[b] != 1 {
                        break;
                    }
                    let mut phi_vals: Vec<(u32, V)> = Vec::new();
                    let mut ok = true;
                    if !self.blocks[b].phis.is_empty() {
                        phi_gen += 1;
                        for &pid in &self.blocks[b].phis {
                            phi_marks[pid as usize] = phi_gen;
                        }
                    }
                    for &p in &self.blocks[b].phis {
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            ok = false;
                            break;
                        };
                        let mut from_a = incoming
                            .iter()
                            .filter(|&&(_, from)| from == a)
                            .map(|&(v, _)| resolve_opt(&repl, v));
                        let Some(first) = from_a.next() else {
                            ok = false;
                            break;
                        };
                        if !from_a.all(|v| v == first) {
                            ok = false;
                            break;
                        }
                        if let V::Inst(id) = first {
                            if phi_marks[id as usize] == phi_gen {
                                ok = false;
                                break;
                            }
                            #[cfg(debug_assertions)]
                            debug_assert!(
                                !self.blocks[b].body.contains(&id),
                                "coalesced block {b} phi references instruction {id} in its own body"
                            );
                        }
                        phi_vals.push((p, first));
                    }
                    if !ok {
                        break;
                    }
                    if !phi_vals.is_empty() && repl.is_empty() {
                        repl.resize(self.insts.len(), None);
                    }
                    for (p, v) in phi_vals {
                        repl[p as usize] = Some(v);
                        any_phi_replaced = true;
                    }
                    let b_body = std::mem::take(&mut self.blocks[b].body);
                    let b_term = self.blocks[b].term.take();
                    self.blocks[b].phis.clear();
                    self.blocks[a].body.extend(b_body);
                    self.blocks[a].term = b_term;
                    reached[b] = false;
                    pred_count[b] = 0;

                    let succs = successors(b_term);
                    for (idx, &s) in succs.iter().enumerate() {
                        if succs[..idx].contains(&s) {
                            continue;
                        }
                        for &q in &self.blocks[s].phis {
                            if let Op::Phi(incoming) = &mut self.insts[q as usize].op {
                                for (_, from) in incoming.iter_mut() {
                                    if *from == b {
                                        *from = a;
                                    }
                                }
                            }
                        }
                    }
                    round = true;
                    any_changed = true;
                }
            }

            // 3. Thread jumps through empty phi-free trampolines (`e: Br(t)` with
            //    phi-free `t != 0`): `CondBr` threading preserves critical-edge
            //    splitters (dedicated exits and preheaders), while `Br` threading
            //    may point multiple predecessors at a phi-free target (repaired by
            //    `single_latches()` before `write()`):
            //    - Fold dead diamonds (`CondBr(_, a, b)` where both arms reach the
            //      same phi-free target `t`) -> `Br(t)`.
            //    - Thread `Br(dst)` -> `Br(t)`.
            //    - Thread a `CondBr` arm only when it holds the unique entry chain
            //      to a single-predecessor `t`.
            let mut thread_next = vec![None; n];
            for e in 1..n {
                if reached[e]
                    && self.blocks[e].phis.is_empty()
                    && self.blocks[e].body.is_empty()
                    && let Some(Term::Br(t)) = self.blocks[e].term
                    && t != 0
                    && t != e
                    && self.blocks[t].phis.is_empty()
                {
                    thread_next[e] = Some(t);
                }
            }
            let mut state = vec![0u8; n];
            state[0] = 2;
            let mut dest: Vec<usize> = (0..n).collect();
            let mut stack: Vec<usize> = Vec::new();
            for start in 1..n {
                if state[start] != 0 || thread_next[start].is_none() {
                    state[start] = 2;
                    continue;
                }
                stack.clear();
                let mut cur = start;
                let final_dest = loop {
                    if state[cur] == 2 {
                        break dest[cur];
                    }
                    if state[cur] == 1 {
                        let cyc_start =
                            stack.iter().position(|&b| b == cur).expect("cycle node on stack");
                        let rep = stack[cyc_start..]
                            .iter()
                            .copied()
                            .min_by_key(|&b| (pred_count[b] <= 1, b))
                            .expect("non-empty cycle");
                        if let Some(old_next) = thread_next[rep].take() {
                            self.blocks[rep].term = Some(Term::Br(rep));
                            pred_count[old_next] -= 1;
                            pred_count[rep] += 1;
                            round = true;
                            any_changed = true;
                        }
                        break rep;
                    }
                    if let Some(nxt) = thread_next[cur] {
                        state[cur] = 1;
                        stack.push(cur);
                        cur = nxt;
                    } else {
                        state[cur] = 2;
                        dest[cur] = cur;
                        break cur;
                    }
                };
                for b in stack.drain(..) {
                    state[b] = 2;
                    dest[b] = final_dest;
                }
            }

            let can_single_thread = |arm: usize, target: usize, pred_count: &[usize]| -> bool {
                if arm == target || !reached[target] || pred_count[target] != 1 {
                    return false;
                }
                let mut cur = arm;
                let mut steps = 0usize;
                while cur != target {
                    if pred_count[cur] != 1 || steps >= n {
                        return false;
                    }
                    let Some(nxt) = thread_next[cur] else {
                        return false;
                    };
                    cur = nxt;
                    steps += 1;
                }
                true
            };

            // Phase 3A: rewrite non-trampoline predecessors first so trampolines keep
            // stable terminators until Phase 3B reaps dead ones.
            for p in 0..n {
                if !reached[p] || thread_next[p].is_some() {
                    continue;
                }
                match self.blocks[p].term {
                    Some(Term::Br(dst)) => {
                        let ta = dest[dst];
                        if ta != dst {
                            self.blocks[p].term = Some(Term::Br(ta));
                            pred_count[dst] -= 1;
                            pred_count[ta] += 1;
                            round = true;
                            any_changed = true;
                        }
                    }
                    Some(Term::CondBr(c, a, b)) => {
                        let (ta, tb) = (dest[a], dest[b]);
                        if ta == tb && self.blocks[ta].phis.is_empty() {
                            self.blocks[p].term = Some(Term::Br(ta));
                            pred_count[a] -= 1;
                            pred_count[b] -= 1;
                            pred_count[ta] += 1;
                            round = true;
                            any_changed = true;
                        } else if ta != tb {
                            let mut na = a;
                            let mut nb = b;
                            let mut term_changed = false;
                            if a != ta && can_single_thread(a, ta, &pred_count) {
                                na = ta;
                                pred_count[a] -= 1;
                                pred_count[ta] += 1;
                                term_changed = true;
                            }
                            if b != tb && can_single_thread(b, tb, &pred_count) {
                                nb = tb;
                                pred_count[b] -= 1;
                                pred_count[tb] += 1;
                                term_changed = true;
                            }
                            if term_changed {
                                self.blocks[p].term = Some(Term::CondBr(c, na, nb));
                                round = true;
                                any_changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }

            let reap_dead_trampolines = |blocks: &mut [super::Block],
                                         reached: &mut [bool],
                                         pred_count: &mut [usize],
                                         thread_next: &[Option<usize>],
                                         round: &mut bool,
                                         any_changed: &mut bool| {
                let mut dead_q = Vec::new();
                for e in 1..n {
                    if reached[e] && pred_count[e] == 0 && thread_next[e].is_some() {
                        dead_q.push(e);
                    }
                }
                let mut qi = 0;
                while qi < dead_q.len() {
                    let e = dead_q[qi];
                    qi += 1;
                    if !reached[e] {
                        continue;
                    }
                    if let Some(Term::Br(nxt)) = blocks[e].term {
                        reached[e] = false;
                        blocks[e].term = None;
                        pred_count[nxt] -= 1;
                        if reached[nxt] && pred_count[nxt] == 0 && thread_next[nxt].is_some() {
                            dead_q.push(nxt);
                        }
                        *round = true;
                        *any_changed = true;
                    }
                }
            };

            // Phase 3B: reap dead trampolines using live terminators.
            reap_dead_trampolines(
                &mut self.blocks,
                &mut reached,
                &mut pred_count,
                &thread_next,
                &mut round,
                &mut any_changed,
            );

            // Phase 3C: shorten any surviving trampoline chains (critical-edge splitters).
            for e in 1..n {
                if !reached[e] || thread_next[e].is_none() {
                    continue;
                }
                if let Some(Term::Br(dst)) = self.blocks[e].term {
                    let ta = dest[dst];
                    if ta != dst {
                        self.blocks[e].term = Some(Term::Br(ta));
                        pred_count[dst] -= 1;
                        pred_count[ta] += 1;
                        round = true;
                        any_changed = true;
                    }
                }
            }

            // Phase 3D: reap interior trampolines orphaned by Phase 3C.
            reap_dead_trampolines(
                &mut self.blocks,
                &mut reached,
                &mut pred_count,
                &thread_next,
                &mut round,
                &mut any_changed,
            );

            if !round {
                break;
            }
        }

        if any_phi_replaced {
            for b in 0..n {
                if !reached[b] {
                    continue;
                }
                if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                    self.blocks[b].term = Some(Term::CondBr(resolve(&repl, c), t, f));
                }
            }
            let (blocks, insts) = (&self.blocks, &mut self.insts);
            for (b, blk) in blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &i in blk.phis.iter().chain(&blk.body) {
                    map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
                }
            }
        }

        any_changed
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// Keeps the instructions with an effect, the branch conditions, and what
    /// they read, transitively; empties unreachable blocks and returns
    /// reachability (leaving function/table cleanup to [`Self::optimise`]).
    fn drop_dead_insts(&mut self, effects: &[Effect]) -> Vec<bool> {
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        reached
    }

    /// Retypes `i32` PHI nodes whose only incoming edges and non-PHI uses are
    /// `bitcast f32 <-> i32` (or constant float bit patterns / peer candidates)
    /// directly to `f32`, eliminating loop-edge bitcasts.
    fn retype_float_phis(&mut self) -> bool {
        let Some(i32t) = self
            .types
            .iter()
            .position(|t| *t == TypeDef::Int(32))
            .map(|i| Ty(i as u32))
        else {
            return false;
        };
        let Some(f32t) = self
            .types
            .iter()
            .position(|t| *t == TypeDef::Float)
            .map(|i| Ty(i as u32))
        else {
            return false;
        };

        let n_insts = self.insts.len();
        let mut is_cand = vec![false; n_insts];
        let mut init_cands: Vec<u32> = Vec::new();
        for blk in &self.blocks {
            for &p in &blk.phis {
                if self.insts[p as usize].ty == i32t
                    && matches!(&self.insts[p as usize].op, Op::Phi(inc) if !inc.is_empty())
                {
                    is_cand[p as usize] = true;
                    init_cands.push(p);
                }
            }
        }
        if init_cands.is_empty() {
            return false;
        }

        let mut non_phi_users: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        let mut phi_consumers: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        let mut phi_inputs: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        for blk in &self.blocks {
            for &p in &blk.phis {
                if let Op::Phi(inc) = &self.insts[p as usize].op {
                    for &(v, _) in inc {
                        if let V::Inst(src) = v
                            && is_cand[src as usize]
                        {
                            phi_consumers.entry(src).or_default().push(p);
                            if is_cand[p as usize] {
                                phi_inputs.entry(p).or_default().push(src);
                            }
                        }
                    }
                }
            }
            for &id in &blk.body {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(src) = v
                        && is_cand[src as usize]
                    {
                        non_phi_users.entry(src).or_default().push(id);
                    }
                });
            }
        }

        let is_bitcast_f32_to_i32 = |m: &Self, v: V| -> Option<V> {
            let V::Inst(src) = v else { return None };
            match m.insts[src as usize].op {
                Op::Cast(Cast::Bitcast, f_val) if m.type_of(f_val) == f32t => Some(f_val),
                _ => None,
            }
        };
        let is_bitcast_i32_to_f32 = |m: &Self, uid: u32, pid: u32| -> bool {
            matches!(
                m.insts[uid as usize].op,
                Op::Cast(Cast::Bitcast, V::Inst(src)) if src == pid && m.insts[uid as usize].ty == f32t
            )
        };

        for &p in &init_cands {
            let ok = non_phi_users
                .get(&p)
                .is_none_or(|us| us.iter().all(|&u| is_bitcast_i32_to_f32(self, u, p)));
            if !ok {
                is_cand[p as usize] = false;
            }
        }

        let prune = |m: &Self, is_cand: &mut [bool]| {
            let mut work = std::collections::VecDeque::new();
            let mut in_q = vec![false; n_insts];
            for &p in &init_cands {
                if is_cand[p as usize] {
                    work.push_back(p);
                    in_q[p as usize] = true;
                }
            }
            while let Some(p) = work.pop_front() {
                in_q[p as usize] = false;
                if !is_cand[p as usize] {
                    continue;
                }
                let consumers_ok = phi_consumers
                    .get(&p)
                    .is_none_or(|qs| qs.iter().all(|&q| is_cand[q as usize]));
                let inputs_ok = consumers_ok
                    && match &m.insts[p as usize].op {
                        Op::Phi(inc) => inc.iter().all(|&(v, _)| match v {
                            V::Inst(src) => is_cand[src as usize] || is_bitcast_f32_to_i32(m, v).is_some(),
                            V::Const(c) => match m.consts[c as usize].1 {
                                Const::Int(bits) => {
                                    let b32 = bits as u32;
                                    !((b32 & 0x7fc0_0000) == 0x7f80_0000 && (b32 & 0x003f_ffff) != 0)
                                }
                                Const::Undef => true,
                                _ => false,
                            },
                            _ => false,
                        }),
                        _ => false,
                    };
                if !inputs_ok {
                    is_cand[p as usize] = false;
                    for &q in phi_consumers.get(&p).into_iter().flatten() {
                        if is_cand[q as usize] && !in_q[q as usize] {
                            in_q[q as usize] = true;
                            work.push_back(q);
                        }
                    }
                    for &src in phi_inputs.get(&p).into_iter().flatten() {
                        if is_cand[src as usize] && !in_q[src as usize] {
                            in_q[src as usize] = true;
                            work.push_back(src);
                        }
                    }
                }
            }
        };
        prune(self, &mut is_cand);

        let mut reaches_bitcast = vec![false; n_insts];
        let mut rq = std::collections::VecDeque::new();
        for &p in &init_cands {
            if is_cand[p as usize] && !non_phi_users.get(&p).is_none_or(Vec::is_empty) {
                reaches_bitcast[p as usize] = true;
                rq.push_back(p);
            }
        }
        while let Some(q) = rq.pop_front() {
            for &src in phi_inputs.get(&q).into_iter().flatten() {
                if is_cand[src as usize] && !reaches_bitcast[src as usize] {
                    reaches_bitcast[src as usize] = true;
                    rq.push_back(src);
                }
            }
        }
        for &p in &init_cands {
            is_cand[p as usize] &= reaches_bitcast[p as usize];
        }
        prune(self, &mut is_cand);

        let mut cand_list: Vec<u32> = init_cands
            .iter()
            .copied()
            .filter(|&p| is_cand[p as usize])
            .collect();
        if cand_list.is_empty() {
            return false;
        }
        cand_list.sort_unstable();

        let mut repl: Vec<Option<V>> = vec![None; n_insts];
        for &p in &cand_list {
            if let Some(users) = non_phi_users.get(&p) {
                for &u in users {
                    repl[u as usize] = Some(V::Inst(p));
                }
            }
        }
        let mut new_phis: Vec<(u32, Vec<(V, usize)>)> = Vec::with_capacity(cand_list.len());
        for &p in &cand_list {
            let Op::Phi(inc) = self.insts[p as usize].op.clone() else {
                continue;
            };
            let mut next_inc = Vec::with_capacity(inc.len());
            for (v, pred_blk) in inc {
                let mapped = match v {
                    V::Inst(src) if is_cand[src as usize] => V::Inst(src),
                    V::Inst(src) => match self.insts[src as usize].op {
                        Op::Cast(Cast::Bitcast, f_val) => resolve(&repl, f_val),
                        _ => unreachable!(),
                    },
                    V::Const(c) => match self.consts[c as usize].1 {
                        Const::Int(bits) => self.f32(bits as u32),
                        Const::Undef => self.undef(f32t),
                        _ => unreachable!(),
                    },
                    _ => unreachable!(),
                };
                next_inc.push((mapped, pred_blk));
            }
            new_phis.push((p, next_inc));
        }
        for (p, next_inc) in new_phis {
            self.insts[p as usize].ty = f32t;
            self.insts[p as usize].op = Op::Phi(next_inc);
        }
        for blk in &mut self.blocks {
            blk.body.retain(|&id| repl[id as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        let native16 = |ty: Ty| matches!(self.types[ty.0 as usize], TypeDef::Half | TypeDef::Int(16));
        let mut call_kind = Vec::with_capacity(self.funcs.len());
        let mut annotate_id = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            let full = f.name.as_str();
            if full == "dx.op.annotateHandle" {
                annotate_id = Some(idx as u32);
            }
            let name = full.strip_prefix("dx.op.").unwrap_or(full);
            let kind = if name.starts_with("wave") || name.starts_with("quad") {
                UsageCall::Wave
            } else if name == "createHandleFromHeap" {
                UsageCall::Heap
            } else if name.starts_with("atomic") && name.ends_with(".i64") {
                UsageCall::Atomic64
            } else if name == "discard" {
                UsageCall::Discard
            } else if ["bufferStore", "textureStore", "rawBufferStore", "atomicBinOp",
                "atomicCompareExchange", "bufferUpdateCounter", "writeSamplerFeedback", "barrier"]
                .iter().any(|prefix| name.starts_with(prefix))
            {
                UsageCall::Write
            } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                UsageCall::TypedLoad
            } else {
                UsageCall::Other
            };
            call_kind.push(kind);
        }
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let target = annotate_id?;
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if *f != target {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                u.native_16bit |= native16(inst.ty);
                for_each_operand(&inst.op, |v| {
                    let ty = self.type_of(v);
                    u.int64 |= wide(ty);
                    u.native_16bit |= native16(ty);
                });
                let Op::Call(f, args) = &inst.op else {
                    u.uav_writes |= matches!(inst.op, Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..));
                    continue;
                };
                match call_kind[*f as usize] {
                    UsageCall::Wave => u.wave_ops = true,
                    UsageCall::Heap => match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    },
                    UsageCall::Atomic64 => {
                        u.atomic64 = true;
                        u.uav_writes = true;
                    }
                    UsageCall::Discard => u.discard = true,
                    UsageCall::Write => u.uav_writes = true,
                    UsageCall::TypedLoad => {
                        u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                            |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                        );
                    }
                    UsageCall::Other => {}
                }
            }
        }
        u
    }

    fn is_undef(&self, v: V) -> bool {
        matches!(v, V::Const(c) if matches!(self.consts[c as usize].1, Const::Undef))
    }

    fn match_umin_args(&self, f: u32, args: &[V]) -> Option<(V, V)> {
        if self.funcs[f as usize].name == "dx.op.binary.i32"
            && args.len() == 3
            && self.int_k(args[0]) == Some((32, 40))
        {
            Some((args[1], args[2]))
        } else {
            None
        }
    }

    fn match_umax_args(&self, f: u32, args: &[V]) -> Option<(V, V)> {
        if self.funcs[f as usize].name == "dx.op.binary.i32"
            && args.len() == 3
            && self.int_k(args[0]) == Some((32, 39))
        {
            Some((args[1], args[2]))
        } else {
            None
        }
    }

    fn match_umin_const(&self, f: u32, args: &[V]) -> Option<(V, u32)> {
        let (a, b) = self.match_umin_args(f, args)?;
        match (self.int_k(a), self.int_k(b)) {
            (Some((32, c)), _) => Some((b, c as u32)),
            (_, Some((32, c))) => Some((a, c as u32)),
            _ => None,
        }
    }

    /// Bitmask of bits statically proven to be `0` in 32-bit integer value `v`.
    fn known_zero_bits(&self, v: V, depth: u32) -> u32 {
        if depth == 0 {
            return 0;
        }
        if let Some((32, c)) = self.int_k(v) {
            return !(c as u32);
        }
        let V::Inst(id) = v else {
            return 0;
        };
        let inst = &self.insts[id as usize];
        if self.int_bits(inst.ty) != Some(32) {
            return 0;
        }
        match &inst.op {
            Op::Bin(Bin::And, a, b) => {
                self.known_zero_bits(*a, depth - 1) | self.known_zero_bits(*b, depth - 1)
            }
            Op::Bin(Bin::Or | Bin::Xor, a, b) => {
                self.known_zero_bits(*a, depth - 1) & self.known_zero_bits(*b, depth - 1)
            }
            Op::Bin(Bin::Shl, a, b) => {
                let Some((32, k)) = self.int_k(*b) else {
                    return 0;
                };
                let k = k as u32;
                if k >= 32 {
                    return 0;
                }
                let low = if k == 0 { 0 } else { u32::MAX >> (32 - k) };
                (self.known_zero_bits(*a, depth - 1) << k) | low
            }
            Op::Bin(Bin::LShr, a, b) => {
                let Some((32, k)) = self.int_k(*b) else {
                    return 0;
                };
                let k = k as u32;
                if k >= 32 {
                    return 0;
                }
                let high = if k == 0 { 0 } else { !0u32 << (32 - k) };
                (self.known_zero_bits(*a, depth - 1) >> k) | high
            }
            Op::Bin(Bin::Add, a, b) => {
                let tz = self
                    .known_zero_bits(*a, depth - 1)
                    .trailing_ones()
                    .min(self.known_zero_bits(*b, depth - 1).trailing_ones());
                if tz == 0 {
                    0
                } else if tz >= 32 {
                    !0
                } else {
                    (1u32 << tz) - 1
                }
            }
            Op::Bin(Bin::Mul, a, b) => {
                let tz = (self.known_zero_bits(*a, depth - 1).trailing_ones()
                    + self.known_zero_bits(*b, depth - 1).trailing_ones())
                .min(32);
                if tz == 0 {
                    0
                } else if tz >= 32 {
                    !0
                } else {
                    (1u32 << tz) - 1
                }
            }
            Op::Select(_, a, b) => {
                self.known_zero_bits(*a, depth - 1) & self.known_zero_bits(*b, depth - 1)
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(w) if w < 32 => !((1u32 << w) - 1),
                _ => 0,
            },
            Op::Call(f, args) => {
                if let Some((a, b)) = self.match_umin_args(*f, args) {
                    let both =
                        self.known_zero_bits(a, depth - 1) & self.known_zero_bits(b, depth - 1);
                    let high_from = |x: V| match self.int_k(x) {
                        Some((32, 0)) => !0,
                        Some((32, k)) => {
                            let lz = (k as u32).leading_zeros();
                            if lz == 0 { 0 } else { !0u32 << (32 - lz) }
                        }
                        _ => 0,
                    };
                    both | high_from(a) | high_from(b)
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    /// Conservative static upper bound on unsigned 32-bit value `v`.
    /// Returns `Some(m)` only when `v <= m` holds for every runtime input.
    fn known_u32_max(&self, v: V, depth: u32) -> Option<u32> {
        if depth == 0 {
            return None;
        }
        if let Some((32, c)) = self.int_k(v) {
            return Some(c as u32);
        }
        let V::Inst(id) = v else {
            return None;
        };
        let inst = &self.insts[id as usize];
        if self.int_bits(inst.ty) != Some(32) {
            return None;
        }
        match &inst.op {
            Op::Bin(Bin::And, a, b) => {
                match (
                    self.known_u32_max(*a, depth - 1),
                    self.known_u32_max(*b, depth - 1),
                ) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                }
            }
            Op::Bin(Bin::LShr, a, b) => {
                let (32, k) = self.int_k(*b)? else { return None };
                let k = k as u32;
                if k == 0 {
                    self.known_u32_max(*a, depth - 1)
                } else if k < 32 {
                    Some(self.known_u32_max(*a, depth - 1).unwrap_or(u32::MAX) >> k)
                } else {
                    None
                }
            }
            Op::Bin(Bin::Shl, a, b) => {
                let (32, k) = self.int_k(*b)? else { return None };
                let k = k as u32;
                if k == 0 {
                    self.known_u32_max(*a, depth - 1)
                } else if k < 32 {
                    if let Some(ma) = self.known_u32_max(*a, depth - 1)
                        && ma <= (u32::MAX >> k)
                    {
                        Some(ma << k)
                    } else {
                        Some(u32::MAX << k)
                    }
                } else {
                    None
                }
            }
            Op::Bin(Bin::Add, a, b) => {
                let ma = self.known_u32_max(*a, depth - 1)?;
                let mb = self.known_u32_max(*b, depth - 1)?;
                ma.checked_add(mb)
            }
            Op::Bin(Bin::Or, a, b) => {
                let sum_bound = self
                    .known_u32_max(*a, depth - 1)
                    .zip(self.known_u32_max(*b, depth - 1))
                    .and_then(|(ma, mb)| ma.checked_add(mb));
                let bits = !(self.known_zero_bits(*a, depth - 1)
                    & self.known_zero_bits(*b, depth - 1));
                let bits_bound = (bits < u32::MAX).then_some(bits);
                match (sum_bound, bits_bound) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                }
            }
            Op::Bin(Bin::UDiv, a, b) => {
                let (32, d) = self.int_k(*b)? else { return None };
                let d = d as u32;
                (d != 0).then(|| self.known_u32_max(*a, depth - 1).unwrap_or(u32::MAX) / d)
            }
            Op::Bin(Bin::URem, a, b) => {
                let (32, d) = self.int_k(*b)? else { return None };
                let d = d as u32;
                (d != 0).then(|| (d - 1).min(self.known_u32_max(*a, depth - 1).unwrap_or(u32::MAX)))
            }
            Op::Select(_, a, b) => {
                Some(self.known_u32_max(*a, depth - 1)?.max(self.known_u32_max(*b, depth - 1)?))
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(w) if w < 32 => Some((1u32 << w) - 1),
                _ => None,
            },
            Op::Call(f, args) => {
                if let Some((a, b)) = self.match_umin_args(*f, args) {
                    match (
                        self.known_u32_max(a, depth - 1),
                        self.known_u32_max(b, depth - 1),
                    ) {
                        (Some(x), Some(y)) => Some(x.min(y)),
                        (Some(x), None) | (None, Some(x)) => Some(x),
                        (None, None) => None,
                    }
                } else if let Some((a, b)) = self.match_umax_args(*f, args) {
                    Some(
                        self.known_u32_max(a, depth - 1)?
                            .max(self.known_u32_max(b, depth - 1)?),
                    )
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Strips outermost `UMin(x, limit)` calls only when proven to be mathematical
    /// no-ops (`x <= limit` for all inputs), never crossing an active clamp.
    fn strip_noop_umin(&self, mut v: V) -> V {
        for _ in 0..8 {
            let V::Inst(id) = v else { break };
            let Op::Call(f, args) = &self.insts[id as usize].op else {
                break;
            };
            let Some((x, limit)) = self.match_umin_const(*f, args) else {
                break;
            };
            if self.known_u32_max(x, 8).is_some_and(|m| m <= limit) {
                v = x;
                continue;
            }
            break;
        }
        v
    }

    /// Decomposes a raw-buffer byte offset into `(Const | Dyn(base), byte_delta)`
    /// by peeling only `Add(x, c)`, disjoint `Or(x, c)`, or proven no-op `UMin(x, limit)`
    /// (never across `Select` or an active `UMin` clamp).
    fn decompose_raw_offset(&self, orig: V) -> (Option<V>, u32) {
        let mut v = orig;
        let mut delta = 0u32;
        for _ in 0..8 {
            if let Some((32, c)) = self.int_k(v) {
                return match (c as u32).checked_add(delta) {
                    Some(total) => (None, total),
                    None => (Some(orig), 0),
                };
            }
            let V::Inst(id) = v else {
                break;
            };
            match &self.insts[id as usize].op {
                Op::Bin(Bin::Add, a, b) => {
                    let (inner, c) = match (self.int_k(*a), self.int_k(*b)) {
                        (Some((32, c)), _) => (*b, c as u32),
                        (_, Some((32, c))) => (*a, c as u32),
                        _ => break,
                    };
                    let Some(next_delta) = delta.checked_add(c) else {
                        break;
                    };
                    v = inner;
                    delta = next_delta;
                }
                Op::Bin(Bin::Or, a, b) => {
                    let (inner, c) = match (self.int_k(*a), self.int_k(*b)) {
                        (Some((32, c)), _) => (*b, c as u32),
                        (_, Some((32, c))) => (*a, c as u32),
                        _ => break,
                    };
                    if (self.known_zero_bits(inner, 8) & c) != c {
                        break;
                    }
                    let Some(next_delta) = delta.checked_add(c) else {
                        break;
                    };
                    v = inner;
                    delta = next_delta;
                }
                Op::Call(f, args) => {
                    if let Some((x, limit)) = self.match_umin_const(*f, args) {
                        if let Some((32, c)) = self.int_k(x) {
                            let clamped = (c as u32).min(limit);
                            return match clamped.checked_add(delta) {
                                Some(total) => (None, total),
                                None => (Some(orig), 0),
                            };
                        }
                        if self.known_u32_max(x, 8).is_some_and(|m| m <= limit) {
                            v = x;
                            continue;
                        }
                    }
                    break;
                }
                _ => break,
            }
        }
        (Some(v), delta)
    }

    fn defining_op(&self, v: V) -> Option<&Op> {
        let V::Inst(id) = v else { return None };
        Some(&self.insts[id as usize].op)
    }

    fn dx_args(&self, v: V, name: &str, opcode: u64) -> Option<&[V]> {
        let Op::Call(f, args) = self.defining_op(v)? else {
            return None;
        };
        let (&op, rest) = args.split_first()?;
        (self.funcs.get(*f as usize)?.name == name && self.int_k(op) == Some((32, opcode))).then_some(rest)
    }

    fn aggregate_is(&self, v: V, expected: &[u32]) -> bool {
        let V::Const(id) = v else { return false };
        let Const::Aggregate(fields) = &self.consts[id as usize].1 else {
            return false;
        };
        fields.len() == expected.len()
            && fields
                .iter()
                .zip(expected)
                .all(|(&id, &word)| self.int_k(V::Const(id)).is_some_and(|(_, k)| k == u64::from(word)))
    }

    /// Match both the raw SRV annotation and the complete root binding.
    /// t252 is a bounded descriptor. The two root views need an offset proof.
    fn host_table_read(&self, id: u32) -> bool {
        use crate::emit::shader::{MEMORY_PAGES, SLOT_MEMORY, SLOT_STRIDES_COUNT};
        let Op::Call(f, args) = &self.insts[id as usize].op else { return false };
        let Some(func) = self.funcs.get(*f as usize) else { return false };
        if !matches!(func.name.as_str(), "dx.op.rawBufferLoad.f32" | "dx.op.rawBufferLoad.i32")
            || effect(func) != Effect::Reads
        {
            return false;
        }
        let &[op, h, off, elem, mask, align] = args.as_slice() else { return false };
        if self.int_k(op) != Some((32, 139)) || !self.is_undef(elem)
            || self.int_k(align) != Some((32, 4))
        {
            return false;
        }
        let Some((8, bits @ (1 | 3 | 7 | 15))) = self.int_k(mask) else { return false };
        let Some(raw) = self.raw_srv(h) else { return false };
        let Some(&[bind, index, _]) = self.dx_args(raw, "dx.op.createHandleFromBinding", 217) else {
            return false;
        };
        let Some((32, slot)) = self.int_k(index) else { return false };
        let slot = slot as u32;
        if !self.aggregate_is(bind, &[slot, slot, ROOT_CBV_SPACE, 0]) {
            return false;
        }
        let bytes = match slot {
            n if n == u32::from(SLOT_TABLES) => return true,
            n if n == u32::from(SLOT_SHIFTS) => SLOT_STRIDES_COUNT * 4,
            n if n == u32::from(SLOT_MEMORY) => MEMORY_PAGES * 8,
            _ => return false,
        };
        self.known_u32_max(off, 10).is_some_and(|max| max <= bytes - 4 * bits.count_ones())
    }

    fn table_speculatable(&self, id: u32) -> bool {
        let inst = &self.insts[id as usize];
        match &inst.op {
            // Op::Bin has no flag field. The writer emits exactly three
            // operands (lhs, rhs, opcode), never NSW, NUW or exact.
            Op::Bin(op, _, rhs) => {
                let Some(width) = self.int_bits(inst.ty) else { return false };
                match op {
                    Bin::Add | Bin::Sub | Bin::Mul | Bin::And | Bin::Or | Bin::Xor => true,
                    Bin::Shl | Bin::LShr | Bin::AShr => {
                        let high = !u64::from(width - 1);
                        self.int_k(*rhs).is_some_and(|(_, k)| k < u64::from(width))
                            || matches!(self.defining_op(*rhs), Some(Op::Bin(Bin::And, a, b))
                                if [*a, *b].iter().any(|&v| self.int_k(v).is_some_and(|(_, m)| m & high == 0)))
                    }
                    Bin::UDiv | Bin::SDiv | Bin::URem => false,
                }
            }
            Op::Cmp(32..=41, ..) | Op::Select(..) | Op::Extract(..)
            | Op::Cast(Cast::Bitcast | Cast::Trunc | Cast::ZExt | Cast::SExt, _) => true,
            Op::Call(f, args) => {
                let Some(func) = self.funcs.get(*f as usize) else { return false };
                if self.host_table_read(id) {
                    return true;
                }
                if effect(func) != Effect::Pure {
                    return false;
                }
                match func.name.as_str() {
                    "dx.op.cbufferLoadLegacy.i32" | "dx.op.cbufferLoadLegacy.f32"
                    | "dx.op.getDimensions" | "dx.op.annotateHandle" => true,
                    "dx.op.createHandleFromHeap" => {
                        let &[_, index, sampler, _] = args.as_slice() else { return false };
                        let limit = match self.int_k(sampler) {
                            Some((1, 1)) => 2047,
                            Some((1, 0)) => crate::emit::view_heap_limit(),
                            _ => return false,
                        };
                        let bounded = match self.defining_op(index) {
                            Some(Op::Bin(Bin::And, a, b)) => self.int_k(*a).is_some() || self.int_k(*b).is_some(),
                            Some(Op::Call(f, args)) => self.match_umin_const(*f, args).is_some(),
                            _ => self.int_k(index).is_some(),
                        };
                        bounded && self.known_u32_max(index, 3).is_some_and(|max| max <= limit)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    // Shader::op wraps every byte offset in a UMin. Never speculate
    // a binary intrinsic. Materialize a constant cap as ICmp + Select.
    fn table_cap(&self, id: u32) -> Option<(V, V)> {
        let Op::Call(f, args) = &self.insts[id as usize].op else { return None };
        if effect(self.funcs.get(*f as usize)?) != Effect::Pure {
            return None;
        }
        self.match_umin_const(*f, args)?;
        self.match_umin_args(*f, args)
    }

    fn hoist_tables(&mut self, share: bool) -> bool {
        if self.blocks.len() < 2 || !self.funcs.iter().any(|f| f.name.starts_with("dx.op.rawBufferLoad.")) {
            return false;
        }
        let tree = self.dominator_tree();
        let mut depth = vec![0; self.blocks.len()];
        let mut defs = vec![usize::MAX; self.insts.len()];
        let mut loads = Vec::new();
        for &b in &tree.order {
            if b != 0 {
                depth[b] = depth[tree.idom[b]] + 1;
            }
            for &id in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                defs[id as usize] = b;
                if self.host_table_read(id) {
                    loads.push(id);
                }
            }
        }
        if loads.is_empty() {
            return false;
        }
        let common = |mut a: usize, mut b: usize| {
            while a != b {
                if depth[a] >= depth[b] {
                    a = tree.idom[a];
                } else {
                    b = tree.idom[b];
                }
            }
            a
        };
        // Natural loops only. A unique outside predecessor must dominate
        // the header. A conditional entry is safe only for this whitelist.
        let mut targets = vec![Vec::new(); self.blocks.len()];
        for &header in tree.order.iter().skip(1) {
            let (mut back, outside): (Vec<_>, Vec<_>) = tree.preds[header].iter().copied()
                .partition(|&p| common(p, header) == header);
            if back.is_empty() || outside.as_slice() != [tree.idom[header]] {
                continue;
            }
            let pre = outside[0];
            targets[header].push(pre);
            while let Some(b) = back.pop() {
                if targets[b].last() != Some(&pre) {
                    targets[b].push(pre);
                    back.extend(&tree.preds[b]);
                }
            }
        }
        // Classify before rewriting clamps. A replacement compare/select
        // preserves the bound but known_u32_max need not rediscover it.
        let mut eligible = vec![false; self.insts.len()];
        let mut work = loads.clone();
        while let Some(id) = work.pop() {
            if eligible[id as usize] || !(self.table_speculatable(id) || self.table_cap(id).is_some()) {
                continue;
            }
            eligible[id as usize] = true;
            for_each_operand(&self.insts[id as usize].op, |v| {
                if let V::Inst(src) = v {
                    work.push(src);
                }
            });
        }
        // Structural value numbers are only for grouping. No cross-branch
        // SSA substitution here. merge() checks dominance after motion.
        let mut groups = FxHashMap::default();
        let mut numbers = FxHashMap::default();
        if share {
            let mut keys = InstSet::default();
            let mut scratch = Vec::new();
            let mut originals = Vec::new();
            for &b in &tree.order {
                for &id in &self.blocks[b].body {
                    if !eligible[id as usize] {
                        continue;
                    }
                    let mut inst = self.insts[id as usize].clone();
                    map_operands(&mut inst.op, |v| numbers.get(&v).copied().unwrap_or(v));
                    let k = scratch.len() as u32;
                    scratch.push(inst);
                    originals.push(id);
                    if let Lookup::Hit(V::Inst(first)) = keys.get_or_insert(&scratch, &self.types, k) {
                        numbers.insert(V::Inst(id), V::Inst(originals[first as usize]));
                    }
                }
            }
            for &id in &loads {
                let key = numbers.get(&V::Inst(id)).copied().unwrap_or(V::Inst(id));
                let b = defs[id as usize];
                groups.entry(key).and_modify(|old| *old = common(*old, b)).or_insert(b);
            }
        }
        let mut moved = false;
        for root in loads {
            let from = defs[root as usize];
            let key = numbers.get(&V::Inst(root)).copied().unwrap_or(V::Inst(root));
            let shared = groups.get(&key).copied();
            let mut choices = targets[from].clone();
            choices.extend(shared);
            choices.sort_unstable_by_key(|&b| depth[b]);
            for to in choices {
                if from == to || common(from, to) != to {
                    continue;
                }
                // Prove the entire backward slice before editing any block.
                // Bound work and decline pathological address expressions.
                let mut pending = vec![(root, false)];
                let mut plan = Vec::new();
                let mut valid = true;
                while let Some((id, visited)) = pending.pop() {
                    let b = defs[id as usize];
                    if b == usize::MAX || plan.len() + pending.len() > 256 {
                        valid = false;
                        break;
                    }
                    if common(b, to) == b || plan.contains(&id) {
                        continue;
                    }
                    if visited {
                        plan.push(id);
                        continue;
                    }
                    if !eligible[id as usize] {
                        valid = false;
                        break;
                    }
                    pending.push((id, true));
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        if let V::Inst(src) = v {
                            pending.push((src, false));
                        }
                    });
                }
                if !valid {
                    continue;
                }
                for id in plan {
                    let old = defs[id as usize];
                    self.blocks[old].body.retain(|&i| i != id);
                    if let Some((a, b)) = self.table_cap(id) {
                        let less = self.cmp(to, pred::IULT, a, b);
                        defs.push(to);
                        eligible.push(true);
                        self.insts[id as usize].op = Op::Select(less, a, b);
                    }
                    self.blocks[to].body.push(id);
                    defs[id as usize] = to;
                    moved = true;
                }
                break;
            }
        }
        moved
    }

    fn raw_srv(&self, h: V) -> Option<V> {
        let &[handle, props] = self.dx_args(h, "dx.op.annotateHandle", 216)? else {
            return None;
        };
        self.aggregate_is(props, &[11, 0]).then_some(handle)
    }

    /// Exactly a dword read by root_srv_handle + load_table_slot/shift_at.
    /// Never infer a range from an arbitrary high bit or an untyped heap load.
    fn table_word_offset(&self, v: V, slot: u8) -> Option<V> {
        let Op::Cast(Cast::Bitcast, x) = *self.defining_op(v)? else {
            return None;
        };
        let Op::Extract(load, 0) = *self.defining_op(x)? else {
            return None;
        };
        let &[h, off, elem, mask, align] = self.dx_args(load, "dx.op.rawBufferLoad.f32", 139)? else {
            return None;
        };
        let &[bind, index, _] = self.dx_args(self.raw_srv(h)?, "dx.op.createHandleFromBinding", 217)? else {
            return None;
        };
        let slot = u32::from(slot);
        (self.aggregate_is(bind, &[slot, slot, ROOT_CBV_SPACE, 0])
            && self.int_k(index) == Some((32, u64::from(slot)))
            && self.is_undef(elem)
            && self.int_k(mask) == Some((8, 1))
            && self.int_k(align) == Some((32, 4)))
        .then_some(self.strip_noop_umin(off))
    }

    fn capped_at(&self, v: V, cap: u32) -> Option<V> {
        let Op::Call(f, args) = self.defining_op(v)? else {
            return None;
        };
        let (inner, limit) = self.match_umin_const(*f, args)?;
        (limit == cap).then_some(inner)
    }

    /// Match listed_shift and the corresponding raw heap handle together. Only
    /// raw_window's 0/4/8/12 can describe a raw SRV. SHIFT_STRUCTURE (0x80)
    /// belongs exclusively to RTAS descriptors, never to a raw view. The fed
    /// arm must use the very same t252 word for its tag, slot and byte offset.
    fn raw_bias_max(&self, handle: V, bias: V, limits: HeapLimits) -> Option<u32> {
        use crate::emit::shader::{CONSTANTS_REACH, SLOT_STRIDES_COUNT};
        let &[index, sampler, _] = self.dx_args(self.raw_srv(handle)?, "dx.op.createHandleFromHeap", 218)? else {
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
                // HostHeap::heap_view checks each fed range against CONSTANTS_REACH.
                (word, shift, u32::try_from(CONSTANTS_REACH).ok()?)
            }
            Op::Cast(Cast::Bitcast, _) => {
                // Direct heap_slot(ResourceHeap): index capped at the title's null slot.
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
        (self.int_k(two) == Some((32, 2)) && self.capped_at(idx, SLOT_STRIDES_COUNT - 1)? == word).then_some(max)
    }

    fn bounded_bias(&self, handle: V, offset: V, limits: HeapLimits) -> Option<BiasProof> {
        const LIMIT: u32 = 0x7fff_ffc0;
        let V::Inst(clamp) = offset else { return None };
        let &[sel, limit] = self.dx_args(offset, "dx.op.binary.i32", 40)? else {
            return None;
        };
        if self.int_k(limit) != Some((32, u64::from(LIMIT))) {
            return None;
        }
        let Op::Select(carry, base, sum) = *self.defining_op(sel)? else {
            return None;
        };
        let Op::Cmp(pred::IULT, lhs, rhs) = *self.defining_op(carry)? else {
            return None;
        };
        let Op::Bin(Bin::Add, a, b) = *self.defining_op(sum)? else {
            return None;
        };
        if lhs != sum || (rhs != a && rhs != b) || (base != a && base != b) {
            return None;
        }
        let bias = if a == base { b } else { a };
        let max = self.raw_bias_max(handle, bias, limits)?;
        let end = u64::from(self.known_u32_max(base, 8)?) + u64::from(max);
        if end > u64::from(u32::MAX) {
            return None;
        }
        // Only constant dword deltas below an inactive clamp can widen.
        // Bounded dynamic bases keep the clamp and lose only the carry check.
        let delta = match self.int_k(base) {
            Some((32, k)) if k % 4 == 0 && end <= u64::from(LIMIT) => Some(k as u32),
            _ => None,
        };
        Some(BiasProof {
            clamp,
            sum,
            bias,
            max,
            delta,
        })
    }

    /// [`RAW_FUSE`]: fuses consecutive same-block `dx.op.rawBufferLoad.{f32,i32}` calls
    /// on the same handle and base into wider 2..=4 dword `align = 4` loads when
    /// contiguous, proven non-wrapping in `u32`, free of intervening `Effect::Writes`,
    /// within [`RAW_FUSE_MAX_WINDOW`] instructions, and without residency status reads.
    fn fuse_raw_loads(&mut self, effects: &[Effect], limits: Option<HeapLimits>) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let is_raw_load_fn: Vec<bool> = self
            .funcs
            .iter()
            .map(|f| {
                f.name == "dx.op.rawBufferLoad.f32" || f.name == "dx.op.rawBufferLoad.i32"
            })
            .collect();
        if !is_raw_load_fn.iter().any(|&b| b) {
            return false;
        }

        // 1. Identify structurally eligible rawBufferLoad calls (`mask` in {1, 3, 7},
        //    `elem_off == undef`, `align` in {4, 8, 16}) and validate every use across
        //    the entire module (only in-mask `Op::Extract`, never component 4 or aggregate).
        let n_insts = self.insts.len();
        let mut cand_width = vec![0u8; n_insts];
        let mut cand_count = 0usize;
        for blk in &self.blocks {
            for &id in &blk.body {
                let Op::Call(f, args) = &self.insts[id as usize].op else {
                    continue;
                };
                if is_raw_load_fn.get(*f as usize) != Some(&true) || args.len() != 6 {
                    continue;
                }
                if self.int_k(args[0]) != Some((32, 139))
                    || self.int_bits(self.type_of(args[2])) != Some(32)
                    || !self.is_undef(args[3])
                {
                    continue;
                }
                let width = match self.int_k(args[4]) {
                    Some((8, 1)) => 1u8,
                    Some((8, 3)) => 2u8,
                    Some((8, 7)) => 3u8,
                    _ => continue,
                };
                let Some((32, align)) = self.int_k(args[5]) else {
                    continue;
                };
                if !matches!(align, 4 | 8 | 16) {
                    continue;
                }
                cand_width[id as usize] = width;
                cand_count += 1;
            }
        }
        if cand_count < 2 && limits.is_none() {
            return false;
        }

        let mut has_data_use = vec![false; n_insts];
        let mut bad_use = vec![false; n_insts];
        for blk in &self.blocks {
            for &id in blk.phis.iter().chain(&blk.body) {
                if let Op::Extract(V::Inst(src), comp) = self.insts[id as usize].op {
                    let w = cand_width[src as usize];
                    if w != 0 {
                        if comp < u32::from(w) {
                            has_data_use[src as usize] = true;
                        } else {
                            // Residency status (`comp == 4`) or out-of-mask extract.
                            bad_use[src as usize] = true;
                        }
                    }
                    continue;
                }
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(src) = v
                        && cand_width[src as usize] != 0
                    {
                        bad_use[src as usize] = true;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(src), ..)) = blk.term
                && cand_width[src as usize] != 0
            {
                bad_use[src as usize] = true;
            }
        }

        // A range holds only for this raw SRV and its own shift. Don't teach
        // known_u32_max a global bound on all uses of the t253 word.
        let mut proofs = FxHashMap::default();
        let mut eligible_count = 0usize;
        for id in 0..n_insts {
            if cand_width[id] != 0 {
                if !has_data_use[id] || bad_use[id] {
                    cand_width[id] = 0;
                } else {
                    eligible_count += 1;
                    if let Some(limits) = limits
                        && cand_width[id] == 1
                        && let Op::Call(_, args) = &self.insts[id].op
                        && let Some(proof) = self.bounded_bias(args[1], args[2], limits)
                    {
                        proofs.insert(id as u32, proof);
                    }
                }
            }
        }
        // Rewrite after matching: multiple reads can share the same UMin.
        for proof in proofs.values() {
            let Op::Call(_, args) = &mut self.insts[proof.clamp as usize].op else { unreachable!() };
            args[1] = proof.sum;
        }
        if eligible_count < 2 {
            return !proofs.is_empty();
        }

        // 2. Dominator-tree Euler tour + instruction def positions for O(1) dominance checks.
        let tree = self.dominator_tree();
        let n_blocks = self.blocks.len();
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
        let dominates_anchor = |v: V, b: usize, anchor_pos: usize| -> bool {
            let V::Inst(id) = v else { return true };
            let db = def_block[id as usize];
            if db == usize::MAX {
                return false;
            }
            if db == b {
                def_pos[id as usize] <= anchor_pos
            } else {
                tin[db] != usize::MAX && tin[b] != usize::MAX && tin[db] <= tin[b] && tout[b] <= tout[db]
            }
        };

        #[derive(Clone, Copy)]
        struct LoadCand {
            inst: u32,
            pos: usize,
            offset: u32,
            width: u8,
            reuse_off: V,
        }

        struct FusionPlan {
            anchor_pos: usize,
            func: u32,
            ty: Ty,
            opcode: V,
            handle: V,
            elem_off: V,
            base: Option<V>,
            min_off: u32,
            anchor_reuse_off: Option<V>,
            fused_mask: u8,
            members: Vec<(u32, u32)>,
        }

        let flush_segment = |module: &Self,
                             b: usize,
                             bucket_keys: &mut Vec<(u32, V, Option<V>)>,
                             buckets: &mut Vec<Vec<LoadCand>>,
                             bucket_map: &mut FxHashMap<(u32, V, Option<V>), usize>,
                             plans: &mut Vec<FusionPlan>| {
            for bi in 0..buckets.len() {
                let cands = &buckets[bi];
                if cands.len() < 2 {
                    continue;
                }
                let (func, handle, base) = bucket_keys[bi];
                let base_max = match base {
                    None => None,
                    Some(bv) => match proofs.get(&cands[0].inst)
                        .filter(|proof| proof.delta.is_some() && proof.bias == bv)
                        .map(|proof| proof.max)
                        .or_else(|| module.known_u32_max(bv, 8))
                    {
                        Some(m) => Some(m),
                        None => continue, // Dynamic base unproven: cannot prove no u32 wrap.
                    },
                };
                let mut consumed = vec![false; cands.len()];
                for i in 0..cands.len() {
                    if consumed[i] {
                        continue;
                    }
                    let anchor = cands[i];
                    if !dominates_anchor(handle, b, anchor.pos) {
                        continue;
                    }
                    if let Some(bv) = base
                        && !dominates_anchor(bv, b, anchor.pos)
                    {
                        continue;
                    }
                    let anchor_align_rem = anchor.offset & 3;
                    let anchor_w = i64::from(anchor.width);

                    // Collect all unconsumed candidates in the bounded window that are
                    // 4-byte step-compatible and within +/-3 dwords of the anchor.
                    let mut nearby: Vec<(usize, i64, i64)> = Vec::new();
                    for j in i..cands.len() {
                        if consumed[j] {
                            continue;
                        }
                        if cands[j].pos - anchor.pos > RAW_FUSE_MAX_WINDOW {
                            break;
                        }
                        if (cands[j].offset & 3) != anchor_align_rem {
                            continue;
                        }
                        if cands[j]
                            .offset
                            .checked_add(4 * (u32::from(cands[j].width) - 1))
                            .is_none()
                        {
                            continue;
                        }
                        let diff = i64::from(cands[j].offset) - i64::from(anchor.offset);
                        if diff % 4 != 0 {
                            continue;
                        }
                        let lo = diff / 4;
                        let hi = lo + i64::from(cands[j].width) - 1;
                        if lo >= -3 && hi <= 3 {
                            nearby.push((j, lo, hi));
                        }
                    }
                    if nearby.len() < 2 {
                        continue;
                    }

                    // Search contiguous windows [win_lo..=win_hi] covering anchor [0..=anchor_w-1],
                    // widest first (4 -> 3 -> 2), preferring `win_lo == 0` first to avoid extra Adds.
                    let mut chosen: Option<(u32, u8, Vec<(usize, u32)>)> = None;
                    'window: for win_w in [4i64, 3, 2] {
                        if win_w < anchor_w {
                            continue;
                        }
                        let lo_min = anchor_w - win_w;
                        let lo_max = 0i64;
                        for win_lo in (lo_min..=lo_max).rev() {
                            let win_hi = win_lo + win_w - 1;
                            let min_off_i64 = i64::from(anchor.offset) + 4 * win_lo;
                            let max_end_i64 = i64::from(anchor.offset) + 4 * win_hi;
                            if min_off_i64 < 0 || max_end_i64 > i64::from(0xFFFF_FFFCu32) {
                                continue;
                            }
                            let min_off = min_off_i64 as u32;
                            let max_end = max_end_i64 as u32;
                            if let Some(bm) = base_max
                                && bm > 0xFFFF_FFFCu32 - max_end
                            {
                                continue;
                            }
                            let mut covered = 0u8;
                            let mut members: Vec<(usize, u32)> = Vec::new();
                            for &(idx, c_lo, c_hi) in &nearby {
                                if c_lo >= win_lo && c_hi <= win_hi {
                                    let shift = (c_lo - win_lo) as u32;
                                    let w = u32::from(cands[idx].width);
                                    covered |= (((1u32 << w) - 1) << shift) as u8;
                                    members.push((idx, shift));
                                }
                            }
                            let full_mask = ((1u32 << (win_w as u32)) - 1) as u8;
                            if members.len() >= 2 && covered == full_mask {
                                chosen = Some((min_off, full_mask, members));
                                break 'window;
                            }
                        }
                    }

                    let Some((min_off, fused_mask, member_indices)) = chosen else {
                        continue;
                    };
                    let anchor_reuse_off = if base.is_some()
                        && min_off == anchor.offset
                        && dominates_anchor(anchor.reuse_off, b, anchor.pos)
                    {
                        Some(anchor.reuse_off)
                    } else {
                        None
                    };
                    let Op::Call(_, anchor_args) = &module.insts[anchor.inst as usize].op else {
                        unreachable!()
                    };
                    let members: Vec<(u32, u32)> = member_indices
                        .iter()
                        .map(|&(idx, shift)| {
                            consumed[idx] = true;
                            (cands[idx].inst, shift)
                        })
                        .collect();
                    plans.push(FusionPlan {
                        anchor_pos: anchor.pos,
                        func,
                        ty: module.insts[anchor.inst as usize].ty,
                        opcode: anchor_args[0],
                        handle,
                        elem_off: anchor_args[3],
                        base,
                        min_off,
                        anchor_reuse_off,
                        fused_mask,
                        members,
                    });
                }
            }
            bucket_keys.clear();
            buckets.clear();
            bucket_map.clear();
        };

        // 3. Walk each block, flushing on Effect::Writes, and apply fusion plans.
        let mut replace_map: FxHashMap<u32, (u32, u32)> = FxHashMap::default();
        let mut bucket_keys: Vec<(u32, V, Option<V>)> = Vec::new();
        let mut buckets: Vec<Vec<LoadCand>> = Vec::new();
        let mut bucket_map: FxHashMap<(u32, V, Option<V>), usize> = FxHashMap::default();
        let mut block_plans: Vec<FusionPlan> = Vec::new();

        for b in 0..n_blocks {
            if tin[b] == usize::MAX || self.blocks[b].body.len() < 2 {
                continue;
            }
            bucket_keys.clear();
            buckets.clear();
            bucket_map.clear();
            block_plans.clear();

            for (pos, &id) in self.blocks[b].body.iter().enumerate() {
                if self.class(effects, id) == Effect::Writes {
                    flush_segment(
                        self,
                        b,
                        &mut bucket_keys,
                        &mut buckets,
                        &mut bucket_map,
                        &mut block_plans,
                    );
                    continue;
                }
                let width = cand_width[id as usize];
                if width == 0 {
                    continue;
                }
                let Op::Call(func, args) = &self.insts[id as usize].op else {
                    continue;
                };
                let (func, handle, raw_off) = (*func, args[1], args[2]);
                // Raw SRV bounds apply per dword (ld_raw). The coverage mask
                // above requires exactly the original dwords, even at a short tail.
                let ((base, offset), reuse_off) = match proofs.get(&id) {
                    Some(BiasProof { bias, delta: Some(k), .. }) => ((Some(*bias), *k), raw_off),
                    _ => (self.decompose_raw_offset(raw_off), self.strip_noop_umin(raw_off)),
                };
                let key = (func, handle, base);
                let bi = match bucket_map.get(&key) {
                    Some(&idx) => idx,
                    None => {
                        let idx = buckets.len();
                        bucket_keys.push(key);
                        buckets.push(Vec::new());
                        bucket_map.insert(key, idx);
                        idx
                    }
                };
                buckets[bi].push(LoadCand {
                    inst: id,
                    pos,
                    offset,
                    width,
                    reuse_off,
                });
            }
            flush_segment(
                self,
                b,
                &mut bucket_keys,
                &mut buckets,
                &mut bucket_map,
                &mut block_plans,
            );

            if block_plans.is_empty() {
                continue;
            }
            block_plans.sort_unstable_by_key(|p| p.anchor_pos);

            let i32t = self.int(32);
            let align4 = self.i32(4);
            let mut insert_at: FxHashMap<usize, Vec<u32>> = FxHashMap::default();
            for plan in block_plans.drain(..) {
                let mut inserted = Vec::with_capacity(2);
                let byte_off = match plan.base {
                    None => self.i32(plan.min_off),
                    Some(base) if plan.min_off == 0 => base,
                    Some(_) if plan.anchor_reuse_off.is_some() => {
                        plan.anchor_reuse_off.expect("checked")
                    }
                    Some(base) => {
                        let k = self.i32(plan.min_off);
                        let add_id = self.insts.len() as u32;
                        self.insts.push(Inst {
                            ty: i32t,
                            op: Op::Bin(Bin::Add, base, k),
                        });
                        inserted.push(add_id);
                        V::Inst(add_id)
                    }
                };
                let mask_v = self.i8(plan.fused_mask);
                let fused_id = self.insts.len() as u32;
                self.insts.push(Inst {
                    ty: plan.ty,
                    op: Op::Call(
                        plan.func,
                        vec![
                            plan.opcode,
                            plan.handle,
                            byte_off,
                            plan.elem_off,
                            mask_v,
                            align4,
                        ],
                    ),
                });
                inserted.push(fused_id);
                insert_at.insert(plan.anchor_pos, inserted);
                for (old_id, lane_shift) in plan.members {
                    replace_map.insert(old_id, (fused_id, lane_shift));
                }
            }

            let old_body = std::mem::take(&mut self.blocks[b].body);
            let mut new_body = Vec::with_capacity(old_body.len());
            for (pos, id) in old_body.into_iter().enumerate() {
                if let Some(ins) = insert_at.get(&pos) {
                    new_body.extend_from_slice(ins);
                }
                if !replace_map.contains_key(&id) {
                    new_body.push(id);
                }
            }
            self.blocks[b].body = new_body;
        }

        if replace_map.is_empty() {
            return !proofs.is_empty();
        }

        // 4. Rewrite all `extractvalue` uses of replaced loads to the fused load's lane.
        for blk in &self.blocks {
            for &id in &blk.body {
                if let Op::Extract(V::Inst(src), comp) = &mut self.insts[id as usize].op
                    && let Some(&(fused_id, lane_shift)) = replace_map.get(src)
                {
                    *src = fused_id;
                    *comp += lane_shift;
                }
            }
        }
        true
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }

    /// Blocks belonging to any cycle in the reachable CFG (including self-loops and
    /// irreducible loops), found via iterative Tarjan SCC.
    fn loop_blocks(&self, rpo: &[usize]) -> Vec<bool> {
        let n = self.blocks.len();
        let mut in_loop = vec![false; n];
        let mut index = vec![u32::MAX; n];
        let mut low = vec![0u32; n];
        let mut on_stack = vec![false; n];
        let mut tarjan_stack = Vec::new();
        let mut dfs = Vec::new();
        let mut next_index = 0u32;

        for &start in rpo {
            if index[start] != u32::MAX {
                continue;
            }
            index[start] = next_index;
            low[start] = next_index;
            next_index += 1;
            tarjan_stack.push(start);
            on_stack[start] = true;
            dfs.push((start, 0usize));

            while let Some((v, k)) = dfs.last_mut() {
                let v = *v;
                let succs = successors(self.blocks[v].term);
                if *k < succs.len() {
                    let w = succs[*k];
                    *k += 1;
                    if w == v {
                        in_loop[v] = true;
                    }
                    if index[w] == u32::MAX {
                        index[w] = next_index;
                        low[w] = next_index;
                        next_index += 1;
                        tarjan_stack.push(w);
                        on_stack[w] = true;
                        dfs.push((w, 0));
                    } else if on_stack[w] {
                        low[v] = low[v].min(index[w]);
                    }
                } else {
                    dfs.pop();
                    if let Some(&(parent, _)) = dfs.last() {
                        low[parent] = low[parent].min(low[v]);
                    }
                    if low[v] == index[v] {
                        let mut scc = Vec::new();
                        while let Some(w) = tarjan_stack.pop() {
                            on_stack[w] = false;
                            scc.push(w);
                            if w == v {
                                break;
                            }
                        }
                        if scc.len() > 1 {
                            for w in scc {
                                in_loop[w] = true;
                            }
                        }
                    }
                }
            }
        }
        in_loop
    }

    /// Wave-reduce fire-and-forget `dx.op.atomicBinOp.i32(Add)` calls whose resource
    /// handle and coordinates/offsets are formally proven wave-uniform across every active
    /// lane of a compute shader with declared `[numthreads(tx, ty, tz)]`.
    ///
    /// Replaces each matching atomic with:
    /// `sum = dx.op.waveActiveOp.i32(119, val, 0, 1)` +
    /// `if (dx.op.waveIsFirstLane(110)) { atomicBinOp(handle, Add, ..., sum) }`.
    pub(crate) fn reduce_uniform_atomic_adds(&mut self, threads: [u32; 3]) -> bool {
        let Some(&atomic_fn) = self.func_ids.get("dx.op.atomicBinOp.i32") else {
            return false;
        };
        if self.blocks.is_empty() {
            return false;
        }
        let is_atomic_add = |inst: &Inst| -> bool {
            let Op::Call(f, args) = &inst.op else {
                return false;
            };
            *f == atomic_fn
                && args.len() == 7
                && self.int_k(args[0]) == Some((32, 78))
                && self.int_k(args[2]) == Some((32, 0))
        };
        if !self.blocks.iter().any(|blk| blk.body.iter().any(|&i| is_atomic_add(&self.insts[i as usize]))) {
            return false;
        }

        // Reverse postorder from entry block 0.
        let n_blocks = self.blocks.len();
        let mut seen = vec![false; n_blocks];
        let mut rpo = Vec::with_capacity(n_blocks);
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match successors(self.blocks[b].term).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    rpo.push(b);
                    stack.pop();
                }
            }
        }
        rpo.reverse();

        // Count instruction uses across all reachable blocks (phis, body, terminators).
        let mut use_count = vec![0u32; self.insts.len()];
        let mut has_unused_add = false;
        for &b in &rpo {
            let blk = &self.blocks[b];
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(u) = v {
                        use_count[u as usize] = use_count[u as usize].saturating_add(1);
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(u), _, _)) = blk.term {
                use_count[u as usize] = use_count[u as usize].saturating_add(1);
            }
        }
        for &b in &rpo {
            for &i in &self.blocks[b].body {
                if use_count[i as usize] == 0 && is_atomic_add(&self.insts[i as usize]) {
                    has_unused_add = true;
                    break;
                }
            }
            if has_unused_add {
                break;
            }
        }
        if !has_unused_add {
            return false;
        }

        let in_loop = self.loop_blocks(&rpo);
        let ff = self.fixed_funcs();
        let mut infos = vec![UniformInfo::BOT; self.insts.len()];

        let val_info = |this: &Self, infos: &[UniformInfo], v: V| -> UniformInfo {
            match v {
                V::Inst(i) => infos[i as usize],
                V::Const(c) => match &this.consts[c as usize] {
                    (ty, Const::Int(x)) => {
                        if this.types[ty.0 as usize] == TypeDef::Int(32) {
                            UniformInfo::from_const_i32(*x as u32)
                        } else {
                            UniformInfo::UNIFORM
                        }
                    }
                    (_, Const::Float(_)) => UniformInfo::UNIFORM,
                    (_, Const::Aggregate(fields)) => {
                        if fields
                            .iter()
                            .all(|&f| !matches!(this.consts[f as usize].1, Const::Undef))
                        {
                            UniformInfo::UNIFORM
                        } else {
                            UniformInfo::BOT
                        }
                    }
                    (_, Const::Undef) => UniformInfo::BOT,
                },
                V::Global(_) | V::Func(_) => UniformInfo::UNIFORM,
            }
        };

        // Single RPO pass computes exact fixed point since every Op::Phi is conservatively BOT.
        for &b in &rpo {
            for &i in &self.blocks[b].body {
                let inst = &self.insts[i as usize];
                let is_i32 = self.types[inst.ty.0 as usize] == TypeDef::Int(32);
                let info = match &inst.op {
                    Op::Bin(op, a, b_val) => {
                        let ia = val_info(self, &infos, *a);
                        let ib = val_info(self, &infos, *b_val);
                        if !is_i32 {
                            if ia.is_uniform() && ib.is_uniform() {
                                UniformInfo::UNIFORM
                            } else {
                                UniformInfo::BOT
                            }
                        } else {
                            match op {
                                Bin::Add => {
                                    let z = ia.z.min(ib.z);
                                    let max = ia.max.checked_add(ib.max).unwrap_or(u32::MAX);
                                    let u_both = ia.u.min(ib.u);
                                    let k_need = 32 - u_both;
                                    let u_cf = if ia.z >= k_need || ib.z >= k_need {
                                        u_both
                                    } else {
                                        0
                                    };
                                    let u = u_cf.max(max.leading_zeros() as u8);
                                    UniformInfo { u, z: if max == 0 { 32 } else { z }, max }
                                }
                                Bin::Sub => {
                                    if ia.is_uniform() && ib.is_uniform() {
                                        UniformInfo { u: 32, z: ia.z.min(ib.z), max: u32::MAX }
                                    } else {
                                        UniformInfo::BOT
                                    }
                                }
                                Bin::Mul => {
                                    let z = ia.z.saturating_add(ib.z).min(32);
                                    let max = ia.max.checked_mul(ib.max).unwrap_or(u32::MAX);
                                    let u = if ia.is_uniform() && ib.is_uniform() {
                                        32
                                    } else {
                                        max.leading_zeros() as u8
                                    };
                                    UniformInfo { u, z: if max == 0 { 32 } else { z }, max }
                                }
                                Bin::Shl => {
                                    if let Some((32, k)) = self.int_k(*b_val)
                                        && k < 32
                                    {
                                        let k = k as u32;
                                        let u = if ia.is_uniform() {
                                            32
                                        } else {
                                            ia.u.saturating_sub(k as u8)
                                        };
                                        let z = ia.z.saturating_add(k as u8).min(32);
                                        let max = if k == 0 {
                                            ia.max
                                        } else if ia.max.leading_zeros() >= k {
                                            ia.max << k
                                        } else {
                                            u32::MAX
                                        };
                                        UniformInfo {
                                            u: u.max(max.leading_zeros() as u8),
                                            z: if max == 0 { 32 } else { z },
                                            max,
                                        }
                                    } else if ia.is_uniform() && ib.is_uniform() {
                                        UniformInfo::UNIFORM
                                    } else {
                                        UniformInfo::BOT
                                    }
                                }
                                Bin::LShr => {
                                    if let Some((32, k)) = self.int_k(*b_val)
                                        && k < 32
                                    {
                                        let k = k as u32;
                                        let max = ia.max >> k;
                                        let u = ia
                                            .u
                                            .saturating_add(k as u8)
                                            .min(32)
                                            .max(max.leading_zeros() as u8);
                                        let z = if max == 0 {
                                            32
                                        } else {
                                            ia.z.saturating_sub(k as u8)
                                        };
                                        UniformInfo { u, z, max }
                                    } else if ia.is_uniform() && ib.is_uniform() {
                                        UniformInfo::UNIFORM
                                    } else {
                                        UniformInfo::BOT
                                    }
                                }
                                Bin::AShr => {
                                    if let Some((32, k)) = self.int_k(*b_val)
                                        && k < 32
                                    {
                                        let k = k as u32;
                                        let u = if ia.u >= 1 {
                                            ia.u.saturating_add(k as u8).min(32)
                                        } else {
                                            0
                                        };
                                        let max = if ia.max < 0x8000_0000 {
                                            ia.max >> k
                                        } else {
                                            u32::MAX
                                        };
                                        let z = if ia.z == 32 {
                                            32
                                        } else {
                                            ia.z.saturating_sub(k as u8)
                                        };
                                        UniformInfo { u: u.max(max.leading_zeros() as u8), z, max }
                                    } else if ia.is_uniform() && ib.is_uniform() {
                                        UniformInfo::UNIFORM
                                    } else {
                                        UniformInfo::BOT
                                    }
                                }
                                Bin::And => {
                                    let z = ia.z.max(ib.z);
                                    let max = ia.max.min(ib.max);
                                    let mut u = ia.u.min(ib.u).max(max.leading_zeros() as u8);
                                    if let Some((32, m)) = self.int_k(*b_val)
                                        && (m as u32).trailing_zeros() >= u32::from(32 - ia.u)
                                    {
                                        u = 32;
                                    }
                                    if let Some((32, m)) = self.int_k(*a)
                                        && (m as u32).trailing_zeros() >= u32::from(32 - ib.u)
                                    {
                                        u = 32;
                                    }
                                    UniformInfo { u, z: if max == 0 { 32 } else { z }, max }
                                }
                                Bin::Or | Bin::Xor => {
                                    let z = ia.z.min(ib.z);
                                    let or_max = ia.max | ib.max;
                                    let max = if or_max == 0 {
                                        0
                                    } else {
                                        u32::MAX >> or_max.leading_zeros()
                                    };
                                    let u = ia.u.min(ib.u).max(max.leading_zeros() as u8);
                                    UniformInfo { u, z: if max == 0 { 32 } else { z }, max }
                                }
                                Bin::UDiv => {
                                    if let Some((32, k)) = self.int_k(*b_val)
                                        && k > 0
                                    {
                                        let k = k as u32;
                                        if k.is_power_of_two() {
                                            let sh = k.trailing_zeros() as u8;
                                            let max = ia.max >> sh;
                                            UniformInfo {
                                                u: ia
                                                    .u
                                                    .saturating_add(sh)
                                                    .min(32)
                                                    .max(max.leading_zeros() as u8),
                                                z: if max == 0 {
                                                    32
                                                } else {
                                                    ia.z.saturating_sub(sh)
                                                },
                                                max,
                                            }
                                        } else {
                                            let max = ia.max / k;
                                            let u = if ia.is_uniform() {
                                                32
                                            } else {
                                                max.leading_zeros() as u8
                                            };
                                            UniformInfo { u, z: if max == 0 { 32 } else { 0 }, max }
                                        }
                                    } else if ia.is_uniform() && ib.is_uniform() {
                                        UniformInfo::UNIFORM
                                    } else {
                                        UniformInfo::BOT
                                    }
                                }
                                Bin::URem => {
                                    if let Some((32, k)) = self.int_k(*b_val)
                                        && k > 0
                                    {
                                        let k = k as u32;
                                        let max = ia.max.min(k - 1);
                                        if ia.is_uniform() {
                                            UniformInfo {
                                                u: 32,
                                                z: if max == 0 { 32 } else { 0 },
                                                max,
                                            }
                                        } else {
                                            UniformInfo::from_bounded(max)
                                        }
                                    } else if ia.is_uniform() && ib.is_uniform() {
                                        UniformInfo::UNIFORM
                                    } else {
                                        UniformInfo::BOT
                                    }
                                }
                                Bin::SDiv => {
                                    if ia.is_uniform() && ib.is_uniform() {
                                        UniformInfo::UNIFORM
                                    } else {
                                        UniformInfo::BOT
                                    }
                                }
                            }
                        }
                    }
                    Op::Cast(cast, v) => {
                        let iv = val_info(self, &infos, *v);
                        if iv.is_uniform() {
                            UniformInfo::UNIFORM
                        } else if *cast == Cast::ZExt
                            && is_i32
                            && let TypeDef::Int(bits) = self.types[self.type_of(*v).0 as usize]
                            && bits < 32
                        {
                            UniformInfo::from_bounded((1u32 << bits) - 1)
                        } else {
                            UniformInfo::BOT
                        }
                    }
                    Op::Cmp(_, a, b_val) => {
                        if val_info(self, &infos, *a).is_uniform()
                            && val_info(self, &infos, *b_val).is_uniform()
                        {
                            UniformInfo::UNIFORM
                        } else {
                            UniformInfo::BOT
                        }
                    }
                    Op::Select(c, t, f_val) => {
                        let ic = val_info(self, &infos, *c);
                        if !ic.is_uniform() {
                            UniformInfo::BOT
                        } else {
                            let it = val_info(self, &infos, *t);
                            let if_ = val_info(self, &infos, *f_val);
                            if is_i32 {
                                let max = it.max.max(if_.max);
                                UniformInfo {
                                    u: it.u.min(if_.u).max(max.leading_zeros() as u8),
                                    z: if max == 0 { 32 } else { it.z.min(if_.z) },
                                    max,
                                }
                            } else if it.is_uniform() && if_.is_uniform() {
                                UniformInfo::UNIFORM
                            } else {
                                UniformInfo::BOT
                            }
                        }
                    }
                    Op::Extract(agg, _) => {
                        if val_info(self, &infos, *agg).is_uniform() {
                            UniformInfo::UNIFORM
                        } else {
                            UniformInfo::BOT
                        }
                    }
                    Op::Gep(_, base, indices) => {
                        if let V::Global(g) = *base
                            && self.globals[g as usize].init.is_some()
                            && indices.iter().all(|&idx| val_info(self, &infos, idx).is_uniform())
                        {
                            UniformInfo::UNIFORM
                        } else {
                            UniformInfo::BOT
                        }
                    }
                    Op::Load(p) => {
                        let const_global = match *p {
                            V::Global(g) => self.globals[g as usize].init.is_some(),
                            V::Inst(g) => matches!(
                                self.insts[g as usize].op,
                                Op::Gep(_, V::Global(id), _) if self.globals[id as usize].init.is_some()
                            ),
                            _ => false,
                        };
                        if const_global && val_info(self, &infos, *p).is_uniform() {
                            UniformInfo::UNIFORM
                        } else {
                            UniformInfo::BOT
                        }
                    }
                    Op::Call(f, args) => {
                        let name = self.funcs[*f as usize].name.as_str();
                        match name {
                            "dx.op.groupId.i32" | "dx.op.waveGetLaneCount" => UniformInfo::UNIFORM,
                            "dx.op.threadIdInGroup.i32" => {
                                match args.get(1).and_then(|&c| self.int_k(c)) {
                                    Some((32, c @ 0..=2)) => UniformInfo::from_bounded(
                                        threads[c as usize].saturating_sub(1),
                                    ),
                                    _ => UniformInfo::BOT,
                                }
                            }
                            "dx.op.flattenedThreadIdInGroup.i32" => {
                                let total = threads[0]
                                    .saturating_mul(threads[1])
                                    .saturating_mul(threads[2]);
                                UniformInfo::from_bounded(total.saturating_sub(1))
                            }
                            "dx.op.threadId.i32" => {
                                match args.get(1).and_then(|&c| self.int_k(c)) {
                                    Some((32, c @ 0..=2))
                                        if threads[c as usize].is_power_of_two() =>
                                    {
                                        let k = threads[c as usize].trailing_zeros() as u8;
                                        UniformInfo { u: 32 - k, z: 0, max: u32::MAX }
                                    }
                                    _ => UniformInfo::BOT,
                                }
                            }
                            "dx.op.createHandleFromBinding"
                            | "dx.op.createHandleFromHeap"
                            | "dx.op.annotateHandle" => {
                                if args[1..].iter().all(|&a| val_info(self, &infos, a).is_uniform())
                                {
                                    UniformInfo::UNIFORM
                                } else {
                                    UniformInfo::BOT
                                }
                            }
                            "dx.op.getDimensions" => {
                                if args.len() >= 3
                                    && val_info(self, &infos, args[1]).is_uniform()
                                    && (self.is_undef(args[2])
                                        || val_info(self, &infos, args[2]).is_uniform())
                                {
                                    UniformInfo::UNIFORM
                                } else {
                                    UniformInfo::BOT
                                }
                            }
                            _ if name.starts_with("dx.op.cbufferLoadLegacy.") => {
                                if args.len() >= 3
                                    && val_info(self, &infos, args[1]).is_uniform()
                                    && val_info(self, &infos, args[2]).is_uniform()
                                {
                                    UniformInfo::UNIFORM
                                } else {
                                    UniformInfo::BOT
                                }
                            }
                            _ if name.starts_with("dx.op.rawBufferLoad.") => {
                                if self.fixed_read(i, false, &ff)
                                    && args.len() >= 4
                                    && val_info(self, &infos, args[1]).is_uniform()
                                    && val_info(self, &infos, args[2]).is_uniform()
                                    && (self.is_undef(args[3])
                                        || val_info(self, &infos, args[3]).is_uniform())
                                {
                                    UniformInfo::UNIFORM
                                } else {
                                    UniformInfo::BOT
                                }
                            }
                            _ if self.match_umin_args(*f, args).is_some() => {
                                let ia = val_info(self, &infos, args[1]);
                                let ib = val_info(self, &infos, args[2]);
                                let max = ia.max.min(ib.max);
                                if ia.is_uniform() && ib.is_uniform() {
                                    UniformInfo {
                                        u: 32,
                                        z: if max == 0 { 32 } else { ia.z.min(ib.z) },
                                        max,
                                    }
                                } else {
                                    UniformInfo::from_bounded(max)
                                }
                            }
                            _ if name.starts_with("dx.op.binary.")
                                || name.starts_with("dx.op.unary.")
                                || name.starts_with("dx.op.tertiary.")
                                || name.starts_with("dx.op.unaryBits.")
                                || name.starts_with("dx.op.isSpecialFloat.") =>
                            {
                                if args[1..].iter().all(|&a| val_info(self, &infos, a).is_uniform())
                                {
                                    UniformInfo::UNIFORM
                                } else {
                                    UniformInfo::BOT
                                }
                            }
                            _ if !in_loop[b]
                                && (name.starts_with("dx.op.waveReadLaneFirst.")
                                    || name.starts_with("dx.op.waveActiveOp.")
                                    || name.starts_with("dx.op.waveActiveBit.")
                                    || name == "dx.op.waveAllTrue"
                                    || name == "dx.op.waveAnyTrue"
                                    || name == "dx.op.waveActiveBallot"
                                    || name.starts_with("dx.op.waveActiveAllEqual.")) =>
                            {
                                UniformInfo::UNIFORM
                            }
                            _ => UniformInfo::BOT,
                        }
                    }
                    Op::Phi(_) | Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => {
                        UniformInfo::BOT
                    }
                };
                infos[i as usize] = info;
            }
        }

        // Collect every qualifying fire-and-forget uniform atomicBinOp.i32(Add).
        let mut is_cand = vec![false; self.insts.len()];
        let mut blocks_to_split = Vec::new();
        for &b in &rpo {
            let mut hit = false;
            for &i in &self.blocks[b].body {
                if use_count[i as usize] != 0 {
                    continue;
                }
                let Op::Call(f, args) = &self.insts[i as usize].op else {
                    continue;
                };
                if *f != atomic_fn
                    || args.len() != 7
                    || self.int_k(args[0]) != Some((32, 78))
                    || self.int_k(args[2]) != Some((32, 0))
                {
                    continue;
                }
                if val_info(self, &infos, args[1]).is_uniform()
                    && val_info(self, &infos, args[3]).is_uniform()
                    && (self.is_undef(args[4]) || val_info(self, &infos, args[4]).is_uniform())
                    && (self.is_undef(args[5]) || val_info(self, &infos, args[5]).is_uniform())
                    && !self.is_undef(args[6])
                    && self.types[self.type_of(args[6]).0 as usize] == TypeDef::Int(32)
                {
                    is_cand[i as usize] = true;
                    hit = true;
                }
            }
            if hit {
                blocks_to_split.push(b);
            }
        }
        if blocks_to_split.is_empty() {
            return false;
        }

        // Lazily declare waveActiveOp.i32 and waveIsFirstLane only when at least one site matches.
        let i1t = self.int(1);
        let i8t = self.int(8);
        let i32t = self.int(32);
        let decl_dx = |m: &mut Self, name: &str, ret: Ty, params: &[Ty]| -> u32 {
            let mut all = Vec::with_capacity(1 + params.len());
            all.push(i32t);
            all.extend_from_slice(params);
            let fty = m.func_ty(ret, all);
            m.ptr(fty);
            let V::Func(f) = m.function(&format!("dx.op.{name}"), fty, Some(Attr::NoUnwind), false) else {
                unreachable!()
            };
            f
        };
        let wave_op_fn = decl_dx(self, "waveActiveOp.i32", i32t, &[i32t, i8t, i8t]);
        let first_fn = decl_dx(self, "waveIsFirstLane", i1t, &[]);
        let k119 = self.i32(119);
        let k0_i8 = self.i8(0);
        let k1_i8 = self.i8(1);
        let k110 = self.i32(110);

        let orig_blocks = self.blocks.len();
        let mut end_block: Vec<usize> = (0..orig_blocks).collect();

        for b in blocks_to_split {
            let orig_body = std::mem::take(&mut self.blocks[b].body);
            let orig_term = self.blocks[b].term.take();
            let mut cur_blk = b;
            let mut cur_body = Vec::new();

            for id in orig_body {
                if !is_cand[id as usize] {
                    cur_body.push(id);
                    continue;
                }
                let val = match &self.insts[id as usize].op {
                    Op::Call(_, args) => args[6],
                    _ => unreachable!(),
                };
                let sum_id = self.insts.len() as u32;
                self.insts.push(Inst {
                    ty: i32t,
                    op: Op::Call(wave_op_fn, vec![k119, val, k0_i8, k1_i8]),
                });
                let first_id = self.insts.len() as u32;
                self.insts.push(Inst {
                    ty: i1t,
                    op: Op::Call(first_fn, vec![k110]),
                });
                cur_body.push(sum_id);
                cur_body.push(first_id);

                let do_blk = self.new_block();
                let cont_blk = self.new_block();
                self.blocks[cur_blk].body = std::mem::take(&mut cur_body);
                self.blocks[cur_blk].term = Some(Term::CondBr(V::Inst(first_id), do_blk, cont_blk));

                if let Op::Call(_, ref mut args) = self.insts[id as usize].op {
                    args[6] = V::Inst(sum_id);
                }
                self.blocks[do_blk].body = vec![id];
                self.blocks[do_blk].term = Some(Term::Br(cont_blk));
                cur_blk = cont_blk;
            }
            self.blocks[cur_blk].body = cur_body;
            self.blocks[cur_blk].term = orig_term;
            end_block[b] = cur_blk;
        }

        // Rewrite incoming predecessor blocks on every phi whose predecessor was split.
        for blk in &self.blocks {
            for &p in &blk.phis {
                if let Op::Phi(ref mut incoming) = self.insts[p as usize].op {
                    for (_, pred_blk) in incoming.iter_mut() {
                        if *pred_blk < end_block.len() {
                            *pred_blk = end_block[*pred_blk];
                        }
                    }
                }
            }
        }
        true
    }

    /// Sound Intel/Xe2 `legacy_mul` redundancy elimination (`LEGACY_MUL_CLEAN`):
    ///
    /// - **Rewrite A:** `Saturate(legacy_mul(a, b)) -> Saturate(fmul(a, b))` (bit-exact across
    ///   all 2^64 f32 pairs: `0 * Inf/NaN = NaN -> Saturate(NaN) = +0.0`, `±0.0 -> +0.0`).
    /// - **Rewrite B:** Tier-1 `SignZeroObs` elimination of nonzero normal constant `-0.0`
    ///   scrubbers `Select(OEQ(x, 0.0), +0.0, k * x) -> k * x` when `k.is_normal()` and
    ///   either the sign of zero is unobservable (`!sign_zero_obs[sel]`) or
    ///   `k > 0.0 && known_nonneg_pos_zero(x)`.
    fn clean_legacy_mul(&mut self) -> bool {
        const DX_FABS: u64 = 6;
        const DX_SATURATE: u64 = 7;
        const DX_FMAX: u64 = 35;
        const DX_FMIN: u64 = 36;
        const DX_FMAD: u64 = 46;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ZeroSignFlow {
            Stop,
            Propagate,
            Seed,
        }

        let Some(f32_ty) = self
            .types
            .iter()
            .position(|t| *t == TypeDef::Float)
            .map(|i| Ty(i as u32))
        else {
            return false;
        };

        let reached = self.reached();

        let is_pos_zero = |m: &Self, v: V| m.float_k(v).is_some_and(|x| x.to_bits() == 0);
        let is_any_zero = |m: &Self, v: V| m.float_k(v).is_some_and(|x| x == 0.0);
        let is_bool_true = |m: &Self, v: V| m.int_k(v) == Some((1, 1));
        let is_cmp_zero = |m: &Self, v: V, p: u8, target: V| -> bool {
            let Some(Op::Cmp(op, lhs, rhs)) = m.defining_op(v) else {
                return false;
            };
            *op == p
                && ((*lhs == target && is_any_zero(m, *rhs))
                    || (*rhs == target && is_any_zero(m, *lhs)))
        };
        let is_oeq_zero = |m: &Self, v: V, target: V| is_cmp_zero(m, v, pred::OEQ, target);
        let is_une_zero = |m: &Self, v: V, target: V| -> bool {
            if is_cmp_zero(m, v, pred::UNE, target) {
                return true;
            }
            if let Some(Op::Bin(Bin::Xor, x, y)) = m.defining_op(v) {
                return (is_bool_true(m, *y) && is_oeq_zero(m, *x, target))
                    || (is_bool_true(m, *x) && is_oeq_zero(m, *y, target));
            }
            false
        };
        let strip_not = |m: &Self, v: V| -> Option<V> {
            let Some(Op::Bin(Bin::Xor, x, y)) = m.defining_op(v) else {
                return None;
            };
            if is_bool_true(m, *y) {
                Some(*x)
            } else if is_bool_true(m, *x) {
                Some(*y)
            } else {
                None
            }
        };

        // Matches `Select(cond, +0.0, mul)` (or swapped polarity `Select(!cond, mul, +0.0)`)
        // where `mul = FMul(a, b)` and `cond` tests `a == 0.0`, `b == 0.0`, or
        // `a == 0.0 || b == 0.0`.
        let legacy_mul_for_saturate = |m: &Self, sel: V| -> Option<V> {
            let V::Inst(sel_id) = sel else { return None };
            let sel_inst = &m.insts[sel_id as usize];
            if sel_inst.ty != f32_ty {
                return None;
            }
            let Op::Select(cond, t, f) = sel_inst.op else {
                return None;
            };
            let (swapped, mul) = if is_pos_zero(m, t) {
                (false, f)
            } else if is_pos_zero(m, f) {
                (true, t)
            } else {
                return None;
            };
            let V::Inst(mul_id) = mul else { return None };
            let mul_inst = &m.insts[mul_id as usize];
            if mul_inst.ty != f32_ty {
                return None;
            }
            let Op::Bin(Bin::Mul, a, b) = mul_inst.op else {
                return None;
            };
            let matches_normal = |c: V| -> bool {
                if is_oeq_zero(m, c, a) || is_oeq_zero(m, c, b) {
                    return true;
                }
                if let Some(Op::Bin(Bin::Or, x, y)) = m.defining_op(c) {
                    return (is_oeq_zero(m, *x, a) && is_oeq_zero(m, *y, b))
                        || (is_oeq_zero(m, *x, b) && is_oeq_zero(m, *y, a));
                }
                false
            };
            let ok = if !swapped {
                matches_normal(cond)
            } else if let Some(inner) = strip_not(m, cond) {
                matches_normal(inner)
            } else if is_une_zero(m, cond, a) || is_une_zero(m, cond, b) {
                true
            } else if let Some(Op::Bin(Bin::And, x, y)) = m.defining_op(cond) {
                (is_une_zero(m, *x, a) && is_une_zero(m, *y, b))
                    || (is_une_zero(m, *x, b) && is_une_zero(m, *y, a))
            } else {
                false
            };
            ok.then_some(mul)
        };

        // ---- Rewrite A: Saturate(legacy_mul(a, b)) -> Saturate(fmul(a, b)) ----
        let mut sat_updates: Vec<(u32, V)> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &id in &blk.body {
                if let Some(&[arg]) = self.dx_args(V::Inst(id), "dx.op.unary.f32", DX_SATURATE)
                    && let Some(mul) = legacy_mul_for_saturate(self, arg)
                {
                    sat_updates.push((id, mul));
                }
            }
        }
        let mut changed = !sat_updates.is_empty();
        for (id, mul) in sat_updates {
            if let Op::Call(_, args) = &mut self.insts[id as usize].op {
                args[1] = mul;
            }
        }

        // ---- Rewrite B: Tier-1 SignZeroObs elimination of normal-const -0.0 scrubbers ----
        let classify = |m: &Self, id: u32| -> ZeroSignFlow {
            let inst = &m.insts[id as usize];
            match &inst.op {
                Op::Cmp(..) => ZeroSignFlow::Stop,
                Op::Cast(Cast::FpToSi | Cast::FpToUi, _) => ZeroSignFlow::Stop,
                Op::Cast(..) => ZeroSignFlow::Seed,
                Op::Bin(Bin::Add | Bin::Sub | Bin::Mul, _, _) if inst.ty == f32_ty => {
                    ZeroSignFlow::Propagate
                }
                Op::Bin(..) => ZeroSignFlow::Seed,
                Op::Select(..) if inst.ty == f32_ty => ZeroSignFlow::Propagate,
                Op::Select(..) => ZeroSignFlow::Seed,
                Op::Phi(..) if inst.ty == f32_ty => ZeroSignFlow::Propagate,
                Op::Phi(..) => ZeroSignFlow::Stop,
                Op::Call(f, args) => {
                    let fname = m.funcs.get(*f as usize).map(|fn_| fn_.name.as_str());
                    let op = args.first().and_then(|&o| m.int_k(o));
                    match (fname, op) {
                        (Some("dx.op.unary.f32"), Some((32, DX_FABS | DX_SATURATE))) => {
                            ZeroSignFlow::Stop
                        }
                        (Some("dx.op.binary.f32"), Some((32, DX_FMAX | DX_FMIN))) => {
                            ZeroSignFlow::Propagate
                        }
                        (Some("dx.op.tertiary.f32"), Some((32, DX_FMAD))) => {
                            ZeroSignFlow::Propagate
                        }
                        _ => ZeroSignFlow::Seed,
                    }
                }
                Op::Store(..)
                | Op::AtomicRmw(..)
                | Op::CmpXchg(..)
                | Op::Load(..)
                | Op::Gep(..)
                | Op::Extract(..) => ZeroSignFlow::Seed,
            }
        };

        let mut sign_zero_obs = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark_f32 = |insts: &[Inst], obs: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(uid) = v
                && insts[uid as usize].ty == f32_ty
                && !obs[uid as usize]
            {
                obs[uid as usize] = true;
                work.push(uid);
            }
        };

        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &id in blk.phis.iter().chain(&blk.body) {
                if classify(self, id) == ZeroSignFlow::Seed {
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        mark_f32(&self.insts, &mut sign_zero_obs, &mut work, v);
                    });
                }
            }
        }
        while let Some(id) = work.pop() {
            if classify(self, id) == ZeroSignFlow::Propagate {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    mark_f32(&self.insts, &mut sign_zero_obs, &mut work, v);
                });
            }
        }

        let known_nonneg_pos_zero = |m: &Self, v: V| -> bool {
            if let Some(c) = m.float_k(v) {
                return c.is_finite() && c > 0.0;
            }
            let V::Inst(id) = v else { return false };
            match &m.insts[id as usize].op {
                Op::Cast(Cast::UiToFp, _) => true,
                Op::Call(f, args) => {
                    m.funcs.get(*f as usize).is_some_and(|fn_| fn_.name == "dx.op.unary.f32")
                        && args
                            .first()
                            .and_then(|&o| m.int_k(o))
                            .is_some_and(|(bits, op)| {
                                bits == 32 && matches!(op, DX_FABS | DX_SATURATE)
                            })
                }
                _ => false,
            }
        };

        // Matches `Select(FCmp(OEQ, x, 0.0), +0.0, mul)` (or swapped polarity / normal-const Or)
        // where `mul = FMul(k, x)` or `FMul(x, k)` and `k.is_normal()`. Returns `(mul, k, x)`.
        let normal_const_scrubber = |m: &Self, sel_id: u32| -> Option<(V, f32, V)> {
            let sel_inst = &m.insts[sel_id as usize];
            if sel_inst.ty != f32_ty {
                return None;
            }
            let Op::Select(cond, t, f) = sel_inst.op else {
                return None;
            };
            let (swapped, mul) = if is_pos_zero(m, t) {
                (false, f)
            } else if is_pos_zero(m, f) {
                (true, t)
            } else {
                return None;
            };
            let V::Inst(mul_id) = mul else { return None };
            let mul_inst = &m.insts[mul_id as usize];
            if mul_inst.ty != f32_ty {
                return None;
            }
            let Op::Bin(Bin::Mul, a, b) = mul_inst.op else {
                return None;
            };
            let checks_only_x = |c: V, k_val: V, x_val: V| -> bool {
                let matches_normal = |cc: V| -> bool {
                    if is_oeq_zero(m, cc, x_val) {
                        return true;
                    }
                    if let Some(Op::Bin(Bin::Or, u, v)) = m.defining_op(cc) {
                        return (is_oeq_zero(m, *u, x_val) && is_oeq_zero(m, *v, k_val))
                            || (is_oeq_zero(m, *u, k_val) && is_oeq_zero(m, *v, x_val));
                    }
                    false
                };
                if !swapped {
                    matches_normal(c)
                } else if let Some(inner) = strip_not(m, c) {
                    matches_normal(inner)
                } else if is_une_zero(m, c, x_val) {
                    true
                } else if let Some(Op::Bin(Bin::And, u, v)) = m.defining_op(c) {
                    (is_une_zero(m, *u, x_val) && is_une_zero(m, *v, k_val))
                        || (is_une_zero(m, *u, k_val) && is_une_zero(m, *v, x_val))
                } else {
                    false
                }
            };
            for (k_val, x_val) in [(a, b), (b, a)] {
                if let Some(k) = m.float_k(k_val)
                    && k.is_normal()
                    && checks_only_x(cond, k_val, x_val)
                {
                    return Some((mul, k, x_val));
                }
            }
            None
        };

        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any_repl = false;
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &id in &blk.body {
                if let Some((mul, k, x)) = normal_const_scrubber(self, id)
                    && (!sign_zero_obs[id as usize] || (k > 0.0 && known_nonneg_pos_zero(self, x)))
                {
                    repl[id as usize] = Some(mul);
                    any_repl = true;
                }
            }
        }
        if any_repl {
            for (b, blk) in self.blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &id in blk.phis.iter().chain(&blk.body) {
                    map_operands(&mut self.insts[id as usize].op, |v| {
                        let next = resolve(&repl, v);
                        if next != v {
                            changed = true;
                        }
                        next
                    });
                }
            }
        }
        changed
    }
}

/// Bitwise/range uniformity abstract value for [`Module::reduce_uniform_atomic_adds`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UniformInfo {
    /// Count of top bits (`32-u..32`) proven wave-uniform (`32` = entire value is uniform).
    u: u8,
    /// Count of low bits (`0..z`) proven identically zero across all lanes (`i32` only).
    z: u8,
    /// Unsigned upper bound (`v <= max`) for `i32` (`u32::MAX` if unknown or non-`i32`).
    max: u32,
}

impl UniformInfo {
    const BOT: Self = Self { u: 0, z: 0, max: u32::MAX };
    const UNIFORM: Self = Self { u: 32, z: 0, max: u32::MAX };

    fn from_const_i32(k: u32) -> Self {
        Self { u: 32, z: k.trailing_zeros() as u8, max: k }
    }

    fn from_bounded(max: u32) -> Self {
        if max == 0 {
            Self::from_const_i32(0)
        } else {
            Self { u: max.leading_zeros() as u8, z: 0, max }
        }
    }

    fn is_uniform(self) -> bool {
        self.u == 32
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum RefKey {
        Bin(u8, V, V),
        Cast(u8, Ty, V),
        Cmp(u8, V, V),
        Select(V, V, V),
        Extract(V, u32),
        Call(u32, Vec<V>),
        Gep(Ty, V, Vec<V>),
        Load(V),
    }

    fn ref_key(insts: &[Inst], types: &[TypeDef], i: u32) -> Option<RefKey> {
        let inst = &insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && matches!(types[inst.ty.0 as usize], TypeDef::Int(_));
                let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
                RefKey::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => RefKey::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => RefKey::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => RefKey::Select(*c, *t, *f),
            Op::Extract(a, n) => RefKey::Extract(*a, *n),
            Op::Call(f, args) => RefKey::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => RefKey::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => RefKey::Load(*p),
            _ => return None,
        })
    }

    #[test]
    fn inst_set_backward_shift_matches_hashmap_across_stress_ops() {
        let types = vec![TypeDef::Int(32), TypeDef::Float, TypeDef::Int(1)];
        let (i32t, f32t, i1t) = (Ty(0), Ty(1), Ty(2));

        // Build a diverse pool of instructions covering all 8 keyable Op variants
        // (including commutative int vs non-commutative float Bin, duplicate Calls/Geps)
        // plus unkeyable Phi/Store.
        let mut insts = Vec::new();
        let vals = [V::Const(0), V::Const(1), V::Const(2), V::Const(3), V::Const(4), V::Const(5)];
        for round in 0..3 {
            for &a in &vals {
                for &b in &vals {
                    // Commutative int Add (reversed on round 1 -> must collide!)
                    let (x, y) = if round == 1 { (b, a) } else { (a, b) };
                    insts.push(Inst { ty: i32t, op: Op::Bin(Bin::Add, x, y) });
                    // Non-commutative float Add (reversed -> must NOT collide when a != b!)
                    insts.push(Inst { ty: f32t, op: Op::Bin(Bin::Add, x, y) });
                    // Non-commutative int Sub
                    insts.push(Inst { ty: i32t, op: Op::Bin(Bin::Sub, x, y) });
                }
            }
            for k in 0..16u32 {
                insts.push(Inst { ty: f32t, op: Op::Cast(Cast::Bitcast, vals[(k % 6) as usize]) });
                insts.push(Inst { ty: i1t, op: Op::Cmp(pred::EQ, vals[(k % 6) as usize], vals[((k + 1) % 6) as usize]) });
                insts.push(Inst { ty: i32t, op: Op::Select(vals[0], vals[(k % 6) as usize], vals[((k + 2) % 6) as usize]) });
                insts.push(Inst { ty: i32t, op: Op::Extract(vals[(k % 6) as usize], k % 4) });
                insts.push(Inst { ty: i32t, op: Op::Call(k % 3, vec![vals[0], vals[(k % 6) as usize], vals[((k + 3) % 6) as usize]]) });
                insts.push(Inst { ty: i32t, op: Op::Gep(i32t, V::Global(0), vec![vals[0], vals[(k % 6) as usize]]) });
                insts.push(Inst { ty: i32t, op: Op::Load(vals[(k % 6) as usize]) });
            }
            insts.push(Inst { ty: i32t, op: Op::Phi(vec![(vals[0], 0)]) });
            insts.push(Inst { ty: i32t, op: Op::Store(vals[0], vals[1]) });
        }

        let mut set = InstSet::default();
        let mut ref_map: HashMap<RefKey, V> = HashMap::new();
        let mut active: Vec<(u64, u32, RefKey)> = Vec::new();
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for step in 0..2_000 {
            let action = next() % 10;
            if action == 0 && !active.is_empty() && step % 37 == 0 {
                set.clear();
                ref_map.clear();
                active.clear();
                assert_eq!(set.len, 0);
            } else if action < 4 && !active.is_empty() {
                // Remove from arbitrary position to exercise backward-shift across wrap boundaries.
                let pos = (next() as usize) % active.len();
                let (hash, idx, key) = active.swap_remove(pos);
                set.remove(hash, idx);
                let removed = ref_map.remove(&key);
                assert_eq!(removed, Some(V::Inst(idx)));
                assert_eq!(set.len, ref_map.len());
            } else {
                let idx = (next() as usize % insts.len()) as u32;
                let rk = ref_key(&insts, &types, idx);
                match (set.get_or_insert(&insts, &types, idx), rk) {
                    (Lookup::Unkeyable, None) => {}
                    (Lookup::Hit(got), Some(key)) => {
                        assert_eq!(ref_map.get(&key).copied(), Some(got));
                    }
                    (Lookup::Inserted(hash), Some(key)) => {
                        assert!(ref_map.insert(key.clone(), V::Inst(idx)).is_none());
                        active.push((hash, idx, key));
                    }
                    other => panic!("InstSet/HashMap divergence at step {step}: {other:?}"),
                }
                assert_eq!(set.len, ref_map.len());
            }
        }
        // Drain everything in reverse (LIFO dominator-tree pattern).
        while let Some((hash, idx, key)) = active.pop() {
            set.remove(hash, idx);
            assert_eq!(ref_map.remove(&key), Some(V::Inst(idx)));
        }
        assert_eq!(set.len, 0);
        assert!(ref_map.is_empty());
    }

    fn build_random_module(seed: u64) -> Module {
        let mut rng = seed ^ 0x517c_c1b7_2722_0a95;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut m = Module::default();
        let void = m.void();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let bind_ty = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let ptr_i8 = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_ret = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);

        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        let _main = m.function("main", main_ty, None, true);

        let f_bind_ty = m.func_ty(handle_ty, vec![i32t, bind_ty, i32t, i1t]);
        m.ptr(f_bind_ty);
        let f_bind = m.function("dx.op.createHandleFromBinding", f_bind_ty, Some(Attr::ReadNone), false);

        let f_ann_ty = m.func_ty(handle_ty, vec![i32t, handle_ty, props_ty]);
        m.ptr(f_ann_ty);
        let f_ann = m.function("dx.op.annotateHandle", f_ann_ty, Some(Attr::ReadNone), false);

        let f_load_ty = m.func_ty(res_ret, vec![i32t, handle_ty, i32t, i32t, i8t, i32t]);
        m.ptr(f_load_ty);
        let f_load = m.function("dx.op.rawBufferLoad.i32", f_load_ty, Some(Attr::ReadOnly), false);

        let f_store_ty = m.func_ty(void, vec![i32t, handle_ty, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t]);
        m.ptr(f_store_ty);
        let f_store = m.function("dx.op.rawBufferStore.i32", f_store_ty, Some(Attr::NoUnwind), false);

        let f_bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.ptr(f_bin_ty);
        let f_bin = m.function("dx.op.binary.i32", f_bin_ty, Some(Attr::ReadNone), false);

        let f_wave_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(f_wave_ty);
        let f_wave = m.function("dx.op.waveReadLaneFirst.i32", f_wave_ty, Some(Attr::ReadOnly), false);

        // Unused function + unused constant table to exercise DEAD cleanup.
        let f_dead_ty = m.func_ty(i32t, vec![i32t]);
        m.ptr(f_dead_ty);
        let _f_dead = m.function("dx.op.unusedHelper", f_dead_ty, Some(Attr::ReadNone), false);
        let arr_ty = m.array(4, i32t);
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c2 = m.i32(2);
        let c3 = m.i32(3);
        let tbl_init = m.aggregate(arr_ty, &[c0, c1, c2, c3]);
        let live_tbl = m.constant_global("live_tbl", tbl_init);
        let _dead_tbl = m.constant_global("dead_tbl", tbl_init);
        let lds = m.global("lds", arr_ty, 3);

        let b_entry = m.new_block();
        let b_then = m.new_block();
        let b_else = m.new_block();
        let b_join = m.new_block();
        let b_loop = m.new_block();
        let b_exit = m.new_block();

        let slot = m.i32(u32::from(SLOT_TABLES));
        let space = m.i32(ROOT_CBV_SPACE);
        let srv_cls = m.i8(0);
        let uav_cls = m.i8(1);
        let bind_srv = m.aggregate(bind_ty, &[slot, slot, space, srv_cls]);
        let bind_uav = m.aggregate(bind_ty, &[c1, c1, space, uav_cls]);
        let c11 = m.i32(11);
        let c16 = m.i32(16);
        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_load = m.i32(139);
        let op_store = m.i32(140);
        let op_bin = m.i32(40);
        let op_wave = m.i32(118);
        let b_false = m.bool(false);
        let props = m.aggregate(props_ty, &[c11, c0]);
        let h_raw = m.call(b_entry, f_bind, vec![op_bind, bind_srv, slot, b_false]);
        let h_srv = m.call(b_entry, f_ann, vec![op_ann, h_raw, props]);
        let h_uav_raw = m.call(b_entry, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b_entry, f_ann, vec![op_ann, h_uav_raw, props]);

        let undef = m.undef(i32t);
        let mask15 = m.i8(15);
        let four = m.i32(4);
        let mut pool: Vec<V> = vec![c0, c1, c2, c3];

        // Entry: fixed loads, ALU, branch facts (And / Cmp).
        for k in 0..8 {
            let off = m.i32(((next() % 4) as u32) * 4);
            let r = m.call(b_entry, f_load, vec![op_load, h_srv, off, undef, mask15, four]);
            let v = m.extract(b_entry, r, (k % 4) as u32);
            pool.push(v);
        }
        let cmp_a = m.cmp(b_entry, pred::IULT, pool[4], pool[5]);
        let cmp_b = m.cmp(b_entry, pred::NE, pool[6], c0);
        let cond = m.bin(b_entry, Bin::And, cmp_a, cmp_b);
        m.terminate(b_entry, Term::CondBr(cond, b_then, b_else));

        // Both branches emit redundant ALU, opposite compares, selects, casts, GEPs, loads, waves.
        let mut branch_out = [c0; 2];
        for (bi, &blk) in [b_then, b_else].iter().enumerate() {
            let mut local = pool.clone();
            for _ in 0..24 {
                let a = local[next() as usize % local.len()];
                let b = local[next() as usize % local.len()];
                let v = match next() % 8 {
                    0 => m.bin(blk, Bin::Add, a, b),
                    1 => m.bin(blk, Bin::Xor, a, b),
                    2 => m.bin(blk, Bin::And, a, b),
                    3 => {
                        let f = m.cast(blk, Cast::Bitcast, a, f32t);
                        m.cast(blk, Cast::Bitcast, f, i32t)
                    }
                    4 => {
                        let c = m.cmp(blk, pred::IUGE, pool[4], pool[5]);
                        m.select(blk, c, a, b)
                    }
                    5 => {
                        let off = m.i32(((next() % 4) as u32) * 4);
                        let r = m.call(blk, f_load, vec![op_load, h_srv, off, undef, mask15, four]);
                        m.extract(blk, r, 0)
                    }
                    6 => m.call(blk, f_bin, vec![op_bin, a, b]),
                    _ => {
                        let p = m.element(blk, live_tbl, c1);
                        m.load(blk, p)
                    }
                };
                local.push(v);
            }
            let last_v = *local.last().unwrap();
            let w1 = m.call(blk, f_wave, vec![op_wave, last_v]);
            let w2 = m.call(blk, f_wave, vec![op_wave, last_v]);
            let sum = m.bin(blk, Bin::Add, w1, w2);
            if bi == 0 && seed.is_multiple_of(2) {
                let p = m.element(blk, lds, c0);
                m.store(blk, p, sum);
            }
            branch_out[bi] = sum;
            m.terminate(blk, Term::Br(b_join));
        }

        // Duplicate phis in join block -> REUSE deduplicates them.
        let p1 = m.phi(b_join, i32t);
        let p2 = m.phi(b_join, i32t);
        m.set_phi(p1, vec![(branch_out[0], b_then), (branch_out[1], b_else)]);
        m.set_phi(p2, vec![(branch_out[1], b_else), (branch_out[0], b_then)]);
        let joined = m.bin(b_join, Bin::Add, p1, p2);
        // Constant branch on some seeds to exercise prune().
        if seed.is_multiple_of(3) {
            let always = m.bool(true);
            m.terminate(b_join, Term::CondBr(always, b_loop, b_exit));
        } else {
            m.terminate(b_join, Term::Br(b_loop));
        }

        // Loop with induction phi + invariant table read.
        let l_phi = m.phi(b_loop, i32t);
        let inv_r = m.call(b_loop, f_load, vec![op_load, h_srv, c0, undef, mask15, four]);
        let inv_v = m.extract(b_loop, inv_r, 0);
        let l_next = m.bin(b_loop, Bin::Add, l_phi, inv_v);
        let l_cmp = m.cmp(b_loop, pred::IULT, l_next, c16);
        m.set_phi(l_phi, vec![(joined, b_join), (l_next, b_loop)]);
        m.terminate(b_loop, Term::CondBr(l_cmp, b_loop, b_exit));

        let exit_phi = m.phi(b_exit, i32t);
        if seed.is_multiple_of(3) {
            m.set_phi(exit_phi, vec![(joined, b_join), (l_next, b_loop)]);
        } else {
            m.set_phi(exit_phi, vec![(l_next, b_loop)]);
        }
        m.call(
            b_exit,
            f_store,
            vec![op_store, h_uav, c0, undef, exit_phi, exit_phi, exit_phi, exit_phi, mask15, four],
        );
        m.terminate(b_exit, Term::Ret);
        m
    }

    #[test]
    fn optimise_usage_and_write_are_deterministic_across_random_modules() {
        for seed in 0..50u64 {
            let mut m1 = build_random_module(seed);
            let mut m2 = build_random_module(seed);
            m1.optimise(ALL);
            m2.optimise(ALL);
            assert_eq!(m1.usage(), m2.usage());
            m1.single_latches();
            m2.single_latches();
            let b1 = m1.write();
            let b2 = m2.write();
            assert_eq!(b1, b2, "non-deterministic output on seed {seed}");
            assert!(b1.starts_with(b"BC\xC0\xDE"));
            // Unused helper function & unused constant table must be dropped.
            assert!(!m1.funcs.iter().any(|f| f.name == "dx.op.unusedHelper"));
            assert!(!m1.globals.iter().any(|g| g.name == "dead_tbl"));
        }
    }

    #[test]
    #[ignore = "release microbenchmark"]
    fn benchmark_bitcode_opt_and_write() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1) Print combined digest of 50 seeded modules (for cross-branch bit-exact checks).
        let mut digest = blake3::Hasher::new();
        for seed in 0..50u64 {
            let mut m = build_random_module(seed);
            m.optimise(ALL);
            let u = m.usage();
            m.single_latches();
            let bytes = m.write();
            digest.update(&[
                u8::from(u.wave_ops),
                u8::from(u.int64),
                u8::from(u.typed_uav_loads),
                u8::from(u.heap_views),
                u8::from(u.heap_samplers),
                u8::from(u.atomic64),
            ]);
            digest.update(&(bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
        println!("50-module blake3={}", digest.finalize().to_hex());

        // 2) Benchmark building + optimising + writing 2,000 complex modules.
        let t0 = Instant::now();
        let mut total_bytes = 0usize;
        for seed in 0..2_000u64 {
            let mut m = build_random_module(seed);
            m.optimise(ALL);
            let _ = black_box(m.usage());
            m.single_latches();
            total_bytes += black_box(m.write()).len();
        }
        let elapsed_mod = t0.elapsed();

        // 3) Benchmark large single-shader lowering + opt + write (200 shaders × 400 loop steps).
        let mut big_digest = blake3::Hasher::new();
        let t1 = Instant::now();
        let mut big_bytes = 0usize;
        for k in 0..200u32 {
            let mut s = crate::emit::shader::Shader::new(false);
            s.threads = Some([64, 1, 1]);
            let b = s.entry;
            let h_srv = s.root_srv_handle(0);
            let h_uav = s.root_uav_handle(1);
            let undef = s.m.undef(s.t.i32);
            let mask = s.m.i8(15);
            let four = s.m.i32(4);
            let mut acc = s.m.i32(k);
            for step in 0..400u32 {
                let off = s.m.i32((step % 32) * 4);
                let r = s.op(b, "rawBufferLoad.i32", Attr::ReadOnly, s.t.res_ret, 139, &[h_srv, off, undef, mask, four]);
                let v0 = s.m.extract(b, r, 0);
                let v1 = s.m.extract(b, r, 1);
                let m0 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[v0, v1]);
                let m1 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[v0, v1]);
                let sum = s.m.bin(b, Bin::Add, m0, m1);
                acc = s.m.bin(b, Bin::Xor, acc, sum);
            }
            let out_off = s.m.i32(0);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[h_uav, out_off, undef, acc, acc, acc, acc, mask, four]);
            s.m.terminate(b, Term::Ret);
            let dxil = black_box(s.finish());
            if k < 4 {
                big_digest.update(&dxil);
            }
            big_bytes += dxil.len();
        }
        let elapsed_big = t1.elapsed();
        println!("large-shader blake3={}", big_digest.finalize().to_hex());

        println!(
            "2000 complex modules (build+opt+usage+write): {:.2}ms ({total_bytes} bytes)",
            elapsed_mod.as_secs_f64() * 1e3
        );
        println!(
            "200 large shaders (Shader::op+opt+write+md5): {:.2}ms ({big_bytes} bytes)",
            elapsed_big.as_secs_f64() * 1e3
        );
    }

    /// Two equal indices, one for a handle marked non-uniform and one for a handle that is
    /// not (when `second_non_uniform` is false): the index arguments of the two handles after
    /// [`REUSE`].
    fn handle_indices(second_non_uniform: bool) -> (V, V) {
        let mut m = Module::default();
        let (i32t, void) = (m.int(32), m.void());
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(tid_ty);
        let tid = m.function("dx.op.threadIdInGroup.i32", tid_ty, Some(Attr::ReadNone), false);
        let bool_t = m.int(1);
        let heap_ty = m.func_ty(i32t, vec![i32t, i32t, bool_t, bool_t]);
        m.ptr(heap_ty);
        let heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t, i32t, i32t]);
        m.ptr(sink_ty);
        let sink = m.function("dx.op.sink", sink_ty, Some(Attr::NoUnwind), false);
        let b = m.new_block();
        let (k95, k0, k1, k218) = (m.i32(95), m.i32(0), m.i32(1), m.i32(218));
        let (no, yes) = (m.bool(false), m.bool(true));
        let lane = m.call(b, tid, vec![k95, k0]);
        let a = m.bin(b, Bin::Add, lane, k1);
        let first = m.call(b, heap, vec![k218, a, no, yes]);
        let again = m.bin(b, Bin::Add, lane, k1);
        let flag = m.bool(second_non_uniform);
        let second = m.call(b, heap, vec![k218, again, no, flag]);
        m.call(b, sink, vec![k0, first, second]);
        m.terminate(b, Term::Ret);
        m.optimise(REUSE);
        let index = |m: &Module, h: V| {
            let V::Inst(i) = h else { panic!() };
            let Op::Call(_, args) = &m.insts[i as usize].op else { panic!() };
            args[1]
        };
        (index(&m, first), index(&m, second))
    }

    /// The index of each of three heap handles made from one value computed three times, the
    /// handles' non-uniform marks `flags`, after [`REUSE`].
    fn three_handle_indices(flags: [bool; 3]) -> [V; 3] {
        let mut m = Module::default();
        let (i32t, void) = (m.int(32), m.void());
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(tid_ty);
        let tid = m.function("dx.op.threadIdInGroup.i32", tid_ty, Some(Attr::ReadNone), false);
        let bool_t = m.int(1);
        let heap_ty = m.func_ty(i32t, vec![i32t, i32t, bool_t, bool_t]);
        m.ptr(heap_ty);
        let heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t, i32t, i32t, i32t]);
        m.ptr(sink_ty);
        let sink = m.function("dx.op.sink", sink_ty, Some(Attr::NoUnwind), false);
        let b = m.new_block();
        let (k95, k0, k1, k218) = (m.i32(95), m.i32(0), m.i32(1), m.i32(218));
        let no = m.bool(false);
        let lane = m.call(b, tid, vec![k95, k0]);
        let mut handles = Vec::new();
        for flag in flags {
            let index = m.bin(b, Bin::Add, lane, k1);
            let flag = m.bool(flag);
            handles.push(m.call(b, heap, vec![k218, index, no, flag]));
        }
        m.call(b, sink, vec![k0, handles[0], handles[1], handles[2]]);
        m.terminate(b, Term::Ret);
        m.optimise(REUSE);
        let index = |m: &Module, h: V| {
            let V::Inst(i) = h else { panic!() };
            let Op::Call(_, args) = &m.insts[i as usize].op else { panic!() };
            args[1]
        };
        [index(&m, handles[0]), index(&m, handles[1]), index(&m, handles[2])]
    }

    #[test]
    fn indices_of_one_kind_still_merge_after_one_of_the_other_kind() {
        // Uniform, then two non-uniform: the two non-uniform indices are one value, apart from
        // the uniform one (not one value each).
        let [u, n1, n2] = three_handle_indices([false, true, true]);
        assert_ne!(u, n1);
        assert_eq!(n1, n2);
        // The other way round.
        let [n, u1, u2] = three_handle_indices([true, false, false]);
        assert_ne!(n, u1);
        assert_eq!(u1, u2);
        // All of one kind: one value.
        let [a, b, c] = three_handle_indices([true, true, true]);
        assert!(a == b && b == c);
    }

    #[test]
    fn the_index_of_a_non_uniform_heap_handle_is_kept_apart_from_an_equal_uniform_one() {
        // A size query's handle and the loads' handle of one buffer (amdxc64 crash).
        let (a, b) = handle_indices(false);
        assert_ne!(a, b);
        // Of one kind: merged as before.
        let (a, b) = handle_indices(true);
        assert_eq!(a, b);
    }

    struct Kit {
        m: Module,
        b: usize,
        reads: V,
        writes: V,
    }

    fn kit() -> Kit {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let reads = m.function("dx.op.bufferLoad.i32", fty, Some(Attr::ReadOnly), false);
        let writes = m.function("dx.op.bufferStore.i32", fty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let b = m.new_block();
        Kit {
            m,
            b,
            reads,
            writes,
        }
    }

    fn stores(m: &Module, b: usize) -> Vec<Vec<V>> {
        m.blocks[b]
            .body
            .iter()
            .filter_map(|&i| match &m.insts[i as usize].op {
                Op::Call(g, args) if m.funcs[*g as usize].name.contains("Store") => {
                    Some(args.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn simplify_cfg_coalesces_chains_dead_diamonds_and_unlocks_cross_block_loads() {
        // 1. Chain `entry -> b1 -> b2` with chained single-pred phis and duplicate
        //    shared loads after an LDS store: coalescing into `entry` unlocks
        //    within-block `LOADS` reuse across the former block boundary.
        let mut k = kit();
        let i32t = k.m.int(32);
        let arr = k.m.array(4, i32t);
        let lds = k.m.global("lds", arr, 3);
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let (b1, b2) = (k.m.new_block(), k.m.new_block());

        let ptr0 = k.m.element(k.b, lds, k0);
        let ld0 = k.m.load(k.b, ptr0);
        k.m.store(k.b, ptr0, ld0);
        k.m.terminate(k.b, Term::Br(b1));

        let p1 = k.m.phi(b1, i32t);
        k.m.set_phi(p1, vec![(ld0, k.b)]);
        let ld1 = k.m.load(b1, ptr0);
        k.m.terminate(b1, Term::Br(b2));

        let p2 = k.m.phi(b2, i32t);
        k.m.set_phi(p2, vec![(p1, b1)]);
        let ld2 = k.m.load(b2, ptr0);
        let sum = k.m.bin(b2, Bin::Add, p2, ld1);
        let sum2 = k.m.bin(b2, Bin::Add, sum, ld2);
        k.m.call(b2, k.writes, vec![sum2, k1]);
        k.m.terminate(b2, Term::Ret);

        k.m.optimise(FOLD | REUSE | LOADS | DEAD);
        let reached = k.m.reached();
        assert_eq!(reached.iter().filter(|&&r| r).count(), 1);
        assert!(matches!(k.m.blocks[k.b].term, Some(Term::Ret)));
        let load_count = k.m.blocks[k.b]
            .body
            .iter()
            .filter(|&&id| matches!(k.m.insts[id as usize].op, Op::Load(_)))
            .count();
        assert_eq!(load_count, 2, "cross-block duplicate LDS load after store must reuse");
        k.m.write();

        // 2. Empty dead diamond collapses completely into a single straight-line block.
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let fty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(fty);
        let reads = m.function("dx.op.bufferLoad.i32", fty, Some(Attr::ReadOnly), false);
        let writes = m.function("dx.op.bufferStore.i32", fty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let b = m.new_block();
        let (one, two) = (m.i32(1), m.i32(2));
        let x = m.call(b, reads, vec![one, one]);
        let y = m.call(b, reads, vec![two, two]);
        let c = m.cmp(b, pred::IULT, x, y);
        let (then, other, join) = (m.new_block(), m.new_block(), m.new_block());
        m.terminate(b, Term::CondBr(c, then, other));
        let _dead_then = m.bin(then, Bin::Add, x, y);
        let _dead_other = m.bin(other, Bin::Xor, x, y);
        m.terminate(then, Term::Br(join));
        m.terminate(other, Term::Br(join));
        let p = m.phi(join, i32t);
        m.set_phi(p, vec![(x, then), (x, other)]);
        m.call(join, writes, vec![p, y]);
        m.terminate(join, Term::Ret);
        m.optimise(ALL);
        assert_eq!(m.reached().iter().filter(|&&r| r).count(), 1);
        assert!(matches!(m.blocks[b].term, Some(Term::Ret)));
        assert_eq!(stores(&m, b), [[x, y]]);
        m.write();

        // 3. Negative controls: live loop header and degenerate dead phi cycle.
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k4) = (k.m.i32(0), k.m.i32(1), k.m.i32(4));
        let (head, pre, dead_cyc, exit) =
            (k.m.new_block(), k.m.new_block(), k.m.new_block(), k.m.new_block());
        k.m.terminate(k.b, Term::Br(head));
        let iv = k.m.phi(head, i32t);
        let next = k.m.bin(head, Bin::Add, iv, k1);
        let more = k.m.cmp(head, pred::IULT, next, k4);
        k.m.terminate(head, Term::CondBr(more, head, pre));
        k.m.set_phi(iv, vec![(k0, k.b), (next, head)]);
        k.m.call(pre, k.writes, vec![next, k0]);
        k.m.terminate(pre, Term::Br(dead_cyc));
        let ca = k.m.phi(dead_cyc, i32t);
        let cb = k.m.phi(dead_cyc, i32t);
        k.m.set_phi(ca, vec![(cb, pre)]);
        k.m.set_phi(cb, vec![(ca, pre)]);
        k.m.call(dead_cyc, k.writes, vec![next, k1]);
        k.m.terminate(dead_cyc, Term::Br(exit));
        k.m.terminate(exit, Term::Ret);
        // Without DEAD first, dead phi cycle prevents merging `dead_cyc` into `pre`.
        k.m.optimise(FOLD);
        assert!(matches!(k.m.blocks[pre].term, Some(Term::Br(t)) if t == dead_cyc));
        assert!(!k.m.blocks[dead_cyc].phis.is_empty());
        k.m.write();
        // With FULL passes, `drop_dead_insts` clears the dead cycle and coalesces cleanly.
        k.m.optimise(ALL);
        assert!(matches!(k.m.blocks[pre].term, Some(Term::Ret)));
        assert_eq!(stores(&k.m, pre), [[next, k0], [next, k1]]);
        k.m.write();
    }

    #[test]
    fn simplify_cfg_resolves_descending_block_phi_chain() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let (one, two) = (k.m.i32(1), k.m.i32(2));
        let x_val = k.m.call(k.b, k.reads, vec![one, one]);
        let y_val = k.m.call(k.b, k.reads, vec![two, two]);
        let cond = k.m.cmp(k.b, pred::IULT, x_val, y_val);
        // Blocks in non-topological index order: chain `x(3) -> a(1) -> b(2)`.
        let a = k.m.new_block(); // 1
        let b = k.m.new_block(); // 2
        let x = k.m.new_block(); // 3
        let alt = k.m.new_block(); // 4
        k.m.terminate(k.b, Term::CondBr(cond, x, alt));
        k.m.call(alt, k.writes, vec![y_val, one]);
        k.m.terminate(alt, Term::Ret);

        // Allocate `p_b` before `p_a` so `p_b < p_a` in `insts`.
        let p_b = k.m.phi(b, i32t);
        let p_a = k.m.phi(a, i32t);
        k.m.set_phi(p_a, vec![(x_val, x)]);
        k.m.set_phi(p_b, vec![(p_a, a)]);

        k.m.terminate(x, Term::Br(a));
        k.m.terminate(a, Term::Br(b));
        k.m.call(b, k.writes, vec![p_b, two]);
        k.m.terminate(b, Term::Ret);

        k.m.optimise(FOLD | DEAD);
        let reached = k.m.reached();
        assert!(!reached[a] && !reached[b], "a and b must coalesce into x");
        assert!(reached[x]);
        assert!(matches!(k.m.blocks[x].term, Some(Term::Ret)));
        assert_eq!(stores(&k.m, x), [[x_val, two]]);
        k.m.write();
    }

    #[test]
    fn simplify_cfg_prune_then_coalesce_resolves_phi_via_repl() {
        // Exercises `prune()` -> `simplify_cfg` coalesce `repl` rewriting in one round.
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k2) = (k.m.i32(0), k.m.i32(1), k.m.i32(2));
        let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
        let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
        let true_k = k.m.bool(true);
        // Descending block indices: exit(3) -> alt(2) -> join `j`(1), dead `o`(4).
        let j = k.m.new_block(); // 1
        let alt = k.m.new_block(); // 2
        let exit = k.m.new_block(); // 3
        let o = k.m.new_block(); // 4
        k.m.terminate(k.b, Term::CondBr(true_k, j, o));
        k.m.terminate(o, Term::Br(j));

        let phi = k.m.phi(j, i32t);
        k.m.set_phi(phi, vec![(v1, k.b), (v2, o)]);
        let cond_in = k.m.call(k.b, k.reads, vec![k2, k2]);
        let c = k.m.cmp(j, pred::IULT, phi, cond_in);
        k.m.terminate(j, Term::CondBr(c, exit, alt));

        k.m.call(alt, k.writes, vec![phi, k2]);
        k.m.terminate(alt, Term::Br(exit));
        let succ_phi = k.m.phi(exit, i32t);
        k.m.set_phi(succ_phi, vec![(phi, j), (k0, alt)]);
        k.m.call(exit, k.writes, vec![succ_phi, k1]);
        k.m.terminate(exit, Term::Ret);

        // Run `prune` + `simplify_cfg` directly (no `merge` beforehand) so `repl` fires.
        assert!(k.m.prune());
        assert!(k.m.simplify_cfg(None));
        let reached = k.m.reached();
        assert!(!reached[j] && !reached[o], "j must coalesce into entry after prune");
        let Some(Term::CondBr(term_c, _, _)) = k.m.blocks[k.b].term else {
            panic!("expected CondBr in entry");
        };
        let &Op::Cmp(_, ca, _) = &k.m.insts[match term_c {
            V::Inst(id) => id as usize,
            _ => panic!("expected cmp inst as condition"),
        }]
        .op
        else {
            panic!("expected cmp op");
        };
        assert_eq!(ca, v1, "cmp operand must resolve through repl to v1");
        assert_eq!(stores(&k.m, alt), [[v1, k2]], "store operand must resolve to v1");
        let Op::Phi(inc) = &k.m.insts[match succ_phi {
            V::Inst(id) => id as usize,
            _ => panic!("expected phi inst"),
        }]
        .op
        else {
            panic!("expected phi");
        };
        assert_eq!(inc, &[(v1, k.b), (k0, alt)], "successor phi must rewrite operand and block");
        k.m.write();
    }

    #[test]
    fn simplify_cfg_condbr_same_target_agreeing_phis_folds() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k2) = (k.m.i32(0), k.m.i32(1), k.m.i32(2));
        let x = k.m.call(k.b, k.reads, vec![k0, k0]);
        let y = k.m.call(k.b, k.reads, vec![k1, k1]);
        let cond = k.m.cmp(k.b, pred::IULT, x, y);
        let b = k.m.new_block();
        let z = k.m.new_block();
        let t = k.m.new_block();
        let br_c = k.m.cmp(b, pred::IULT, y, k2);
        k.m.terminate(k.b, Term::CondBr(cond, b, z));
        k.m.terminate(b, Term::CondBr(br_c, t, t));
        k.m.terminate(z, Term::Br(t));
        let p = k.m.phi(t, i32t);
        k.m.set_phi(p, vec![(x, b), (x, b), (y, z)]);
        k.m.call(t, k.writes, vec![p, k0]);
        k.m.terminate(t, Term::Ret);

        assert!(k.m.simplify_cfg(None));
        assert!(matches!(k.m.blocks[b].term, Some(Term::Br(dst)) if dst == t));
        let Op::Phi(inc) = &k.m.insts[match p {
            V::Inst(id) => id as usize,
            _ => panic!("expected phi"),
        }]
        .op
        else {
            panic!("expected phi op");
        };
        assert_eq!(inc, &[(x, b), (y, z)]);
        k.m.write();
    }

    #[test]
    fn simplify_cfg_condbr_same_target_disagreeing_phis_kept() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let x = k.m.call(k.b, k.reads, vec![k0, k0]);
        let y = k.m.call(k.b, k.reads, vec![k1, k1]);
        let cond = k.m.cmp(k.b, pred::IULT, x, y);
        let b = k.m.new_block();
        let t = k.m.new_block();
        k.m.terminate(k.b, Term::Br(b));
        k.m.terminate(b, Term::CondBr(cond, t, t));
        let p = k.m.phi(t, i32t);
        k.m.set_phi(p, vec![(x, b), (y, b)]);
        k.m.call(t, k.writes, vec![p, k0]);
        k.m.terminate(t, Term::Ret);

        k.m.optimise(ALL);
        assert!(matches!(k.m.blocks[k.b].term, Some(Term::CondBr(_, a, c)) if a == t && c == t));
        let Op::Phi(inc) = &k.m.insts[match p {
            V::Inst(id) => id as usize,
            _ => panic!("expected phi"),
        }]
        .op
        else {
            panic!("expected phi op");
        };
        assert_eq!(inc.len(), 2);
        k.m.write();
    }

    #[test]
    fn simplify_cfg_condbr_self_loop_same_target() {
        let mut k = kit();
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let x = k.m.call(k.b, k.reads, vec![k0, k0]);
        let cond = k.m.cmp(k.b, pred::IULT, x, k1);
        let b = k.m.new_block();
        k.m.terminate(k.b, Term::Br(b));
        k.m.call(b, k.writes, vec![x, k0]);
        k.m.terminate(b, Term::CondBr(cond, b, b));

        k.m.optimise(ALL);
        let reached = k.m.reached();
        assert!(reached[k.b] && reached[b], "loop entry k.b and self-loop b remain distinct");
        assert!(matches!(k.m.blocks[b].term, Some(Term::Br(dst)) if dst == b));
        k.m.write();
    }

    #[test]
    fn simplify_cfg_thread_into_existing_pred_target_phi_free() {
        let mut k = kit();
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let x = k.m.call(k.b, k.reads, vec![k0, k0]);
        let y = k.m.call(k.b, k.reads, vec![k1, k1]);
        let cond = k.m.cmp(k.b, pred::IULT, x, y);
        let e = k.m.new_block();
        let t = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(cond, e, t));
        k.m.terminate(e, Term::Br(t));
        k.m.call(t, k.writes, vec![x, k1]);
        k.m.terminate(t, Term::Ret);

        k.m.optimise(ALL);
        let reached = k.m.reached();
        assert!(!reached[e] && !reached[t]);
        assert!(matches!(k.m.blocks[k.b].term, Some(Term::Ret)));
        assert_eq!(stores(&k.m, k.b), [[x, k1]]);
        k.m.write();
    }

    #[test]
    fn simplify_cfg_no_thread_into_phi_target() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let v1 = k.m.call(k.b, k.reads, vec![k0, k0]);
        let v2 = k.m.call(k.b, k.reads, vec![k1, k1]);
        let cond = k.m.cmp(k.b, pred::IULT, v1, v2);
        let e = k.m.new_block();
        let t = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(cond, e, t));
        k.m.terminate(e, Term::Br(t));
        let p = k.m.phi(t, i32t);
        k.m.set_phi(p, vec![(v1, e), (v2, k.b)]);
        k.m.call(t, k.writes, vec![p, k0]);
        k.m.terminate(t, Term::Ret);

        k.m.optimise(ALL);
        let reached = k.m.reached();
        assert!(reached[e] && reached[t], "empty edge block e must stay for t's phi");
        assert!(matches!(k.m.blocks[k.b].term, Some(Term::CondBr(_, a, b)) if a == e && b == t));
        let Op::Phi(inc) = &k.m.insts[match p {
            V::Inst(id) => id as usize,
            _ => panic!("expected phi"),
        }]
        .op
        else {
            panic!("expected phi op");
        };
        assert_eq!(inc, &[(v1, e), (v2, k.b)]);
        k.m.write();
    }

    #[test]
    fn simplify_cfg_trampoline_cycle_terminates() {
        let mut k = kit();
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let x = k.m.call(k.b, k.reads, vec![k0, k0]);
        let cond = k.m.cmp(k.b, pred::IULT, x, k1);
        let e1 = k.m.new_block();
        let e2 = k.m.new_block();
        let exit = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(cond, e1, exit));
        k.m.terminate(e1, Term::Br(e2));
        k.m.terminate(e2, Term::Br(e1));
        k.m.call(exit, k.writes, vec![x, k0]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(ALL);
        let reached = k.m.reached();
        let live_empty: Vec<usize> = [e1, e2].into_iter().filter(|&b| reached[b]).collect();
        assert_eq!(live_empty.len(), 1, "cycle collapses to a single self-loop block");
        let rep = live_empty[0];
        assert!(matches!(k.m.blocks[rep].term, Some(Term::Br(dst)) if dst == rep));
        k.m.write();
    }

    #[test]
    fn simplify_cfg_trampoline_chain_descending_indices() {
        let mut k = kit();
        let (k0, k1, k2, k3, k4, k5) = (
            k.m.i32(0),
            k.m.i32(1),
            k.m.i32(2),
            k.m.i32(3),
            k.m.i32(4),
            k.m.i32(5),
        );
        let x = k.m.call(k.b, k.reads, vec![k0, k0]);
        let c0 = k.m.cmp(k.b, pred::IULT, x, k1);
        let c1 = k.m.cmp(k.b, pred::IULT, x, k2);
        let c2 = k.m.cmp(k.b, pred::IULT, x, k3);
        let c3 = k.m.cmp(k.b, pred::IULT, x, k4);
        let c4 = k.m.cmp(k.b, pred::IULT, x, k5);
        let e1 = k.m.new_block();
        let e2 = k.m.new_block();
        let e3 = k.m.new_block();
        let t = k.m.new_block();
        let p0 = k.m.new_block();
        let p1 = k.m.new_block();
        let p2 = k.m.new_block();
        let p3 = k.m.new_block();
        let p4 = k.m.new_block();
        // Every node in `e3 -> e2 -> e1 -> t` has `pred_count >= 2` (e3: 3, e2: 2, e1: 2, t: 2),
        // blocking Step 2 coalescing so Step 3 threads `p4`, folds `p0`/`p2`, and reaps `e3 -> e2 -> e1`.
        k.m.terminate(k.b, Term::CondBr(c0, p0, p1));
        k.m.call(p0, k.writes, vec![x, k0]);
        k.m.terminate(p0, Term::CondBr(c1, e3, e2));
        k.m.call(p1, k.writes, vec![x, k1]);
        k.m.terminate(p1, Term::CondBr(c2, p2, p3));
        k.m.call(p2, k.writes, vec![x, k2]);
        k.m.terminate(p2, Term::CondBr(c3, e3, e1));
        k.m.call(p3, k.writes, vec![x, k3]);
        k.m.terminate(p3, Term::CondBr(c4, p4, t));
        k.m.call(p4, k.writes, vec![x, k4]);
        k.m.terminate(p4, Term::Br(e3));
        k.m.terminate(e3, Term::Br(e2));
        k.m.terminate(e2, Term::Br(e1));
        k.m.terminate(e1, Term::Br(t));
        k.m.call(t, k.writes, vec![x, k0]);
        k.m.terminate(t, Term::Ret);

        assert!(k.m.simplify_cfg(None));
        let reached = k.m.reached();
        assert!(!reached[e3] && !reached[e2] && !reached[e1] && reached[t]);
        assert!(matches!(k.m.blocks[p0].term, Some(Term::Br(dst)) if dst == t));
        assert!(matches!(k.m.blocks[p2].term, Some(Term::Br(dst)) if dst == t));
        assert!(matches!(k.m.blocks[p4].term, Some(Term::Br(dst)) if dst == t));
        k.m.write();
    }

    #[test]
    fn simplify_cfg_coalesces_latch_into_header_self_loop() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k4) = (k.m.i32(0), k.m.i32(1), k.m.i32(4));
        let h = k.m.new_block();
        let l = k.m.new_block();
        let exit = k.m.new_block();
        k.m.terminate(k.b, Term::Br(h));
        let iv = k.m.phi(h, i32t);
        k.m.terminate(h, Term::Br(l));
        let next = k.m.bin(l, Bin::Add, iv, k1);
        let c = k.m.cmp(l, pred::IULT, next, k4);
        k.m.terminate(l, Term::CondBr(c, h, exit));
        k.m.set_phi(iv, vec![(k0, k.b), (next, l)]);
        k.m.call(exit, k.writes, vec![next, k0]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(ALL);
        let reached = k.m.reached();
        assert!(reached[h] && !reached[l], "latch l must coalesce into h");
        let Op::Phi(inc) = &k.m.insts[match iv {
            V::Inst(id) => id as usize,
            _ => panic!("expected phi"),
        }]
        .op
        else {
            panic!("expected phi op");
        };
        assert_eq!(inc, &[(k0, k.b), (next, h)]);
        k.m.single_latches();
        k.m.write();
    }

    #[test]
    fn simplify_cfg_ignores_unreachable_preds_fold_only_and_dead() {
        for passes in [FOLD, ALL] {
            let mut k = kit();
            let i32t = k.m.int(32);
            let (k0, k1) = (k.m.i32(0), k.m.i32(1));
            let x = k.m.call(k.b, k.reads, vec![k0, k0]);
            let c = k.m.cmp(k.b, pred::IULT, x, k1);
            let b = k.m.new_block();
            let u1 = k.m.new_block();
            let u2 = k.m.new_block();
            k.m.terminate(k.b, Term::Br(b));
            let p = k.m.phi(b, i32t);
            k.m.set_phi(p, vec![(x, k.b)]);
            k.m.call(b, k.writes, vec![p, k0]);
            k.m.terminate(b, Term::Ret);
            // Unreachable cycle referencing `p` and branching into `b`.
            let bt = k.m.bool(true);
            let uc = k.m.bin(u1, Bin::Xor, c, bt);
            let _ = k.m.bin(u1, Bin::Add, p, k1);
            k.m.terminate(u1, Term::CondBr(uc, u2, b));
            k.m.terminate(u2, Term::Br(u1));

            k.m.optimise(passes);
            k.m.write();
        }
    }

    #[test]
    fn simplify_cfg_preserves_dedicated_loop_exit() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k4) = (k.m.i32(0), k.m.i32(1), k.m.i32(4));
        let init_v = k.m.call(k.b, k.reads, vec![k0, k0]);
        let init_c = k.m.cmp(k.b, pred::IULT, init_v, k4);
        let h = k.m.new_block();
        let exit_edge = k.m.new_block();
        let other_arm = k.m.new_block();
        let multi_exit = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(init_c, h, other_arm));
        let iv = k.m.phi(h, i32t);
        let next = k.m.bin(h, Bin::Add, iv, k1);
        let cont = k.m.cmp(h, pred::IULT, next, k4);
        k.m.terminate(h, Term::CondBr(cont, h, exit_edge));
        k.m.set_phi(iv, vec![(k0, k.b), (next, h)]);
        k.m.terminate(exit_edge, Term::Br(multi_exit));
        k.m.call(other_arm, k.writes, vec![init_v, k1]);
        k.m.terminate(other_arm, Term::Br(multi_exit));
        k.m.call(multi_exit, k.writes, vec![init_v, k0]);
        k.m.terminate(multi_exit, Term::Ret);

        k.m.optimise(ALL);
        let reached = k.m.reached();
        assert!(reached[exit_edge], "dedicated loop exit edge must be preserved");
        assert!(matches!(k.m.blocks[h].term, Some(Term::CondBr(_, back, ex)) if back == h && ex == exit_edge));
        k.m.write();
    }

    #[test]
    fn simplify_cfg_no_shared_latch_created() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let (k0, k1, k4) = (k.m.i32(0), k.m.i32(1), k.m.i32(4));
        let h_out = k.m.new_block();
        let h_in = k.m.new_block();
        let l_out = k.m.new_block();
        let exit = k.m.new_block();
        k.m.terminate(k.b, Term::Br(h_out));

        let iv_out = k.m.phi(h_out, i32t);
        let next_out = k.m.bin(h_out, Bin::Add, iv_out, k1);
        let cond_out = k.m.cmp(h_out, pred::IULT, next_out, k4);
        k.m.terminate(h_out, Term::CondBr(cond_out, h_in, exit));
        k.m.set_phi(iv_out, vec![(k0, k.b), (next_out, l_out)]);

        let iv_in = k.m.phi(h_in, i32t);
        let next_in = k.m.bin(h_in, Bin::Add, iv_in, k1);
        let cond_in = k.m.cmp(h_in, pred::IULT, next_in, k4);
        k.m.call(h_in, k.writes, vec![iv_in, iv_out]);
        k.m.terminate(h_in, Term::CondBr(cond_in, h_in, l_out));
        k.m.set_phi(iv_in, vec![(k0, h_out), (next_in, h_in)]);

        k.m.terminate(l_out, Term::Br(h_out));
        k.m.call(exit, k.writes, vec![next_out, k0]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(ALL);
        k.m.single_latches();
        let reached = k.m.reached();
        // Ensure no single block branches back to both h_out and h_in.
        for (b, blk) in k.m.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            if let Some(Term::CondBr(_, t, f)) = blk.term {
                assert!(
                    !((t == h_in && f == h_out) || (t == h_out && f == h_in)),
                    "block {b} must not share a latch for both loops"
                );
            }
        }
        k.m.write();
    }

    #[test]
    fn optimise_final_dce_runs_after_last_cfg_change() {
        let mut k = kit();
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let dead_arg = k.m.call(k.b, k.reads, vec![k0, k0]);
        let cmp = k.m.cmp(k.b, pred::IULT, dead_arg, k1);
        let e1 = k.m.new_block();
        let e2 = k.m.new_block();
        let exit = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(cmp, e1, e2));
        k.m.terminate(e1, Term::Br(exit));
        k.m.terminate(e2, Term::Br(exit));
        k.m.call(exit, k.writes, vec![k0, k1]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(ALL);
        assert!(matches!(k.m.blocks[k.b].term, Some(Term::Ret)));
        assert_eq!(stores(&k.m, k.b), [[k0, k1]]);
        assert!(
            !k.m.funcs.iter().any(|f| f.name == "dx.op.bufferLoad.i32"),
            "now-unused ReadOnly declaration must be dropped after final DCE"
        );
        k.m.write();
    }

    #[test]
    fn optimise_single_pass_flags_do_not_panic() {
        for flag in [DEAD, FOLD, FIRST, 0] {
            let mut m = build_random_module(7);
            m.optimise(flag);
            m.write();
        }
    }

    #[test]
    fn optimise_is_idempotent_with_cfg_simplification() {
        for seed in 0..30u64 {
            let mut m = build_random_module(seed);
            m.optimise(ALL);
            let b1 = m.write();
            m.optimise(ALL);
            let b2 = m.write();
            assert_eq!(b1, b2, "optimise(ALL) not idempotent on seed {seed}");
        }
    }

    #[test]
    fn loads_lanes_reuse_after_coalesce_but_not_across_join() {
        let build_wave_kit = || {
            let mut k = kit();
            let i1 = k.m.int(1);
            let i32t = k.m.int(32);
            let wty = k.m.func_ty(i1, vec![i32t, i1]);
            k.m.ptr(wty);
            let wave = k.m.function("waveAnyTrue.i1", wty, Some(Attr::ReadOnly), false);
            (k, wave)
        };
        let wave_calls = |m: &Module| -> usize {
            let reached = m.reached();
            m.blocks
                .iter()
                .enumerate()
                .filter(|&(b, _)| reached[b])
                .flat_map(|(_, blk)| blk.body.iter())
                .filter(|&&i| matches!(&m.insts[i as usize].op, Op::Call(f, _) if m.funcs[*f as usize].name == "waveAnyTrue.i1"))
                .count()
        };

        // 1. Coalesced `b -> b1` allows identical wave ops to merge within the combined block.
        let (mut k, wave) = build_wave_kit();
        let (k0, k1, op101) = (k.m.i32(0), k.m.i32(1), k.m.i32(101));
        let cond_src = k.m.call(k.b, k.reads, vec![k0, k0]);
        let bcond = k.m.cmp(k.b, pred::IULT, cond_src, k1);
        let w1 = k.m.call(k.b, wave, vec![op101, bcond]);
        let b1 = k.m.new_block();
        k.m.terminate(k.b, Term::Br(b1));
        let w2 = k.m.call(b1, wave, vec![op101, bcond]);
        let s1 = k.m.select(b1, w1, k1, k0);
        let s2 = k.m.select(b1, w2, k1, k0);
        let sum = k.m.bin(b1, Bin::Add, s1, s2);
        k.m.call(b1, k.writes, vec![sum, k0]);
        k.m.terminate(b1, Term::Ret);
        k.m.optimise(ALL);
        assert_eq!(wave_calls(&k.m), 1, "wave ops must reuse once b -> b1 coalesces");
        k.m.write();

        // 2. Across a non-empty diamond join, `join` cannot reuse `b`'s wave op.
        let (mut k, wave) = build_wave_kit();
        let (k0, k1, k2, op101) = (k.m.i32(0), k.m.i32(1), k.m.i32(2), k.m.i32(101));
        let cond_src = k.m.call(k.b, k.reads, vec![k0, k0]);
        let bcond = k.m.cmp(k.b, pred::IULT, cond_src, k1);
        let w_pre = k.m.call(k.b, wave, vec![op101, bcond]);
        let (bt, bf, join) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
        k.m.terminate(k.b, Term::CondBr(bcond, bt, bf));
        k.m.call(bt, k.writes, vec![k1, k0]);
        k.m.terminate(bt, Term::Br(join));
        k.m.call(bf, k.writes, vec![k2, k0]);
        k.m.terminate(bf, Term::Br(join));
        let w_join = k.m.call(join, wave, vec![op101, bcond]);
        let s_pre = k.m.select(join, w_pre, k1, k0);
        let s_join = k.m.select(join, w_join, k1, k0);
        let sum = k.m.bin(join, Bin::Add, s_pre, s_join);
        k.m.call(join, k.writes, vec![sum, k1]);
        k.m.terminate(join, Term::Ret);
        k.m.optimise(ALL);
        assert_eq!(wave_calls(&k.m), 2, "wave op in join must not reuse pre-branch wave op");
        k.m.write();
    }

    #[test]
    fn retype_float_phis_eliminates_loop_bitcasts_preserves_bits_and_validates() {
        // 1. Unit IR: i32 PHI carrying Bitcast(f32 -> i32), -0.0, denormal, and qNaN retypes to f32.
        let mut k = kit();
        let (i32t, f32t) = (k.m.int(32), k.m.float());
        let (k0, k1, k_nzero, k_denorm, k_nan) = (
            k.m.i32(0),
            k.m.i32(1),
            k.m.i32(0x8000_0000),
            k.m.i32(0x0000_0001),
            k.m.i32(0x7fc0_0001),
        );
        let init_bits = k.m.call(k.b, k.reads, vec![k0, k0]);
        let pick_nan = k.m.cmp(k.b, pred::EQ, init_bits, k0);
        let pick_denorm = k.m.cmp(k.b, pred::EQ, init_bits, k1);
        let br_nan = k.m.new_block();
        let br_other = k.m.new_block();
        let br_denorm = k.m.new_block();
        let br_nzero = k.m.new_block();
        let head = k.m.new_block();
        let exit = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(pick_nan, br_nan, br_other));
        k.m.terminate(br_other, Term::CondBr(pick_denorm, br_denorm, br_nzero));
        k.m.terminate(br_nan, Term::Br(head));
        k.m.terminate(br_denorm, Term::Br(head));
        k.m.terminate(br_nzero, Term::Br(head));

        let idx = k.m.phi(head, i32t);
        let f_phi = k.m.phi(head, i32t);
        let f_val = k.m.cast(head, Cast::Bitcast, f_phi, f32t);
        let one_f = k.m.f32(1.0f32.to_bits());
        let f_next = k.m.bin(head, Bin::Add, f_val, one_f);
        let f_next_i = k.m.cast(head, Cast::Bitcast, f_next, i32t);
        let next_idx = k.m.bin(head, Bin::Add, idx, k1);
        let more = k.m.cmp(head, pred::IULT, next_idx, k1);
        k.m.terminate(head, Term::CondBr(more, head, exit));
        k.m.set_phi(
            idx,
            vec![(k0, br_nan), (k0, br_denorm), (k0, br_nzero), (next_idx, head)],
        );
        k.m.set_phi(
            f_phi,
            vec![
                (k_nan, br_nan),
                (k_denorm, br_denorm),
                (k_nzero, br_nzero),
                (f_next_i, head),
            ],
        );

        let f_exit = k.m.cast(exit, Cast::Bitcast, f_phi, f32t);
        let f_exit_scaled = k.m.bin(exit, Bin::Add, f_exit, one_f);
        let f_exit_int = k.m.cast(exit, Cast::FpToSi, f_exit_scaled, i32t);
        let out_mix = k.m.bin(exit, Bin::Add, f_exit_int, idx);
        k.m.call(exit, k.writes, vec![k0, out_mix]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(FOLD | DEAD);
        let V::Inst(idx_id) = idx else { unreachable!() };
        let V::Inst(f_phi_id) = f_phi else { unreachable!() };
        assert_eq!(k.m.insts[idx_id as usize].ty, i32t, "integer induction phi stays i32");
        assert_eq!(k.m.insts[f_phi_id as usize].ty, f32t, "float loop phi must retype to f32");
        let Op::Phi(inc) = &k.m.insts[f_phi_id as usize].op else {
            panic!()
        };
        let has_bits = |bits: u32| {
            inc.iter().any(|&(v, _)| match v {
                V::Const(c) => matches!(k.m.consts[c as usize].1, Const::Float(b) if b == bits),
                _ => false,
            })
        };
        assert!(has_bits(0x7fc0_0001), "qNaN payload bit pattern must be preserved");
        assert!(has_bits(0x0000_0001), "denormal bit pattern must be preserved");
        assert!(has_bits(0x8000_0000), "-0.0 bit pattern must be preserved");
        assert!(inc.iter().any(|&(v, _)| v == f_next), "backedge must take f_next directly");

        // 2. Real Shader container validated by dxil.dll.
        let mut s = crate::emit::shader::Shader::new(false);
        s.threads = Some([1, 1, 1]);
        s.user_data = 1;
        let ud = s.user_data_handle();
        let (e, si32, sf32) = (s.entry, s.t.i32, s.t.f32);
        let cbuf_ret = s.m.named_struct("dx.types.CBufRet.f32", vec![sf32; 4]);
        let (sk0, sk1, sk4) = (s.m.i32(0), s.m.i32(1), s.m.i32(4));
        let seed_cb = s.op(e, "cbufferLoadLegacy.f32", Attr::ReadOnly, cbuf_ret, 59, &[ud, sk0]);
        let seed_f = s.m.extract(e, seed_cb, 0);
        let seed_f_i = s.m.cast(e, Cast::Bitcast, seed_f, si32);
        let head_b = s.m.new_block();
        let exit_b = s.m.new_block();
        s.m.terminate(e, Term::Br(head_b));
        let i_phi = s.m.phi(head_b, si32);
        let acc_i_phi = s.m.phi(head_b, si32);
        let acc_f = s.m.cast(head_b, Cast::Bitcast, acc_i_phi, sf32);
        let half_f = s.m.f32(0.5f32.to_bits());
        let acc_next_f = s.m.bin(head_b, Bin::Add, acc_f, half_f);
        let acc_next_i = s.m.cast(head_b, Cast::Bitcast, acc_next_f, si32);
        let i_next = s.m.bin(head_b, Bin::Add, i_phi, sk1);
        let cont = s.m.cmp(head_b, pred::IULT, i_next, sk4);
        s.m.terminate(head_b, Term::CondBr(cont, head_b, exit_b));
        s.m.set_phi(i_phi, vec![(sk0, e), (i_next, head_b)]);
        s.m.set_phi(acc_i_phi, vec![(seed_f_i, e), (acc_next_i, head_b)]);
        let final_f = s.m.cast(exit_b, Cast::Bitcast, acc_i_phi, sf32);
        let uav = s.heap_handle(exit_b, sk0, false, false, (11 | 0x1000, 0));
        let undef_f = s.m.undef(sf32);
        let undef = s.m.undef(si32);
        let mask1 = k_mask(&mut s.m);
        s.op(
            exit_b,
            "rawBufferStore.f32",
            Attr::NoUnwind,
            s.t.void,
            140,
            &[uav, sk0, undef, final_f, undef_f, undef_f, undef_f, mask1, sk4],
        );
        s.m.terminate(exit_b, Term::Ret);

        let V::Inst(acc_phi_id) = acc_i_phi else { unreachable!() };
        s.m.optimise(ALL);
        assert_eq!(s.m.insts[acc_phi_id as usize].ty, sf32);
        let mut dxil = s.finish();
        #[cfg(windows)]
        if let Some(path) = crate::emit::validator::Validator::default_path() {
            let mut v = crate::emit::validator::Validator::load(Some(&path))
                .expect("Windows SDK dxil.dll validator should load");
            v.validate(&mut dxil).unwrap();
        }
    }

    fn k_mask(m: &mut Module) -> V {
        m.i8(1)
    }

    #[test]
    fn retype_float_phis_rejects_signaling_nan_bits() {
        let mut k = kit();
        let (i32t, f32t) = (k.m.int(32), k.m.float());
        let (k0, k1, k_snan, k_inf) = (
            k.m.i32(0),
            k.m.i32(1),
            k.m.i32(0x7f80_0001),
            k.m.i32(0x7f80_0000),
        );
        let sel_in = k.m.call(k.b, k.reads, vec![k0, k0]);
        let cond = k.m.cmp(k.b, pred::EQ, sel_in, k0);
        let (br_a, br_b, head, exit) = (
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
        );
        k.m.terminate(k.b, Term::CondBr(cond, br_a, br_b));
        k.m.terminate(br_a, Term::Br(head));
        k.m.terminate(br_b, Term::Br(head));

        let idx = k.m.phi(head, i32t);
        let snan_phi = k.m.phi(head, i32t);
        let inf_phi = k.m.phi(head, i32t);
        let one_f = k.m.f32(1.0f32.to_bits());
        let snan_f = k.m.cast(head, Cast::Bitcast, snan_phi, f32t);
        let snan_next = k.m.bin(head, Bin::Add, snan_f, one_f);
        let snan_next_i = k.m.cast(head, Cast::Bitcast, snan_next, i32t);
        let inf_f = k.m.cast(head, Cast::Bitcast, inf_phi, f32t);
        let inf_next = k.m.bin(head, Bin::Add, inf_f, one_f);
        let inf_next_i = k.m.cast(head, Cast::Bitcast, inf_next, i32t);
        let next_idx = k.m.bin(head, Bin::Add, idx, k1);
        let more = k.m.cmp(head, pred::IULT, next_idx, k1);
        k.m.terminate(head, Term::CondBr(more, head, exit));
        k.m.set_phi(idx, vec![(k0, br_a), (k0, br_b), (next_idx, head)]);
        k.m.set_phi(
            snan_phi,
            vec![(k_snan, br_a), (k_inf, br_b), (snan_next_i, head)],
        );
        k.m.set_phi(
            inf_phi,
            vec![(k_inf, br_a), (k_inf, br_b), (inf_next_i, head)],
        );

        let snan_out = k.m.cast(exit, Cast::Bitcast, snan_phi, f32t);
        let inf_out = k.m.cast(exit, Cast::Bitcast, inf_phi, f32t);
        let sum_f = k.m.bin(exit, Bin::Add, snan_out, inf_out);
        let sum_i = k.m.cast(exit, Cast::FpToUi, sum_f, i32t);
        k.m.call(exit, k.writes, vec![k0, sum_i]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(FOLD | DEAD);
        let V::Inst(snan_id) = snan_phi else { unreachable!() };
        let V::Inst(inf_id) = inf_phi else { unreachable!() };
        assert_eq!(k.m.insts[snan_id as usize].ty, i32t, "sNaN incoming phi must remain i32");
        assert_eq!(k.m.insts[inf_id as usize].ty, f32t, "Inf incoming phi may retype to f32");
        k.m.write();
    }

    #[test]
    fn retype_float_phis_prunes_candidates_feeding_unretyped_cyclic_i32_phi() {
        let mut k = kit();
        let (i32t, f32t) = (k.m.int(32), k.m.float());
        let (k0, k1) = (k.m.i32(0), k.m.i32(1));
        let init_bits = k.m.call(k.b, k.reads, vec![k0, k0]);
        let init_f = k.m.cast(k.b, Cast::Bitcast, init_bits, f32t);
        let init_i = k.m.cast(k.b, Cast::Bitcast, init_f, i32t);

        let loop1 = k.m.new_block();
        let loop2 = k.m.new_block();
        let exit = k.m.new_block();
        k.m.terminate(k.b, Term::Br(loop1));

        let idx = k.m.phi(loop1, i32t);
        let p = k.m.phi(loop1, i32t);
        let s = k.m.phi(loop1, i32t);
        let p_f = k.m.cast(loop1, Cast::Bitcast, p, f32t);
        let one_f = k.m.f32(1.0f32.to_bits());
        let p_next_f = k.m.bin(loop1, Bin::Add, p_f, one_f);
        let p_next_i = k.m.cast(loop1, Cast::Bitcast, p_next_f, i32t);
        let next_idx = k.m.bin(loop1, Bin::Add, idx, k1);
        let more1 = k.m.cmp(loop1, pred::IULT, next_idx, k1);
        k.m.terminate(loop1, Term::CondBr(more1, loop1, loop2));
        k.m.set_phi(idx, vec![(k0, k.b), (next_idx, loop1)]);
        k.m.set_phi(p, vec![(init_i, k.b), (p_next_i, loop1)]);
        k.m.set_phi(s, vec![(init_i, k.b), (p, loop1)]);

        // Cyclic `i32` consumer PHI `q` never reaches a bitcast user, so it stays `i32`.
        // `p` feeds `q`, and `s` consumes `p`; both must be pruned so no dangling `f32`
        // edge enters `q` and no unresolved `s` input remains.
        let q = k.m.phi(loop2, i32t);
        let more2 = k.m.cmp(loop2, pred::IULT, init_bits, k1);
        k.m.set_phi(q, vec![(p, loop1), (q, loop2)]);
        k.m.terminate(loop2, Term::CondBr(more2, loop2, exit));

        let p_out = k.m.cast(exit, Cast::Bitcast, p, f32t);
        let s_out = k.m.cast(exit, Cast::Bitcast, s, f32t);
        let sum_f = k.m.bin(exit, Bin::Add, p_out, s_out);
        let sum_i = k.m.cast(exit, Cast::FpToSi, sum_f, i32t);
        k.m.call(exit, k.writes, vec![k0, sum_i]);
        k.m.terminate(exit, Term::Ret);

        assert!(!k.m.retype_float_phis());
        for phi_v in [p, s, q] {
            let V::Inst(id) = phi_v else { unreachable!() };
            let phi_ty = k.m.insts[id as usize].ty;
            assert_eq!(phi_ty, i32t, "PHI {id} must stay i32");
            let Op::Phi(inc) = &k.m.insts[id as usize].op else {
                panic!()
            };
            for &(v, _) in inc {
                assert_eq!(
                    k.m.type_of(v),
                    phi_ty,
                    "PHI {id} incoming {v:?} must match PHI type"
                );
            }
        }
        k.m.write();
    }

    #[test]
    fn retype_float_phis_rejects_negative_and_max_payload_snan() {
        let mut k = kit();
        let (i32t, f32t) = (k.m.int(32), k.m.float());
        let (k0, k1, one_f) = (k.m.i32(0), k.m.i32(1), k.m.f32(1.0f32.to_bits()));
        let (k_nsnan, k_msnan, k_qnan, k_ninf, k_ndenorm) = (
            k.m.i32(0xff80_0001),
            k.m.i32(0x7fbf_ffff),
            k.m.i32(0xffc0_0001),
            k.m.i32(0xff80_0000),
            k.m.i32(0x8000_0001),
        );
        let sel = k.m.call(k.b, k.reads, vec![k0, k0]);
        let c1 = k.m.cmp(k.b, pred::EQ, sel, k0);
        let b1 = k.m.new_block();
        let b2 = k.m.new_block();
        let head = k.m.new_block();
        let exit = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(c1, b1, b2));
        k.m.terminate(b1, Term::Br(head));
        k.m.terminate(b2, Term::Br(head));

        let idx = k.m.phi(head, i32t);
        let next_idx = k.m.bin(head, Bin::Add, idx, k1);
        let more = k.m.cmp(head, pred::IULT, next_idx, k1);
        k.m.set_phi(idx, vec![(k0, b1), (k0, b2), (next_idx, head)]);

        let make_loop_phi = |m: &mut Module, init_a: V, init_b: V| {
            let p = m.phi(head, i32t);
            let pf = m.cast(head, Cast::Bitcast, p, f32t);
            let next_f = m.bin(head, Bin::Add, pf, one_f);
            let next_i = m.cast(head, Cast::Bitcast, next_f, i32t);
            m.set_phi(p, vec![(init_a, b1), (init_b, b2), (next_i, head)]);
            (p, m.cast(exit, Cast::Bitcast, p, f32t))
        };

        let (p_nsnan, u_nsnan) = make_loop_phi(&mut k.m, k_nsnan, k_ninf);
        let (p_msnan, u_msnan) = make_loop_phi(&mut k.m, k_msnan, k_ninf);
        let (p_ok, u_ok) = make_loop_phi(&mut k.m, k_qnan, k_ninf);
        let (p_nd, u_nd) = make_loop_phi(&mut k.m, k_ndenorm, k_qnan);
        k.m.terminate(head, Term::CondBr(more, head, exit));

        let s1 = k.m.bin(exit, Bin::Add, u_nsnan, u_msnan);
        let s2 = k.m.bin(exit, Bin::Add, u_ok, u_nd);
        let sum = k.m.bin(exit, Bin::Add, s1, s2);
        let out_i = k.m.cast(exit, Cast::Bitcast, sum, i32t);
        k.m.call(exit, k.writes, vec![k0, out_i]);
        k.m.terminate(exit, Term::Ret);

        assert!(k.m.retype_float_phis());
        let ty_of = |v: V| -> Ty { k.m.type_of(v) };
        assert_eq!(ty_of(p_nsnan), i32t, "negative sNaN 0xff80_0001 must stay i32");
        assert_eq!(ty_of(p_msnan), i32t, "max-payload sNaN 0x7fbf_ffff must stay i32");
        assert_eq!(ty_of(p_ok), f32t, "0xffc0_0001 / 0xff80_0000 must retype to f32");
        assert_eq!(ty_of(p_nd), f32t, "0x8000_0001 / 0xffc0_0001 must retype to f32");

        let float_bits_in_phi = |phi: V| -> Vec<u32> {
            let V::Inst(id) = phi else { unreachable!() };
            let Op::Phi(inc) = &k.m.insts[id as usize].op else {
                panic!()
            };
            inc.iter()
                .filter_map(|&(v, _)| match v {
                    V::Const(c) => match k.m.consts[c as usize].1 {
                        Const::Float(b) => Some(b),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };
        assert_eq!(float_bits_in_phi(p_ok), vec![0xffc0_0001, 0xff80_0000]);
        assert_eq!(float_bits_in_phi(p_nd), vec![0x8000_0001, 0xffc0_0001]);
        k.m.write();
    }

    #[test]
    fn retype_float_phis_swapped_header_phis() {
        let mut results: Vec<[bool; 2]> = Vec::new();
        for p_first in [true, false] {
            let mut k = kit();
            let (i32t, f32t) = (k.m.int(32), k.m.float());
            let (k0, k1) = (k.m.i32(0), k.m.i32(1));
            let ra = k.m.call(k.b, k.reads, vec![k0, k0]);
            let rb = k.m.call(k.b, k.reads, vec![k0, k1]);
            let fa = k.m.cast(k.b, Cast::SiToFp, ra, f32t);
            let fb = k.m.cast(k.b, Cast::SiToFp, rb, f32t);
            let ba = k.m.cast(k.b, Cast::Bitcast, fa, i32t);
            let bb = k.m.cast(k.b, Cast::Bitcast, fb, i32t);
            let l = k.m.new_block();
            let exit = k.m.new_block();
            k.m.terminate(k.b, Term::Br(l));

            let (p, q) = if p_first {
                (k.m.phi(l, i32t), k.m.phi(l, i32t))
            } else {
                let q = k.m.phi(l, i32t);
                let p = k.m.phi(l, i32t);
                (p, q)
            };
            k.m.set_phi(p, vec![(ba, k.b), (q, l)]);
            k.m.set_phi(q, vec![(bb, k.b), (p, l)]);
            let pf = k.m.cast(l, Cast::Bitcast, p, f32t);
            let qf = k.m.cast(l, Cast::Bitcast, q, f32t);
            let cnt = k.m.call(l, k.reads, vec![k1, k0]);
            let cont = k.m.cmp(l, pred::NE, cnt, k0);
            k.m.terminate(l, Term::CondBr(cont, l, exit));
            let sum = k.m.bin(exit, Bin::Add, pf, qf);
            let sum_i = k.m.cast(exit, Cast::Bitcast, sum, i32t);
            k.m.call(exit, k.writes, vec![k0, sum_i]);
            k.m.terminate(exit, Term::Ret);

            assert!(k.m.retype_float_phis());
            for phi in [p, q] {
                let V::Inst(id) = phi else { unreachable!() };
                assert_eq!(k.m.insts[id as usize].ty, f32t);
                let Op::Phi(inc) = &k.m.insts[id as usize].op else {
                    panic!()
                };
                for &(v, _) in inc {
                    assert_eq!(k.m.type_of(v), f32t);
                }
            }
            k.m.write();
            results.push([k.m.type_of(p) == f32t, k.m.type_of(q) == f32t]);
        }
        assert_eq!(results[0], [true, true]);
        assert_eq!(results[0], results[1]);
    }

    #[test]
    fn retype_float_phis_duplicate_pred_entries_stay_identical() {
        let mut k = kit();
        let (i32t, f32t) = (k.m.int(32), k.m.float());
        let (k0, k_const, k_undef) = (k.m.i32(0), k.m.i32(0x3f80_0000), k.m.undef(i32t));
        let r = k.m.call(k.b, k.reads, vec![k0, k0]);
        let cond = k.m.cmp(k.b, pred::NE, r, k0);
        let h = k.m.new_block();
        k.m.terminate(k.b, Term::CondBr(cond, h, h));

        let p_const = k.m.phi(h, i32t);
        let p_undef = k.m.phi(h, i32t);
        k.m.set_phi(p_const, vec![(k_const, k.b), (k_const, k.b)]);
        k.m.set_phi(p_undef, vec![(k_undef, k.b), (k_undef, k.b)]);
        let f1 = k.m.cast(h, Cast::Bitcast, p_const, f32t);
        let f2 = k.m.cast(h, Cast::Bitcast, p_undef, f32t);
        let sum = k.m.bin(h, Bin::Add, f1, f2);
        let sum_i = k.m.cast(h, Cast::Bitcast, sum, i32t);
        k.m.call(h, k.writes, vec![k0, sum_i]);
        k.m.terminate(h, Term::Ret);

        assert!(k.m.retype_float_phis());
        for phi in [p_const, p_undef] {
            let V::Inst(id) = phi else { unreachable!() };
            assert_eq!(k.m.insts[id as usize].ty, f32t);
            let Op::Phi(inc) = &k.m.insts[id as usize].op else {
                panic!()
            };
            assert_eq!(inc.len(), 2);
            assert_eq!(inc[0], inc[1], "duplicate pred entries must stay identical V");
        }
        k.m.write();
    }

    #[test]
    fn retype_float_phis_idempotent_and_no_f32_type() {
        // 1. i32-only module (no float type registered) returns false cleanly.
        let mut k = kit();
        let i32t = k.m.int(32);
        let k0 = k.m.i32(0);
        let r = k.m.call(k.b, k.reads, vec![k0, k0]);
        let h = k.m.new_block();
        k.m.terminate(k.b, Term::Br(h));
        let p = k.m.phi(h, i32t);
        k.m.set_phi(p, vec![(r, k.b)]);
        k.m.call(h, k.writes, vec![k0, p]);
        k.m.terminate(h, Term::Ret);
        assert!(!k.m.retype_float_phis());
        k.m.write();

        // 2. Second call after retype returns false.
        let mut k2 = kit();
        let (i32t, f32t) = (k2.m.int(32), k2.m.float());
        let (k0, kf) = (k2.m.i32(0), k2.m.f32(1.0f32.to_bits()));
        let r = k2.m.call(k2.b, k2.reads, vec![k0, k0]);
        let rf = k2.m.cast(k2.b, Cast::SiToFp, r, f32t);
        let rbi = k2.m.cast(k2.b, Cast::Bitcast, rf, i32t);
        let br_f = k2.m.cmp(k2.b, pred::NE, r, k0);
        let (b1, b2, j) = (k2.m.new_block(), k2.m.new_block(), k2.m.new_block());
        k2.m.terminate(k2.b, Term::CondBr(br_f, b1, b2));
        k2.m.terminate(b1, Term::Br(j));
        k2.m.terminate(b2, Term::Br(j));
        let phi = k2.m.phi(j, i32t);
        let one_bits = k2.m.i32(0x3f80_0000);
        k2.m.set_phi(phi, vec![(rbi, b1), (one_bits, b2)]);
        let used = k2.m.cast(j, Cast::Bitcast, phi, f32t);
        let sum = k2.m.bin(j, Bin::Add, used, kf);
        let sum_i = k2.m.cast(j, Cast::Bitcast, sum, i32t);
        k2.m.call(j, k2.writes, vec![k0, sum_i]);
        k2.m.terminate(j, Term::Ret);
        assert!(k2.m.retype_float_phis());
        assert!(!k2.m.retype_float_phis(), "second retype call must return false");
        k2.m.write();
    }

    #[test]
    fn bitcast_select_fold() {
        let forms = crate::emit::lower::TEST_INTEL_FORMS.replace(Some(0));
        // 1. Fold `bitcast(select(c, bc(fa), undef_i)) -> select(c, fa, undef_f)`.
        let mut k = kit();
        let (i32t, f32t) = (k.m.int(32), k.m.float());
        let k0 = k.m.i32(0);
        let r = k.m.call(k.b, k.reads, vec![k0, k0]);
        let cond = k.m.cmp(k.b, pred::NE, r, k0);
        let fa = k.m.cast(k.b, Cast::SiToFp, r, f32t);
        let bc_fa = k.m.cast(k.b, Cast::Bitcast, fa, i32t);
        let undef_i = k.m.undef(i32t);
        let sel = k.m.select(k.b, cond, bc_fa, undef_i);
        let bc_sel = k.m.cast(k.b, Cast::Bitcast, sel, f32t);
        let out_i = k.m.cast(k.b, Cast::FpToSi, bc_sel, i32t);
        k.m.call(k.b, k.writes, vec![k0, out_i]);
        k.m.terminate(k.b, Term::Ret);

        let V::Inst(sel_id) = bc_sel else { unreachable!() };
        crate::emit::lower::TEST_INTEL_FORMS.set(Some(crate::emit::lower::INTEL_EXACT_F16));
        let mut changed = false;
        assert_eq!(k.m.simplify(sel_id, &mut changed), None);
        assert!(!changed);
        let V::Inst(id) = sel else { unreachable!() };
        assert_eq!(k.m.insts[id as usize].ty, i32t);
        assert!(matches!(k.m.insts[id as usize].op, Op::Select(..)));
        crate::emit::lower::TEST_INTEL_FORMS.set(Some(0));
        k.m.optimise(FOLD | DEAD);
        assert!(matches!(
            k.m.insts[sel_id as usize].op,
            Op::Select(c, a, b) if c == cond && a == fa && matches!(b, V::Const(ci) if k.m.consts[ci as usize] == (f32t, Const::Undef))
        ));
        k.m.write();

        // 2. sNaN on second arm must refuse the fold WITHOUT leaking constants into `m.consts` from the first arm.
        let mut k2 = kit();
        let (i32t, f32t) = (k2.m.int(32), k2.m.float());
        let (k0, k_one_bits, k_snan) = (k2.m.i32(0), k2.m.i32(0x3f80_0000), k2.m.i32(0x7f80_0001));
        let r = k2.m.call(k2.b, k2.reads, vec![k0, k0]);
        let cond = k2.m.cmp(k2.b, pred::NE, r, k0);
        let sel = k2.m.select(k2.b, cond, k_one_bits, k_snan);
        let bc_sel = k2.m.cast(k2.b, Cast::Bitcast, sel, f32t);
        let out_i = k2.m.cast(k2.b, Cast::FpToSi, bc_sel, i32t);
        k2.m.call(k2.b, k2.writes, vec![k0, out_i]);
        k2.m.terminate(k2.b, Term::Ret);

        let consts_before = k2.m.consts.len();
        let mut changed = false;
        let V::Inst(bc_id) = bc_sel else { unreachable!() };
        assert_eq!(k2.m.simplify(bc_id, &mut changed), None);
        assert!(!changed, "sNaN second arm must not fold");
        assert_eq!(
            k2.m.consts.len(),
            consts_before,
            "failed select-bitcast fold must not leak first-arm f32 constant"
        );
        crate::emit::lower::TEST_INTEL_FORMS.set(forms);
    }

    struct RawFuseKit {
        m: Module,
        b: usize,
        i32t: Ty,
        h_a: V,
        h_b: V,
        f_load_f32: V,
        f_load_i32: V,
        f_store_i32: V,
        f_bin_i32: V,
        f_barrier: V,
        f_sink: V,
        op_load: V,
        op_store: V,
        op_umin: V,
        op_barrier: V,
        undef: V,
        align4: V,
    }

    fn raw_fuse_kit() -> RawFuseKit {
        let mut m = Module::default();
        let void = m.void();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let bind_ty = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let ptr_i8 = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let ret_f32 = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);
        let ret_i32 = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);

        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);

        let f_bind_ty = m.func_ty(handle_ty, vec![i32t, bind_ty, i32t, i1t]);
        m.ptr(f_bind_ty);
        let f_bind = m.function("dx.op.createHandleFromBinding", f_bind_ty, Some(Attr::ReadNone), false);

        let f_ann_ty = m.func_ty(handle_ty, vec![i32t, handle_ty, props_ty]);
        m.ptr(f_ann_ty);
        let f_ann = m.function("dx.op.annotateHandle", f_ann_ty, Some(Attr::ReadNone), false);

        let f_load_f32_ty = m.func_ty(ret_f32, vec![i32t, handle_ty, i32t, i32t, i8t, i32t]);
        m.ptr(f_load_f32_ty);
        let f_load_f32 = m.function("dx.op.rawBufferLoad.f32", f_load_f32_ty, Some(Attr::ReadOnly), false);

        let f_load_i32_ty = m.func_ty(ret_i32, vec![i32t, handle_ty, i32t, i32t, i8t, i32t]);
        m.ptr(f_load_i32_ty);
        let f_load_i32 = m.function("dx.op.rawBufferLoad.i32", f_load_i32_ty, Some(Attr::ReadOnly), false);

        let f_store_i32_ty = m.func_ty(
            void,
            vec![i32t, handle_ty, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t],
        );
        m.ptr(f_store_i32_ty);
        let f_store_i32 = m.function("dx.op.rawBufferStore.i32", f_store_i32_ty, Some(Attr::NoUnwind), false);

        let f_bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.ptr(f_bin_ty);
        let f_bin_i32 = m.function("dx.op.binary.i32", f_bin_ty, Some(Attr::ReadNone), false);

        let f_bar_ty = m.func_ty(void, vec![i32t, i32t]);
        m.ptr(f_bar_ty);
        let f_barrier = m.function("dx.op.barrier", f_bar_ty, Some(Attr::NoDuplicate), false);

        let f_sink_ty = m.func_ty(void, vec![i32t]);
        m.ptr(f_sink_ty);
        let f_sink = m.function("test.sink", f_sink_ty, Some(Attr::NoUnwind), false);

        let b = m.new_block();
        let (c0, c1, c11, space) = (m.i32(0), m.i32(1), m.i32(11), m.i32(ROOT_CBV_SPACE));
        let srv = m.i8(0);
        let bind_a = m.aggregate(bind_ty, &[c0, c0, space, srv]);
        let bind_b = m.aggregate(bind_ty, &[c1, c1, space, srv]);
        let props = m.aggregate(props_ty, &[c11, c0]);
        let (op_bind, op_ann, bf) = (m.i32(217), m.i32(216), m.bool(false));
        let ha_raw = m.call(b, f_bind, vec![op_bind, bind_a, c0, bf]);
        let h_a = m.call(b, f_ann, vec![op_ann, ha_raw, props]);
        let hb_raw = m.call(b, f_bind, vec![op_bind, bind_b, c1, bf]);
        let h_b = m.call(b, f_ann, vec![op_ann, hb_raw, props]);

        let op_load = m.i32(139);
        let op_store = m.i32(140);
        let op_umin = m.i32(40);
        let op_barrier = m.i32(80);
        let undef = m.undef(i32t);
        let align4 = m.i32(4);

        RawFuseKit {
            m,
            b,
            i32t,
            h_a,
            h_b,
            f_load_f32,
            f_load_i32,
            f_store_i32,
            f_bin_i32,
            f_barrier,
            f_sink,
            op_load,
            op_store,
            op_umin,
            op_barrier,
            undef,
            align4,
        }
    }

    fn raw_loads_in(m: &Module, b: usize) -> Vec<(String, u8, u32)> {
        let mut out = Vec::new();
        for &id in &m.blocks[b].body {
            if let Op::Call(f, args) = &m.insts[id as usize].op {
                let name = &m.funcs[*f as usize].name;
                if name.starts_with("dx.op.rawBufferLoad.") {
                    let mask = m.int_k(args[4]).map(|k| k.1 as u8).unwrap_or(0);
                    let align = m.int_k(args[5]).map(|k| k.1 as u32).unwrap_or(0);
                    out.push((name.clone(), mask, align));
                }
            }
        }
        out
    }

    impl RawFuseKit {
        fn raw_f32(&mut self, h: V, off: V, mask: u8) -> V {
            let mv = self.m.i8(mask);
            self.m.call(self.b, self.f_load_f32, vec![self.op_load, h, off, self.undef, mv, self.align4])
        }

        fn raw_i32(&mut self, h: V, off: V, mask: u8) -> V {
            let mv = self.m.i8(mask);
            self.m.call(self.b, self.f_load_i32, vec![self.op_load, h, off, self.undef, mv, self.align4])
        }

        fn extract_i32_from_f32(&mut self, agg: V, idx: u32) -> V {
            let f = self.m.extract(self.b, agg, idx);
            self.m.cast(self.b, Cast::Bitcast, f, self.i32t)
        }

        fn sink_f32(&mut self, v: V) {
            let bits = self.m.cast(self.b, Cast::Bitcast, v, self.i32t);
            self.m.call(self.b, self.f_sink, vec![bits]);
        }
    }

    use crate::emit::shader::Shader;

    fn table_loop() -> Shader {
        let mut s = Shader::new(false);
        s.threads = Some([8, 1, 1]);
        let b = s.entry;
        let body = s.m.new_block();
        let exit = s.m.new_block();
        let zero = s.m.i32(0);
        let four = s.m.i32(4);
        let tid = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[zero]);
        let limit = s.m.bin(b, Bin::Shl, tid, four);
        let mut offset = s.m.phi(body, s.t.i32);
        let start = offset;
        let uav = s.root_uav_handle(0);
        let undef = s.m.undef(s.t.i32);
        let one = s.m.i8(1);
        for slot in [SLOT_TABLES, SLOT_SHIFTS, crate::emit::shader::SLOT_MEMORY] {
            let h = s.root_srv_handle(slot);
            let byte = s.m.bin(body, Bin::Add, zero, four);
            let v = s.op(body, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret,
                139, &[h, byte, undef, one, four]);
            let f = s.m.extract(body, v, 0);
            let x = s.m.cast(body, Cast::Bitcast, f, s.t.i32);
            s.op(body, "rawBufferStore.i32", Attr::NoUnwind, s.t.void,
                140, &[uav, offset, undef, x, undef, undef, undef, one, four]);
            offset = s.m.bin(body, Bin::Add, offset, four);
        }
        s.m.set_phi(start, vec![(zero, b), (offset, body)]);
        s.m.terminate(b, Term::Br(body));
        let more = s.m.cmp(body, pred::IULT, offset, limit);
        s.m.terminate(body, Term::CondBr(more, body, exit));
        s.m.terminate(exit, Term::Ret);
        s
    }

    #[test]
    fn host_table_loops_and_off_bytes() {
        use crate::emit::{INTEL_HOST_TABLE_HOIST, INTEL_HOST_TABLE_LCA};
        assert_eq!((MODULE | ALL) & (HOST_TABLE_HOIST | HOST_TABLE_LCA), 0);
        let on = INTEL_HOST_TABLE_HOIST | INTEL_HOST_TABLE_LCA;
        for stage in 0..3 {
            let mut s = table_loop();
            match stage {
                0 => {}
                1 => { s.pixel = true; s.threads = None; }
                _ => s.mesh = Some(crate::emit::shader::Mesh {
                    max_vertices: 3, max_primitives: 1, topology: 2,
                }),
            }
            let pass = s.table_passes(on);
            assert_eq!(s.table_passes(0), 0);
            s.m.optimise(MODULE | pass);
            assert_eq!(raw_loads_in(&s.m, s.entry).len(), 3);
            s.m.write();
        }
        let dxil = |forms| {
            let prev = crate::emit::lower::TEST_INTEL_FORMS.replace(Some(forms));
            let bytes = table_loop().finish();
            crate::emit::lower::TEST_INTEL_FORMS.set(prev);
            bytes
        };
        let off = dxil(0);
        assert_eq!(off, dxil(INTEL_HOST_TABLE_LCA));
        let active = dxil(on);
        assert_ne!(active, off);
        crate::emit::lower::exact_f16_tests::check_table_dxil(&active);
    }

    #[test]
    fn host_table_sharing_requires_mode_two() {
        let mut s = Shader::new(false);
        let entry = s.entry;
        let left = s.m.new_block();
        let right = s.m.new_block();
        let h = s.root_srv_handle(SLOT_TABLES);
        let zero = s.m.i32(0);
        let tid = s.op(entry, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[zero]);
        let cond = s.m.cmp(entry, pred::NE, tid, zero);
        s.m.terminate(entry, Term::CondBr(cond, left, right));
        for arm in [left, right] {
            let args = [h, tid, s.m.undef(s.t.i32), s.m.i8(1), s.m.i32(4)];
            s.op(arm, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &args);
            s.m.terminate(arm, Term::Ret);
        }
        assert!(!s.m.hoist_tables(false));
        s.m.optimise(HOST_TABLE_HOIST | HOST_TABLE_LCA | REUSE | FIXED);
        assert_eq!(raw_loads_in(&s.m, entry).len(), 1);
        assert!(raw_loads_in(&s.m, left).is_empty());
        assert!(raw_loads_in(&s.m, right).is_empty());
        s.m.write();
    }

    #[test]
    fn host_table_speculation_is_closed() {
        let mut s = Shader::new(false);
        let b = s.entry;
        let (zero, one, mask, width) = (s.m.i32(0), s.m.i32(1), s.m.i32(31), s.m.i32(32));
        let wave = s.op(b, "waveGetLaneIndex", Attr::ReadNone, s.t.i32, 111, &[]);
        let amt = s.m.bin(b, Bin::And, wave, mask);
        let f = s.m.f32(0);
        let check = |s: &Shader, v: V| {
            let V::Inst(id) = v else { unreachable!() };
            s.m.table_speculatable(id)
        };
        assert!(!check(&s, wave));
        for op in [Bin::Shl, Bin::LShr, Bin::AShr] {
            let dynamic = s.m.bin(b, op, one, wave);
            let bad = s.m.bin(b, op, one, width);
            let safe = s.m.bin(b, op, one, amt);
            assert!(!check(&s, dynamic));
            assert!(!check(&s, bad));
            assert!(check(&s, safe));
        }
        for op in [Cast::FpToSi, Cast::FpToUi] {
            let cast = s.m.cast(b, op, f, s.t.i32);
            assert!(!check(&s, cast));
        }
        let fp = s.m.bin(b, Bin::Add, f, f);
        assert!(!check(&s, fp));
        let handles = [s.root_uav_handle(SLOT_TABLES), s.root_srv_handle(SLOT_STRIDES)];
        for h in handles {
            let args = [h, zero, s.m.undef(s.t.i32), s.m.i8(1), s.m.i32(4)];
            let r = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &args);
            assert!(!check(&s, r));
        }
    }

    const LIMITS: HeapLimits = HeapLimits {
        title: 606_782,
        heap: 999_999,
    };

    fn capped(s: &mut Shader, x: V, cap: u32) -> V {
        let cap = s.m.i32(cap);
        s.op(s.entry, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[x, cap])
    }

    fn dword(s: &mut Shader, h: V, off: V) -> V {
        let args = [h, off, s.m.undef(s.t.i32), s.m.i8(1), s.m.i32(4)];
        let r = s.op(s.entry, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &args);
        let f = s.m.extract(s.entry, r, 0);
        s.m.cast(s.entry, Cast::Bitcast, f, s.t.i32)
    }

    // Build the real t252/t253 bindings without changing process-wide heap limits.
    fn biased_view(mixed: bool) -> (Shader, V, V) {
        let mut s = Shader::new(false);
        let b = s.entry;
        let (zero, two, four, five, top) = (s.m.i32(0), s.m.i32(2), s.m.i32(4), s.m.i32(5), s.m.i32(31));
        let root = s.root_srv_handle(if mixed { SLOT_TABLES } else { 0 });
        let src = dword(&mut s, root, zero);
        let (word, slot, fed) = if mixed {
            let high = s.m.bin(b, Bin::LShr, src, top);
            let tag = s.m.cmp(b, pred::NE, high, zero);
            let heap = s.m.i32(LIMITS.title + 1);
            let slot = s.m.select(b, tag, heap, src);
            (src, slot, Some((tag, s.m.bin(b, Bin::Shl, src, four))))
        } else {
            let index = s.m.bin(b, Bin::LShr, src, five);
            let slot = capped(&mut s, index, LIMITS.title);
            (slot, slot, None)
        };
        let heap = capped(&mut s, slot, LIMITS.heap);
        let h = s.heap_handle(b, heap, false, false, (11, 0));
        let shifts = s.root_srv_handle(SLOT_SHIFTS);
        let index = capped(&mut s, word, crate::emit::shader::SLOT_STRIDES_COUNT - 1);
        let byte = s.m.bin(b, Bin::Shl, index, two);
        let shift = dword(&mut s, shifts, byte);
        let bias = fed.map_or(shift, |(tag, offset)| s.m.select(b, tag, offset, shift));
        (s, h, bias)
    }

    fn guarded(s: &mut Shader, base: V, bias: V, compare_base: bool) -> V {
        let sum = s.m.bin(s.entry, Bin::Add, base, bias);
        let carry =
            s.m.cmp(s.entry, pred::IULT, sum, if compare_base { base } else { bias });
        s.m.select(s.entry, carry, base, sum)
    }

    fn shifted_reads(mixed: bool, count: u32) -> Module {
        let (mut s, h, bias) = biased_view(mixed);
        let b = s.entry;
        let mut value = s.m.i32(0);
        for i in 0..count {
            let base = s.m.i32(112 + 4 * i);
            let sel = guarded(&mut s, base, bias, i % 2 != 0);
            let x = dword(&mut s, h, sel);
            value = s.m.bin(b, Bin::Xor, value, x);
        }
        let ty = s.m.func_ty(s.t.void, vec![s.t.i32]);
        s.m.ptr(ty);
        let sink = s.m.function("test.sink", ty, Some(Attr::NoUnwind), false);
        s.m.call(b, sink, vec![value]);
        s.m.terminate(b, Term::Ret);
        s.m
    }

    #[test]
    fn bounded_table_and_raw_shifts_feed_raw_fuse() {
        for mixed in [false, true] {
            for count in 2..=4 {
                let mut m = shifted_reads(mixed, count);
                m.optimise(ALL & !DEAD);
                assert!(m.fuse_raw_loads(&m.effects(), Some(LIMITS)));
                m.optimise(DEAD);
                let loads = raw_loads_in(&m, 0);
                assert_eq!(loads.len(), 3); // original word, t253, fused data
                assert_eq!(loads[2], ("dx.op.rawBufferLoad.f32".into(), (1 << count) - 1, 4));
                assert!(!m.blocks[0].body.iter().any(|&id| matches!(m.insts[id as usize].op, Op::Cmp(pred::IULT, ..))));
                m.write();
            }
        }
    }

    #[test]
    fn bounded_bias_rejects_unknowns_markers_and_overflow() {
        let (mut s, h, bias) = biased_view(false);
        let phi = s.m.phi(s.entry, s.t.i32);
        let marker = s.m.i32(crate::emit::SHIFT_STRUCTURE);
        let k = s.m.i32(112);
        let overflow = s.m.i32(u32::MAX - 11);
        let other = s.root_srv_handle(7);
        let arbitrary = dword(&mut s, other, k);
        for (base, shift) in [(k, marker), (k, phi), (k, arbitrary), (phi, bias), (overflow, bias)] {
            let sel = guarded(&mut s, base, shift, false);
            let off = capped(&mut s, sel, 0x7fff_ffc0);
            assert!(s.m.bounded_bias(h, off, LIMITS).is_none());
        }
        let safe = s.m.i32(u32::MAX - 12);
        let bounded = capped(&mut s, arbitrary, 1024);
        for base in [safe, bounded] {
            let sel = guarded(&mut s, base, bias, true);
            let off = capped(&mut s, sel, 0x7fff_ffc0);
            assert!(s.m.bounded_bias(h, off, LIMITS).unwrap().delta.is_none());
            assert!(s.m.bounded_bias(other, off, LIMITS).is_none());
        }
    }

    #[test]
    fn mixed_bias_requires_the_same_table_word_and_an_inactive_clamp_to_widen() {
        let (mut s, h, bias) = biased_view(true);
        let Op::Select(tag, fed, shift) = *s.m.defining_op(bias).unwrap() else { unreachable!() };
        let marker = s.m.i32(crate::emit::SHIFT_STRUCTURE);
        let wrong_shift = s.m.select(s.entry, tag, fed, marker);
        let wrong_fed = s.m.select(s.entry, tag, marker, shift);
        for bad in [wrong_shift, wrong_fed, shift, fed] {
            assert!(s.m.raw_bias_max(h, bad, LIMITS).is_none());
        }
        for (k, can_widen) in [(0xffc0, true), (0xffc4, false), (1, false)] {
            let base = s.m.i32(k);
            let sel = guarded(&mut s, base, bias, false);
            let off = capped(&mut s, sel, 0x7fff_ffc0);
            assert_eq!(s.m.bounded_bias(h, off, LIMITS).unwrap().delta.is_some(), can_widen);
        }
    }

    #[test]
    fn bounded_bias_gate_off_is_byte_identical() {
        let mut reference = shifted_reads(true, 4);
        reference.optimise(ALL);
        for passes in [ALL | RAW_FUSE, ALL | BOUNDED_BIAS] {
            let mut m = shifted_reads(true, 4);
            m.optimise(passes);
            assert_eq!(raw_loads_in(&m, 0).len(), 6);
            assert_eq!(m.write(), reference.write());
        }
    }

    #[test]
    fn raw_fuse_fuses_constant_and_table_byte_base_chains_with_align4() {
        // 1. 4 consecutive constant rawBufferLoad.f32 (0, 4, 8, 12) wrapped in Shader::op's
        //    UMin(..., 0x7FFF_FFC0) collapse to 1 load (mask=15, align=4).
        let mut k = raw_fuse_kit();
        let clamp = k.m.i32(0x7FFF_FFC0);
        let mut sum = k.m.i32(0);
        let ha = k.h_a;
        for off in [0u32, 4, 8, 12] {
            let c = k.m.i32(off);
            let clamped = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, c, clamp]);
            let r = k.raw_f32(ha, clamped, 1);
            let bi = k.extract_i32_from_f32(r, 0);
            sum = k.m.bin(k.b, Bin::Add, sum, bi);
        }
        k.m.call(k.b, k.f_sink, vec![sum]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(ALL | RAW_FUSE);
        assert_eq!(
            raw_loads_in(&k.m, k.b),
            vec![("dx.op.rawBufferLoad.f32".into(), 15, 4)],
            "4 consecutive constant rawBufferLoad.f32 must collapse to 1 mask=15 align=4 load"
        );
        k.m.write();

        // 2. `table_byte_base = (u >> 5) << 2` + 0/4/8/12 (wrapped in UMin(..., 0x7FFF_FFC0))
        //    collapses to 1 load (mask=15, align=4) and eliminates dead Adds/UMins.
        let mut k = raw_fuse_kit();
        let (ha, hb) = (k.h_a, k.h_b);
        let c0 = k.m.i32(0);
        let r_u = k.raw_i32(hb, c0, 1);
        let u = k.m.extract(k.b, r_u, 0);
        let k5 = k.m.i32(5);
        let k2 = k.m.i32(2);
        let slot = k.m.bin(k.b, Bin::LShr, u, k5);
        let table_base = k.m.bin(k.b, Bin::Shl, slot, k2);
        let clamp = k.m.i32(0x7FFF_FFC0);
        let mut acc = k.m.i32(0);
        for d in [0u32, 4, 8, 12] {
            let off = if d == 0 {
                table_base
            } else {
                let kd = k.m.i32(d);
                k.m.bin(k.b, Bin::Add, table_base, kd)
            };
            let clamped = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, off, clamp]);
            let r = k.raw_f32(ha, clamped, 1);
            let bi = k.extract_i32_from_f32(r, 0);
            acc = k.m.bin(k.b, Bin::Xor, acc, bi);
        }
        k.m.call(k.b, k.f_sink, vec![acc]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(ALL | RAW_FUSE);
        let loads = raw_loads_in(&k.m, k.b);
        assert_eq!(
            loads,
            vec![
                ("dx.op.rawBufferLoad.i32".into(), 1, 4),
                ("dx.op.rawBufferLoad.f32".into(), 15, 4),
            ],
            "table_byte_base + 0/4/8/12 must fuse into 1 mask=15 align=4 load"
        );
        k.m.write();

        // 3. Disjoint `Or(And(x, 0xFFF0), 4/8/12)`, out-of-order (12, 8, 4, 0),
        //    and overlapping width-2 + width-2 -> width-3 (mask=7).
        let mut k = raw_fuse_kit();
        let (ha, hb) = (k.h_a, k.h_b);
        let c0 = k.m.i32(0);
        let r_u = k.raw_i32(hb, c0, 1);
        let u = k.m.extract(k.b, r_u, 0);
        let mask_ff0 = k.m.i32(0xFFF0);
        let base_and = k.m.bin(k.b, Bin::And, u, mask_ff0);
        let mut acc = k.m.i32(0);
        for d in [12u32, 8, 4, 0] {
            let off = if d == 0 {
                base_and
            } else {
                let kd = k.m.i32(d);
                k.m.bin(k.b, Bin::Or, base_and, kd)
            };
            let r = k.raw_f32(ha, off, 1);
            let bi = k.extract_i32_from_f32(r, 0);
            acc = k.m.bin(k.b, Bin::Add, acc, bi);
        }
        // Separate non-adjacent overlapping pair at base_and + 32 (mask=3) and + 36 (mask=3) -> mask=7
        let k32 = k.m.i32(32);
        let k36 = k.m.i32(36);
        let o32 = k.m.bin(k.b, Bin::Add, base_and, k32);
        let o36 = k.m.bin(k.b, Bin::Add, base_and, k36);
        let ra = k.raw_f32(ha, o32, 3);
        let rb = k.raw_f32(ha, o36, 3);
        for (agg, idx) in [(ra, 0), (ra, 1), (rb, 0), (rb, 1)] {
            let bi = k.extract_i32_from_f32(agg, idx);
            acc = k.m.bin(k.b, Bin::Add, acc, bi);
        }
        k.m.call(k.b, k.f_sink, vec![acc]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(ALL | RAW_FUSE);
        assert_eq!(
            raw_loads_in(&k.m, k.b),
            vec![
                ("dx.op.rawBufferLoad.i32".into(), 1, 4),
                ("dx.op.rawBufferLoad.f32".into(), 15, 4),
                ("dx.op.rawBufferLoad.f32".into(), 7, 4),
            ],
            "out-of-order disjoint Or chain -> mask=15 and overlapping 2+2 -> mask=7 (both align=4)"
        );
        k.m.write();
    }

    #[test]
    fn raw_fuse_blocks_writes_unbounded_residency_window_and_gating() {
        // 1. Intervening Effect::Writes (rawBufferStore and barrier) must flush the window.
        let mut k = raw_fuse_kit();
        let (ha, hb) = (k.h_a, k.h_b);
        let (k0, k4, k8, k12) = (k.m.i32(0), k.m.i32(4), k.m.i32(8), k.m.i32(12));
        let r0 = k.raw_f32(ha, k0, 1);
        let e0 = k.m.extract(k.b, r0, 0);
        // Intervening store:
        let m1 = k.m.i8(1);
        k.m.call(
            k.b,
            k.f_store_i32,
            vec![k.op_store, hb, k0, k.undef, k0, k.undef, k.undef, k.undef, m1, k.align4],
        );
        let r1 = k.raw_f32(ha, k4, 1);
        let e1 = k.m.extract(k.b, r1, 0);
        // Intervening barrier:
        let bar_mode = k.m.i32(8);
        k.m.call(k.b, k.f_barrier, vec![k.op_barrier, bar_mode]);
        let r2 = k.raw_f32(ha, k8, 1);
        let e2 = k.m.extract(k.b, r2, 0);
        let r3 = k.raw_f32(ha, k12, 1);
        let e3 = k.m.extract(k.b, r3, 0);
        for v in [e0, e1, e2, e3] {
            k.sink_f32(v);
        }
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(ALL | RAW_FUSE);
        // r0 stays alone (store after), r1 stays alone (barrier after), r2+r3 fuse (no write between)!
        assert_eq!(
            raw_loads_in(&k.m, k.b),
            vec![
                ("dx.op.rawBufferLoad.f32".into(), 1, 4),
                ("dx.op.rawBufferLoad.f32".into(), 1, 4),
                ("dx.op.rawBufferLoad.f32".into(), 3, 4),
            ],
            "Effect::Writes (store & barrier) must prevent cross-write fusion while allowing post-barrier fusion"
        );
        k.m.write();

        // 2. Unbounded dynamic base (potential u32 wrap) AND active UMin clamp must NOT fuse.
        let mut k = raw_fuse_kit();
        let (ha, hb) = (k.h_a, k.h_b);
        let c0 = k.m.i32(0);
        let r_u = k.raw_i32(hb, c0, 1);
        let dyn_base = k.m.extract(k.b, r_u, 0);
        let clamp = k.m.i32(0x7FFF_FFC0);
        let mut acc = k.m.i32(0);
        for d in [0u32, 4] {
            let off = if d == 0 {
                dyn_base
            } else {
                let kd = k.m.i32(d);
                k.m.bin(k.b, Bin::Add, dyn_base, kd)
            };
            let clamped = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, off, clamp]);
            let r = k.raw_f32(ha, clamped, 1);
            let bi = k.extract_i32_from_f32(r, 0);
            acc = k.m.bin(k.b, Bin::Add, acc, bi);
        }
        // Also `And(dyn_base, !3)` at +0/+4 (0xFFFF_FFFC wraps on +4!).
        let not3 = k.m.i32(!3);
        let k4 = k.m.i32(4);
        let aligned4 = k.m.bin(k.b, Bin::And, dyn_base, not3);
        let aligned4_p4 = k.m.bin(k.b, Bin::Add, aligned4, k4);
        let ra0 = k.raw_f32(ha, aligned4, 1);
        let ra1 = k.raw_f32(ha, aligned4_p4, 1);
        let ea0 = k.extract_i32_from_f32(ra0, 0);
        let ea1 = k.extract_i32_from_f32(ra1, 0);
        acc = k.m.bin(k.b, Bin::Add, acc, ea0);
        acc = k.m.bin(k.b, Bin::Add, acc, ea1);
        k.m.call(k.b, k.f_sink, vec![acc]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(ALL | RAW_FUSE);
        assert_eq!(
            raw_loads_in(&k.m, k.b).iter().filter(|l| l.0.ends_with(".f32")).count(),
            4,
            "unbounded dynamic bases and active UMin clamps must NOT fuse"
        );
        k.m.write();

        // 3. Load whose component 4 (residency status) is extracted must NOT fuse.
        let mut k = raw_fuse_kit();
        let ha = k.h_a;
        let (k0, k4) = (k.m.i32(0), k.m.i32(4));
        let r0 = k.raw_f32(ha, k0, 1);
        let r1 = k.raw_f32(ha, k4, 1);
        let d0 = k.extract_i32_from_f32(r0, 0);
        let status0 = k.m.extract(k.b, r0, 4);
        let d1 = k.extract_i32_from_f32(r1, 0);
        let s = k.m.bin(k.b, Bin::Add, d0, status0);
        let s = k.m.bin(k.b, Bin::Add, s, d1);
        k.m.call(k.b, k.f_sink, vec![s]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(ALL | RAW_FUSE);
        assert_eq!(
            raw_loads_in(&k.m, k.b),
            vec![
                ("dx.op.rawBufferLoad.f32".into(), 1, 4),
                ("dx.op.rawBufferLoad.f32".into(), 1, 4),
            ],
            "extractvalue(..., 4) residency check must inhibit fusion"
        );
        k.m.write();

        // 4. Exceeding bounded instruction window (> 64 insts) OR different handles must NOT fuse.
        let mut k = raw_fuse_kit();
        let (ha, hb) = (k.h_a, k.h_b);
        let (k0, k4, k16, k20) = (k.m.i32(0), k.m.i32(4), k.m.i32(16), k.m.i32(20));
        let r0 = k.raw_f32(ha, k0, 1);
        let mut chain = k.extract_i32_from_f32(r0, 0);
        // 70 live non-foldable ALU instructions between r0 and r1 (> RAW_FUSE_MAX_WINDOW = 64).
        for step in 1..=70u32 {
            let ks = k.m.i32(step);
            chain = k.m.bin(k.b, Bin::Xor, chain, ks);
        }
        let r1 = k.raw_f32(ha, k4, 1);
        let e1 = k.extract_i32_from_f32(r1, 0);
        // Different handles (h_a vs h_b) right next to each other:
        let r_ha = k.raw_f32(ha, k16, 1);
        let r_hb = k.raw_f32(hb, k20, 1);
        let ea = k.extract_i32_from_f32(r_ha, 0);
        let eb = k.extract_i32_from_f32(r_hb, 0);
        let out = k.m.bin(k.b, Bin::Add, chain, e1);
        let out = k.m.bin(k.b, Bin::Add, out, ea);
        let out = k.m.bin(k.b, Bin::Add, out, eb);
        k.m.call(k.b, k.f_sink, vec![out]);
        k.m.terminate(k.b, Term::Ret);
        k.m.optimise(ALL | RAW_FUSE);
        assert_eq!(
            raw_loads_in(&k.m, k.b).len(),
            4,
            "loads past window limit or on different handles must stay separate"
        );
        k.m.write();

        // 5. `optimise(0)` and `optimise(ALL)` (without RAW_FUSE) leave consecutive loads untouched.
        let build_four = || {
            let mut k = raw_fuse_kit();
            let ha = k.h_a;
            let mut sum = k.m.i32(0);
            for off in [0u32, 4, 8, 12] {
                let c = k.m.i32(off);
                let r = k.raw_f32(ha, c, 1);
                let bi = k.extract_i32_from_f32(r, 0);
                sum = k.m.bin(k.b, Bin::Add, sum, bi);
            }
            k.m.call(k.b, k.f_sink, vec![sum]);
            k.m.terminate(k.b, Term::Ret);
            k
        };
        let mut k_zero = build_four();
        let before = k_zero.m.write();
        k_zero.m.optimise(0);
        assert_eq!(k_zero.m.write(), before, "optimise(0) must have 0-byte delta");
        let mut k_all = build_four();
        k_all.m.optimise(ALL);
        assert_eq!(
            raw_loads_in(&k_all.m, k_all.b).len(),
            4,
            "optimise(ALL) without RAW_FUSE must NOT fuse rawBufferLoads"
        );
        // Single-flag RAW_FUSE and idempotency check:
        let mut k_only = build_four();
        k_only.m.optimise(RAW_FUSE);
        assert_eq!(
            raw_loads_in(&k_only.m, k_only.b),
            vec![("dx.op.rawBufferLoad.f32".into(), 15, 4)]
        );
        let b1 = k_only.m.write();
        k_only.m.optimise(RAW_FUSE);
        assert_eq!(k_only.m.write(), b1, "RAW_FUSE must be idempotent");
    }

    #[test]
    fn reduce_uniform_atomic_adds_unit() {
        // Helper: build a module with groupId, threadIdInGroup, cbufferLoadLegacy,
        // host-table SLOT_TABLES rawBufferLoad, createHandleFromHeap, annotateHandle,
        // and atomicBinOp.i32.
        struct AtomicKit {
            m: Module,
            i1t: Ty,
            i8t: Ty,
            i32t: Ty,
            f32t: Ty,
            handle_ty: Ty,
            f_gid: V,
            f_tid: V,
            f_bind: V,
            f_heap: V,
            f_ann: V,
            f_cbuf: V,
            f_raw: V,
            f_atom: V,
            f_rfl: V,
            f_sink: V,
            b0: usize,
            uav_uniform: V,
            title_srv: V,
            cbuf_handle: V,
        }

        fn make_kit() -> AtomicKit {
            let mut m = Module::default();
            let void = m.void();
            let i1t = m.int(1);
            let i8t = m.int(8);
            let i32t = m.int(32);
            let f32t = m.float();
            let i8p = m.ptr(i8t);
            let handle_ty = m.named_struct("dx.types.Handle", vec![i8p]);
            let bind_ty = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
            let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
            let cbuf_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);
            let res_ret = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);

            let main_ty = m.func_ty(void, vec![]);
            m.ptr(main_ty);
            m.function("main", main_ty, None, true);
            let b0 = m.new_block();

            let mut decl = |name: &str, ret: Ty, params: Vec<Ty>, attr: Attr| -> V {
                let fty = m.func_ty(ret, params);
                m.ptr(fty);
                m.function(name, fty, Some(attr), false)
            };
            let f_gid = decl("dx.op.groupId.i32", i32t, vec![i32t, i32t], Attr::ReadNone);
            let f_tid = decl("dx.op.threadIdInGroup.i32", i32t, vec![i32t, i32t], Attr::ReadNone);
            let f_bind = decl(
                "dx.op.createHandleFromBinding",
                handle_ty,
                vec![i32t, bind_ty, i32t, i1t],
                Attr::ReadNone,
            );
            let f_heap = decl(
                "dx.op.createHandleFromHeap",
                handle_ty,
                vec![i32t, i32t, i1t, i1t],
                Attr::ReadNone,
            );
            let f_ann = decl(
                "dx.op.annotateHandle",
                handle_ty,
                vec![i32t, handle_ty, props_ty],
                Attr::ReadNone,
            );
            let f_cbuf = decl(
                "dx.op.cbufferLoadLegacy.i32",
                cbuf_ret,
                vec![i32t, handle_ty, i32t],
                Attr::ReadOnly,
            );
            let f_raw = decl(
                "dx.op.rawBufferLoad.f32",
                res_ret,
                vec![i32t, handle_ty, i32t, i32t, i8t, i32t],
                Attr::ReadOnly,
            );
            let f_atom = decl(
                "dx.op.atomicBinOp.i32",
                i32t,
                vec![i32t, handle_ty, i32t, i32t, i32t, i32t, i32t],
                Attr::NoUnwind,
            );
            let f_rfl = decl(
                "dx.op.waveReadLaneFirst.i32",
                i32t,
                vec![i32t, i32t],
                Attr::NoUnwind,
            );
            let f_sink = decl("dx.op.rawBufferStore.i32", void, vec![i32t], Attr::NoUnwind);

            let (k217, k216, k218) = (m.i32(217), m.i32(216), m.i32(218));
            let (k0, k_false) = (m.i32(0), m.bool(false));

            // User-data CBV handle (b0, space0)
            let k2_i8 = m.i8(2);
            let k0_i8 = m.i8(0);
            let k13 = m.i32(13);
            let k32 = m.i32(32);
            let k11 = m.i32(11);
            let k4107 = m.i32(4107);
            let cb_bind = m.aggregate(bind_ty, &[k0, k0, k0, k2_i8]);
            let cb_raw = m.call(b0, f_bind, vec![k217, cb_bind, k0, k_false]);
            let cb_props = m.aggregate(props_ty, &[k13, k32]);
            let cbuf_handle = m.call(b0, f_ann, vec![k216, cb_raw, cb_props]);

            // Host SLOT_TABLES SRV handle (t252, space1, class 0) -> heap UAV handle
            let t_slot = m.i32(u32::from(SLOT_TABLES));
            let t_space = m.i32(ROOT_CBV_SPACE);
            let t_bind = m.aggregate(bind_ty, &[t_slot, t_slot, t_space, k0_i8]);
            let t_raw = m.call(b0, f_bind, vec![k217, t_bind, t_slot, k_false]);
            let srv_props = m.aggregate(props_ty, &[k11, k0]);
            let host_tbl = m.call(b0, f_ann, vec![k216, t_raw, srv_props]);

            // Title SRV handle (t0, space0, class 0) — NOT an immutable host table!
            let u_bind = m.aggregate(bind_ty, &[k0, k0, k0, k0_i8]);
            let u_raw = m.call(b0, f_bind, vec![k217, u_bind, k0, k_false]);
            let title_srv = m.call(b0, f_ann, vec![k216, u_raw, srv_props]);

            // Uniform heap UAV derived from host SLOT_TABLES rawBufferLoad
            let u_undef = m.undef(i32t);
            let k139 = m.i32(139);
            let k1_i8 = m.i8(1);
            let k4 = m.i32(4);
            let slot_res = m.call(b0, f_raw, vec![k139, host_tbl, k0, u_undef, k1_i8, k4]);
            let slot_f = m.extract(b0, slot_res, 0);
            let slot_i = m.cast(b0, Cast::Bitcast, slot_f, i32t);
            let uav_h = m.call(b0, f_heap, vec![k218, slot_i, k_false, k_false]);
            let uav_props = m.aggregate(props_ty, &[k4107, k0]);
            let uav_uniform = m.call(b0, f_ann, vec![k216, uav_h, uav_props]);

            AtomicKit {
                m,
                i1t,
                i8t,
                i32t,
                f32t,
                handle_ty,
                f_gid,
                f_tid,
                f_bind,
                f_heap,
                f_ann,
                f_cbuf,
                f_raw,
                f_atom,
                f_rfl,
                f_sink,
                b0,
                uav_uniform,
                title_srv,
                cbuf_handle,
            }
        }

        let count_calls = |m: &Module, name: &str| -> usize {
            let Some(&fid) = m.func_ids.get(name) else { return 0 };
            m.blocks
                .iter()
                .flat_map(|b| &b.body)
                .filter(|&&i| matches!(m.insts[i as usize].op, Op::Call(f, _) if f == fid))
                .count()
        };

        // 1. Positive: cb6adcc6da2613ff provenance `((gid + cbuf) << 5 + tid) >> 7 * 4` on [32,1,1]
        //    reduces the uniform atomic while leaving a lane-varying atomic untouched.
        {
            let mut k = make_kit();
            let (k94, k95, k59, k78, k0, k1, k4, k5, k7) = (
                k.m.i32(94), k.m.i32(95), k.m.i32(59), k.m.i32(78),
                k.m.i32(0), k.m.i32(1), k.m.i32(4), k.m.i32(5), k.m.i32(7),
            );
            let undef = k.m.undef(k.i32t);
            let gid = k.m.call(k.b0, k.f_gid, vec![k94, k0]);
            let tid = k.m.call(k.b0, k.f_tid, vec![k95, k0]);
            let cb = k.m.call(k.b0, k.f_cbuf, vec![k59, k.cbuf_handle, k1]);
            let cb_z = k.m.extract(k.b0, cb, 2);
            let g_off = k.m.bin(k.b0, Bin::Add, gid, cb_z);
            let g_shl = k.m.bin(k.b0, Bin::Shl, g_off, k5);
            let global_id = k.m.bin(k.b0, Bin::Add, g_shl, tid);
            let bucket = k.m.bin(k.b0, Bin::LShr, global_id, k7);
            let uniform_addr = k.m.bin(k.b0, Bin::Mul, bucket, k4);
            let k2 = k.m.i32(2);
            let varying_addr = k.m.bin(k.b0, Bin::Shl, tid, k2);
            // Site 1 (uniform): reduced.
            k.m.call(k.b0, k.f_atom, vec![k78, k.uav_uniform, k0, uniform_addr, undef, undef, tid]);
            // Site 2 (varying): untouched.
            k.m.call(k.b0, k.f_atom, vec![k78, k.uav_uniform, k0, varying_addr, undef, undef, k1]);
            k.m.terminate(k.b0, Term::Ret);

            assert!(k.m.reduce_uniform_atomic_adds([32, 1, 1]));
            assert_eq!(count_calls(&k.m, "dx.op.waveActiveOp.i32"), 1);
            assert_eq!(count_calls(&k.m, "dx.op.waveIsFirstLane"), 1);
            assert_eq!(count_calls(&k.m, "dx.op.atomicBinOp.i32"), 2);
            assert!(k.m.usage().wave_ops);
            k.m.write();
        }

        // 2. Positive: multiple uniform atomics in the same block + successor Phi + self-loop Phi fixup.
        {
            let mut k = make_kit();
            let (k94, k95, k78, k0, k1, k4) = (
                k.m.i32(94), k.m.i32(95), k.m.i32(78), k.m.i32(0), k.m.i32(1), k.m.i32(4),
            );
            let undef = k.m.undef(k.i32t);
            let gid = k.m.call(k.b0, k.f_gid, vec![k94, k0]);
            let tid = k.m.call(k.b0, k.f_tid, vec![k95, k0]);
            let loop_b = k.m.new_block();
            let exit_b = k.m.new_block();
            k.m.terminate(k.b0, Term::Br(loop_b));

            let p_loop = k.m.phi(loop_b, k.i32t);
            k.m.call(loop_b, k.f_atom, vec![k78, k.uav_uniform, k0, gid, undef, undef, tid]);
            k.m.call(loop_b, k.f_atom, vec![k78, k.uav_uniform, k0, k4, undef, undef, k1]);
            let next_i = k.m.bin(loop_b, Bin::Add, p_loop, k1);
            let cond = k.m.cmp(loop_b, pred::IULT, next_i, k4);
            k.m.terminate(loop_b, Term::CondBr(cond, loop_b, exit_b));
            k.m.set_phi(p_loop, vec![(k0, k.b0), (next_i, loop_b)]);

            let p_exit = k.m.phi(exit_b, k.i32t);
            k.m.set_phi(p_exit, vec![(next_i, loop_b)]);
            k.m.call(exit_b, k.f_sink, vec![p_exit]);
            k.m.terminate(exit_b, Term::Ret);

            assert!(k.m.reduce_uniform_atomic_adds([32, 1, 1]));
            assert_eq!(count_calls(&k.m, "dx.op.waveActiveOp.i32"), 2);
            assert_eq!(count_calls(&k.m, "dx.op.waveIsFirstLane"), 2);
            // Both p_loop (self-loop backedge) and p_exit must now name the tail continuation block,
            // NOT `loop_b`!
            let V::Inst(p_loop_id) = p_loop else { unreachable!() };
            let V::Inst(p_exit_id) = p_exit else { unreachable!() };
            let Op::Phi(ref loop_inc) = k.m.insts[p_loop_id as usize].op else { unreachable!() };
            let Op::Phi(ref exit_inc) = k.m.insts[p_exit_id as usize].op else { unreachable!() };
            assert_eq!(loop_inc[0].1, k.b0);
            assert_ne!(loop_inc[1].1, loop_b);
            assert_eq!(exit_inc[0].1, loop_inc[1].1);
            k.m.write();
        }

        // 3. Negative: return value used -> MUST NOT reduce.
        {
            let mut k = make_kit();
            let (k78, k0, k1) = (k.m.i32(78), k.m.i32(0), k.m.i32(1));
            let undef = k.m.undef(k.i32t);
            let old = k.m.call(k.b0, k.f_atom, vec![k78, k.uav_uniform, k0, k0, undef, undef, k1]);
            k.m.call(k.b0, k.f_sink, vec![old]);
            k.m.terminate(k.b0, Term::Ret);
            assert!(!k.m.reduce_uniform_atomic_adds([32, 1, 1]));
        }

        // 4. Negative: non-Add atomic opcodes (And=1, Or=2, Xor=3, IMin=4, IMax=5, UMin=6, UMax=7, Xchg=8) -> MUST NOT reduce.
        for op_code in 1..=8u32 {
            let mut k = make_kit();
            let (k78, kop, k0, k1) = (k.m.i32(78), k.m.i32(op_code), k.m.i32(0), k.m.i32(1));
            let undef = k.m.undef(k.i32t);
            k.m.call(k.b0, k.f_atom, vec![k78, k.uav_uniform, kop, k0, undef, undef, k1]);
            k.m.terminate(k.b0, Term::Ret);
            assert!(!k.m.reduce_uniform_atomic_adds([32, 1, 1]), "op {op_code} must not reduce");
        }

        // 5. Negative: carry-risk / insufficient shift on `add(shl(gid, 5), tid)`:
        //    - on [32,1,1] shifted right by only 4 (bit 4 of tid survives!) -> MUST NOT reduce.
        //    - on [64,1,1] shifted right by 5 (`tid` in 0..63 carries into bit 5!) -> MUST NOT reduce.
        for (threads, shift) in [([32, 1, 1], 4u32), ([64, 1, 1], 5u32)] {
            let mut k = make_kit();
            let (k94, k95, k78, k0, k1, k5, ksh) = (
                k.m.i32(94), k.m.i32(95), k.m.i32(78), k.m.i32(0), k.m.i32(1), k.m.i32(5), k.m.i32(shift),
            );
            let undef = k.m.undef(k.i32t);
            let gid = k.m.call(k.b0, k.f_gid, vec![k94, k0]);
            let tid = k.m.call(k.b0, k.f_tid, vec![k95, k0]);
            let g_shl = k.m.bin(k.b0, Bin::Shl, gid, k5);
            let sum = k.m.bin(k.b0, Bin::Add, g_shl, tid);
            let addr = k.m.bin(k.b0, Bin::LShr, sum, ksh);
            k.m.call(k.b0, k.f_atom, vec![k78, k.uav_uniform, k0, addr, undef, undef, k1]);
            k.m.terminate(k.b0, Term::Ret);
            assert!(!k.m.reduce_uniform_atomic_adds(threads), "threads={threads:?} shift={shift} must not reduce");
        }

        // 6. Positive vs Negative for `waveReadLaneFirst`: outside loop reduces; inside loop MUST NOT reduce.
        {
            let mut k = make_kit();
            let (k95, k118, k78, k0, k1) = (k.m.i32(95), k.m.i32(118), k.m.i32(78), k.m.i32(0), k.m.i32(1));
            let undef = k.m.undef(k.i32t);
            let tid = k.m.call(k.b0, k.f_tid, vec![k95, k0]);
            let rfl = k.m.call(k.b0, k.f_rfl, vec![k118, tid]);
            k.m.call(k.b0, k.f_atom, vec![k78, k.uav_uniform, k0, rfl, undef, undef, k1]);
            k.m.terminate(k.b0, Term::Ret);
            assert!(k.m.reduce_uniform_atomic_adds([32, 1, 1]));
        }
        {
            let mut k = make_kit();
            let (k95, k118, k78, k0, k1) = (k.m.i32(95), k.m.i32(118), k.m.i32(78), k.m.i32(0), k.m.i32(1));
            let undef = k.m.undef(k.i32t);
            let tid = k.m.call(k.b0, k.f_tid, vec![k95, k0]);
            let lp = k.m.new_block();
            let ex = k.m.new_block();
            k.m.terminate(k.b0, Term::Br(lp));
            let rfl = k.m.call(lp, k.f_rfl, vec![k118, tid]);
            k.m.call(lp, k.f_atom, vec![k78, k.uav_uniform, k0, rfl, undef, undef, k1]);
            let c = k.m.cmp(lp, pred::EQ, tid, k0);
            k.m.terminate(lp, Term::CondBr(c, lp, ex));
            k.m.terminate(ex, Term::Ret);
            assert!(!k.m.reduce_uniform_atomic_adds([32, 1, 1]), "waveReadLaneFirst in loop must not reduce");
        }

        // 7. Negative: rawBufferLoad on a title SRV (non-host-table) AND divergent Phi of constants MUST NOT reduce.
        {
            let mut k = make_kit();
            let (k139, k78, k0, k1, k4) = (k.m.i32(139), k.m.i32(78), k.m.i32(0), k.m.i32(1), k.m.i32(4));
            let undef = k.m.undef(k.i32t);
            let k1_i8 = k.m.i8(1);
            let r = k.m.call(k.b0, k.f_raw, vec![k139, k.title_srv, k0, undef, k1_i8, k4]);
            let f = k.m.extract(k.b0, r, 0);
            let addr = k.m.cast(k.b0, Cast::Bitcast, f, k.i32t);
            k.m.call(k.b0, k.f_atom, vec![k78, k.uav_uniform, k0, addr, undef, undef, k1]);
            k.m.terminate(k.b0, Term::Ret);
            assert!(!k.m.reduce_uniform_atomic_adds([32, 1, 1]), "title SRV load must not be assumed uniform");
        }
        {
            let mut k = make_kit();
            let (k95, k78, k0, k1, k4) = (k.m.i32(95), k.m.i32(78), k.m.i32(0), k.m.i32(1), k.m.i32(4));
            let undef = k.m.undef(k.i32t);
            let tid = k.m.call(k.b0, k.f_tid, vec![k95, k0]);
            let c = k.m.cmp(k.b0, pred::IULT, tid, k4);
            let b_t = k.m.new_block();
            let b_f = k.m.new_block();
            let b_m = k.m.new_block();
            k.m.terminate(k.b0, Term::CondBr(c, b_t, b_f));
            k.m.terminate(b_t, Term::Br(b_m));
            k.m.terminate(b_f, Term::Br(b_m));
            let p = k.m.phi(b_m, k.i32t);
            k.m.set_phi(p, vec![(k0, b_t), (k4, b_f)]);
            k.m.call(b_m, k.f_atom, vec![k78, k.uav_uniform, k0, p, undef, undef, k1]);
            k.m.terminate(b_m, Term::Ret);
            assert!(!k.m.reduce_uniform_atomic_adds([32, 1, 1]), "phi from divergent branch must not reduce");
        }

        // Silence unused field warnings on test kit.
        let _ = (make_kit().i1t, make_kit().i8t, make_kit().f32t, make_kit().handle_ty, make_kit().f_bind, make_kit().f_heap, make_kit().f_ann);
    }

    #[test]
    fn legacy_mul_clean_bit_and_gating() {
        use crate::emit::INTEL_LEGACY_MUL_CONST;
        assert_eq!((MODULE | ALL) & LEGACY_MUL_CLEAN, 0);

        let build = || {
            let mut s = Shader::new(false);
            let b = s.entry;
            let zero_i = s.m.i32(0);
            let tid = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[zero_i]);
            let a = s.m.cast(b, Cast::SiToFp, tid, s.t.f32);
            let b_val = s.m.cast(b, Cast::UiToFp, tid, s.t.f32);
            let z = s.m.f32(0);
            let mul = s.m.bin(b, Bin::Mul, a, b_val);
            let az = s.m.cmp(b, pred::OEQ, a, z);
            let bz = s.m.cmp(b, pred::OEQ, b_val, z);
            let any_z = s.m.bin(b, Bin::Or, az, bz);
            let sel = s.m.select(b, any_z, z, mul);
            let sat = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 7, &[sel]);
            let bits = s.m.cast(b, Cast::Bitcast, sat, s.t.i32);
            let uav = s.root_uav_handle(0);
            let undef = s.m.undef(s.t.i32);
            let one = s.m.i8(1);
            let four = s.m.i32(4);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, zero_i, undef, bits, undef, undef, undef, one, four]);
            s.m.terminate(b, Term::Ret);
            s
        };

        // MODULE and ALL must NOT run LEGACY_MUL_CLEAN.
        let mut s_mod = build();
        s_mod.m.optimise(MODULE);
        let selects_mod = s_mod.m.blocks[s_mod.entry]
            .body
            .iter()
            .filter(|&&i| matches!(s_mod.m.insts[i as usize].op, Op::Select(..)))
            .count();
        assert_eq!(selects_mod, 1);

        let mut s_all = build();
        s_all.m.optimise(ALL);
        let selects_all = s_all.m.blocks[s_all.entry]
            .body
            .iter()
            .filter(|&&i| matches!(s_all.m.insts[i as usize].op, Op::Select(..)))
            .count();
        assert_eq!(selects_all, 1);

        // Shader::finish enables LEGACY_MUL_CLEAN iff INTEL_LEGACY_MUL_CONST is set.
        let dxil = |forms| {
            let prev = crate::emit::lower::TEST_INTEL_FORMS.replace(Some(forms));
            let bytes = build().finish();
            crate::emit::lower::TEST_INTEL_FORMS.set(prev);
            bytes
        };
        let off = dxil(0);
        let on = dxil(INTEL_LEGACY_MUL_CONST);
        assert_ne!(off, on);
    }

    #[test]
    fn legacy_mul_clean_rewrite_a_saturate_and_non_sat_preservation() {
        let count_selects = |m: &Module, b: usize| {
            m.blocks[b]
                .body
                .iter()
                .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
                .count()
        };
        let count_fcmps = |m: &Module, b: usize| {
            m.blocks[b]
                .body
                .iter()
                .filter(|&&i| matches!(m.insts[i as usize].op, Op::Cmp(pred::OEQ | pred::UNE, ..)))
                .count()
        };

        // 1. Dynamic x dynamic under Saturate folds -> Select + FCmps swept by DEAD.
        for swapped_or in [false, true] {
            let mut s = Shader::new(false);
            let b = s.entry;
            let k0 = s.m.i32(0);
            let k1 = s.m.i32(1);
            let tid0 = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[k0]);
            let tid1 = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[k1]);
            let a = s.m.cast(b, Cast::SiToFp, tid0, s.t.f32);
            let bv = s.m.cast(b, Cast::SiToFp, tid1, s.t.f32);
            let z = s.m.f32(0);
            let mul = s.m.bin(b, Bin::Mul, a, bv);
            let az = s.m.cmp(b, pred::OEQ, a, z);
            let bz = s.m.cmp(b, pred::OEQ, bv, z);
            let cond = if swapped_or {
                s.m.bin(b, Bin::Or, bz, az)
            } else {
                s.m.bin(b, Bin::Or, az, bz)
            };
            let sel = s.m.select(b, cond, z, mul);
            let sat = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 7, &[sel]);
            let bits = s.m.cast(b, Cast::Bitcast, sat, s.t.i32);
            let uav = s.root_uav_handle(0);
            let undef = s.m.undef(s.t.i32);
            let one = s.m.i8(1);
            let four = s.m.i32(4);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, k0, undef, bits, undef, undef, undef, one, four]);
            s.m.terminate(b, Term::Ret);
            s.m.optimise(MODULE | LEGACY_MUL_CLEAN);
            assert_eq!(count_selects(&s.m, b), 0);
            assert_eq!(count_fcmps(&s.m, b), 0);
            assert_eq!(s.m.dx_args(sat, "dx.op.unary.f32", 7), Some(&[mul][..]));
            s.m.write();
        }

        // 2. Const x dynamic under Saturate folds -> Select + FCmp swept.
        {
            let mut s = Shader::new(false);
            let b = s.entry;
            let k0 = s.m.i32(0);
            let tid = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[k0]);
            let x = s.m.cast(b, Cast::SiToFp, tid, s.t.f32);
            let k = s.m.f32((-3.5f32).to_bits());
            let z = s.m.f32(0);
            let mul = s.m.bin(b, Bin::Mul, k, x);
            let xz = s.m.cmp(b, pred::OEQ, x, z);
            let sel = s.m.select(b, xz, z, mul);
            let sat = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 7, &[sel]);
            let bits = s.m.cast(b, Cast::Bitcast, sat, s.t.i32);
            let uav = s.root_uav_handle(0);
            let undef = s.m.undef(s.t.i32);
            let one = s.m.i8(1);
            let four = s.m.i32(4);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, k0, undef, bits, undef, undef, undef, one, four]);
            s.m.terminate(b, Term::Ret);
            s.m.optimise(MODULE | LEGACY_MUL_CLEAN);
            assert_eq!(count_selects(&s.m, b), 0);
            assert_eq!(count_fcmps(&s.m, b), 0);
            s.m.write();
        }

        // 3. Non-saturated dynamic x dynamic legacy_mul MUST NEVER be dropped, even feeding FAbs/FCmp.
        {
            let mut s = Shader::new(false);
            let b = s.entry;
            let k0 = s.m.i32(0);
            let k1 = s.m.i32(1);
            let tid0 = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[k0]);
            let tid1 = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[k1]);
            let a = s.m.cast(b, Cast::SiToFp, tid0, s.t.f32);
            let bv = s.m.cast(b, Cast::SiToFp, tid1, s.t.f32);
            let z = s.m.f32(0);
            let mul = s.m.bin(b, Bin::Mul, a, bv);
            let az = s.m.cmp(b, pred::OEQ, a, z);
            let bz = s.m.cmp(b, pred::OEQ, bv, z);
            let cond = s.m.bin(b, Bin::Or, az, bz);
            let sel = s.m.select(b, cond, z, mul);
            let abs = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 6, &[sel]);
            let bits = s.m.cast(b, Cast::Bitcast, abs, s.t.i32);
            let uav = s.root_uav_handle(0);
            let undef = s.m.undef(s.t.i32);
            let one = s.m.i8(1);
            let four = s.m.i32(4);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, k0, undef, bits, undef, undef, undef, one, four]);
            s.m.terminate(b, Term::Ret);
            s.m.optimise(MODULE | LEGACY_MUL_CLEAN);
            assert_eq!(count_selects(&s.m, b), 1);
            assert_eq!(count_fcmps(&s.m, b), 2);
            s.m.write();
        }
    }

    #[test]
    fn legacy_mul_clean_rewrite_b_sign_zero_obs_tier1() {
        let count_selects = |m: &Module, b: usize| {
            m.blocks[b]
                .body
                .iter()
                .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
                .count()
        };

        enum Sink {
            FCmp,
            FAbs,
            Saturate,
            FpToSi,
            Bitcast,
            FDivDenom,
            FpTrunc,
            Rcp,
            Rsqrt,
            Log,
            MemStore,
            IndirectBitcast,
        }

        enum Src {
            Raw,
            FAbs,
            Sqrt,
        }

        let run_case = |k_bits: u32, src: Src, sink: Sink| -> usize {
            let mut s = Shader::new(false);
            let b = s.entry;
            let k0 = s.m.i32(0);
            let tid = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[k0]);
            let raw_x = s.m.cast(b, Cast::SiToFp, tid, s.t.f32);
            let x = match src {
                Src::Raw => raw_x,
                Src::FAbs => s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 6, &[raw_x]),
                Src::Sqrt => s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 24, &[raw_x]),
            };
            let k = s.m.f32(k_bits);
            let z = s.m.f32(0);
            let mul = s.m.bin(b, Bin::Mul, k, x);
            let xz = s.m.cmp(b, pred::OEQ, x, z);
            let sel = s.m.select(b, xz, z, mul);

            let uav = s.root_uav_handle(0);
            let undef = s.m.undef(s.t.i32);
            let one = s.m.i8(1);
            let four = s.m.i32(4);
            let store_i32 = |s: &mut Shader, val: V| {
                s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, k0, undef, val, undef, undef, undef, one, four]);
            };

            match sink {
                Sink::FCmp => {
                    let one_f = s.m.f32(1.0f32.to_bits());
                    let sum = s.m.bin(b, Bin::Add, sel, one_f);
                    let mad = s.op(b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[sum, one_f, z]);
                    let mx = s.op(b, "binary.f32", Attr::ReadNone, s.t.f32, 35, &[mad, z]);
                    let gt = s.m.cmp(b, pred::OGT, mx, z);
                    let zext = s.m.cast(b, Cast::ZExt, gt, s.t.i32);
                    store_i32(&mut s, zext);
                }
                Sink::FAbs => {
                    let abs = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 6, &[sel]);
                    let bits = s.m.cast(b, Cast::Bitcast, abs, s.t.i32);
                    store_i32(&mut s, bits);
                }
                Sink::Saturate => {
                    let sat = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 7, &[sel]);
                    let bits = s.m.cast(b, Cast::Bitcast, sat, s.t.i32);
                    store_i32(&mut s, bits);
                }
                Sink::FpToSi => {
                    let iv = s.m.cast(b, Cast::FpToSi, sel, s.t.i32);
                    store_i32(&mut s, iv);
                }
                Sink::Bitcast => {
                    let bits = s.m.cast(b, Cast::Bitcast, sel, s.t.i32);
                    store_i32(&mut s, bits);
                }
                Sink::FDivDenom => {
                    let one_f = s.m.f32(1.0f32.to_bits());
                    let q = s.m.bin(b, Bin::SDiv, one_f, sel);
                    let gt = s.m.cmp(b, pred::OGT, q, z);
                    let zext = s.m.cast(b, Cast::ZExt, gt, s.t.i32);
                    store_i32(&mut s, zext);
                }
                Sink::FpTrunc => {
                    let f16_ty = s.m.half();
                    let h = s.m.cast(b, Cast::FpTrunc, sel, f16_ty);
                    let i16_ty = s.m.int(16);
                    let hb = s.m.cast(b, Cast::Bitcast, h, i16_ty);
                    let zext = s.m.cast(b, Cast::ZExt, hb, s.t.i32);
                    store_i32(&mut s, zext);
                }
                Sink::Rcp => {
                    let r = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 22, &[sel]);
                    let gt = s.m.cmp(b, pred::OGT, r, z);
                    let zext = s.m.cast(b, Cast::ZExt, gt, s.t.i32);
                    store_i32(&mut s, zext);
                }
                Sink::Rsqrt => {
                    let r = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 25, &[sel]);
                    let gt = s.m.cmp(b, pred::OGT, r, z);
                    let zext = s.m.cast(b, Cast::ZExt, gt, s.t.i32);
                    store_i32(&mut s, zext);
                }
                Sink::Log => {
                    let r = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 23, &[sel]);
                    let gt = s.m.cmp(b, pred::OGT, r, z);
                    let zext = s.m.cast(b, Cast::ZExt, gt, s.t.i32);
                    store_i32(&mut s, zext);
                }
                Sink::MemStore => {
                    let arr = s.m.array(4, s.t.f32);
                    let g = s.m.global("g_f32", arr, 3);
                    let ptr = s.m.element(b, g, k0);
                    s.m.store(b, ptr, sel);
                }
                Sink::IndirectBitcast => {
                    let one_f = s.m.f32(1.0f32.to_bits());
                    let sum = s.m.bin(b, Bin::Add, sel, one_f);
                    let mn = s.op(b, "binary.f32", Attr::ReadNone, s.t.f32, 36, &[sum, one_f]);
                    let bits = s.m.cast(b, Cast::Bitcast, mn, s.t.i32);
                    store_i32(&mut s, bits);
                }
            }
            s.m.terminate(b, Term::Ret);
            s.m.optimise(MODULE | LEGACY_MUL_CLEAN);
            let n = count_selects(&s.m, b);
            s.m.write();
            n
        };

        let neg_k = (-2.5f32).to_bits();
        let pos_k = (2.5f32).to_bits();
        let subnorm_k = 1u32; // smallest positive subnormal

        // Unobservable zero-sign sinks fold for any normal constant.
        assert_eq!(run_case(neg_k, Src::Raw, Sink::FCmp), 0);
        assert_eq!(run_case(neg_k, Src::Raw, Sink::FAbs), 0);
        assert_eq!(run_case(neg_k, Src::Raw, Sink::Saturate), 0);
        assert_eq!(run_case(neg_k, Src::Raw, Sink::FpToSi), 0);

        // Positive normal constant + known_nonneg_pos_zero (FAbs) folds even into Bitcast/MemStore.
        assert_eq!(run_case(pos_k, Src::FAbs, Sink::Bitcast), 0);
        assert_eq!(run_case(pos_k, Src::FAbs, Sink::MemStore), 0);
        // IEEE 754 sqrt(-0.0) == -0.0: k * sqrt(x) under SignZeroObs MUST keep its scrubber.
        assert_eq!(run_case(pos_k, Src::Sqrt, Sink::Bitcast), 1);
        assert_eq!(run_case(pos_k, Src::Sqrt, Sink::MemStore), 1);
        // Negative normal constant + FAbs feeding Bitcast MUST stay preserved (-0.0 vs +0.0).
        assert_eq!(run_case(neg_k, Src::FAbs, Sink::Bitcast), 1);
        // Subnormal constant MUST stay preserved even into FCmp.
        assert_eq!(run_case(subnorm_k, Src::Raw, Sink::FCmp), 1);

        // Tier-1 strict preservation on all zero-sign-observing sinks.
        assert_eq!(run_case(pos_k, Src::Raw, Sink::Bitcast), 1);
        assert_eq!(run_case(pos_k, Src::Raw, Sink::FDivDenom), 1);
        assert_eq!(run_case(pos_k, Src::Raw, Sink::FpTrunc), 1);
        assert_eq!(run_case(pos_k, Src::Raw, Sink::Rcp), 1);
        assert_eq!(run_case(pos_k, Src::Raw, Sink::Rsqrt), 1);
        assert_eq!(run_case(pos_k, Src::Raw, Sink::Log), 1);
        assert_eq!(run_case(pos_k, Src::Raw, Sink::MemStore), 1);
        assert_eq!(run_case(pos_k, Src::Raw, Sink::IndirectBitcast), 1);
    }
}
