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

mod amd_branches;
mod bounded_loops;
mod even_meetings;
mod guarded_facts;
mod values;

use amd_branches::AmdBranches;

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
/// Intel-gated post-`fuse_raw_loads()` folding of nested `UMin(UMin(x, a), b)` and
/// proven-bounded `UMin(x, limit)` (`known_u32_max(x, 8) <= limit`). Runs strictly after
/// `fuse_raw_loads()` so `raw_bias_max()`'s `capped_at()` matches stay intact, and stays
/// outside [`MODULE`] and [`ALL`] so non-Intel hosts have 0-byte DXIL and cache-key delta.
pub const UMIN_FOLD: u32 = 1 << 16;
/// Intel-gated clean `FENCES` (`ASTRA_V09_PHASE2_SHADER_GATE.md` §4b):
/// downgrades `dx.op.barrier(11)` to `9` when no reachable UAV access precedes
/// any UAV fence and no UAV atomic exists in the module. Excluded from
/// [`MODULE`] and [`ALL`] so NVIDIA/AMD/Wine have 0-byte DXIL delta.
pub const IDLE_FENCES: u32 = 1 << 17;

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
    number: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
}

impl Tree {
    fn common(&self, mut a: usize, mut b: usize) -> usize {
        while a != b {
            while self.number[a] > self.number[b] {
                a = self.idom[a];
            }
            while self.number[b] > self.number[a] {
                b = self.idom[b];
            }
        }
        a
    }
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

/// Integer binary operation on `bits`-bit unsigned values; `None` for
/// undefined shifts (`>= bits`), division/remainder by zero, or non-integer ops.
pub(super) fn int_bin(op: Bin, bits: u32, a: u64, b: u64) -> Option<u64> {
    let all = mask(bits);
    let (x, y) = (a & all, b & all);
    let amount = u32::try_from(y).ok().filter(|&s| s < bits);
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
    Some(r & all)
}

/// Integer comparison on `bits`-bit unsigned values.
pub(super) fn int_cmp(p: u8, bits: u32, a: u64, b: u64) -> bool {
    let all = mask(bits);
    let (x, y) = (a & all, b & all);
    match p {
        pred::EQ => x == y,
        pred::NE => x != y,
        pred::IUGT => x > y,
        pred::IUGE => x >= y,
        pred::IULT => x < y,
        pred::IULE => x <= y,
        pred::SGT => signed(bits, x) > signed(bits, y),
        pred::SGE => signed(bits, x) >= signed(bits, y),
        pred::SLT => signed(bits, x) < signed(bits, y),
        pred::SLE => signed(bits, x) <= signed(bits, y),
        _ => false,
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
pub(super) fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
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

/// Visits every value `op` reads.
fn visit_operands(op: &Op, mut f: impl FnMut(V)) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            f(*a);
            f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            f(*a);
            f(*b);
            f(*c);
        }
        Op::Call(_, args) => args.iter().for_each(|&a| f(a)),
        Op::Phi(inc) => inc.iter().for_each(|&(v, _)| f(v)),
        Op::Gep(_, p, idx) => {
            f(*p);
            idx.iter().for_each(|&i| f(i));
        }
    }
}

/// Whether block `a` dominates block `b` under immediate dominators `idom`.
pub(super) fn dominates(idom: &[usize], a: usize, mut b: usize) -> bool {
    if idom.get(b).copied().unwrap_or(usize::MAX) == usize::MAX {
        return false;
    }
    while b != a {
        let next = idom[b];
        if next == b || next == usize::MAX {
            return false;
        }
        b = next;
    }
    true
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
    /// If `v` is a genuine boolean negation `xor i1 x, true`, returns `Some(x)`.
    pub(super) fn bool_not(&self, v: V) -> Option<V> {
        let Op::Bin(Bin::Xor, a, b) = *self.defining_op(v)? else {
            return None;
        };
        if self.int_k(b) == Some((1, 1)) {
            Some(a)
        } else if self.int_k(a) == Some((1, 1)) {
            Some(b)
        } else {
            None
        }
    }

    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        let branches = AmdBranches::for_shader(
            crate::emit::host_amd_windows(),
            crate::emit::lower::host_is_intel(),
            crate::emit::by_hash::current_hash(),
        );
        self.optimise_with_branches(passes, branches);
    }

    fn optimise_with_branches(&mut self, passes: u32, branches: AmdBranches) {
        self.optimise_inner(passes, branches, None);
    }

    #[cfg(test)]
    fn optimise_with_limits(&mut self, passes: u32, limits: HeapLimits) {
        let branches = AmdBranches::for_shader(
            crate::emit::host_amd_windows(),
            crate::emit::lower::host_is_intel(),
            crate::emit::by_hash::current_hash(),
        );
        self.optimise_inner(passes, branches, Some(limits));
    }

    fn optimise_inner(
        &mut self,
        passes: u32,
        branches: AmdBranches,
        override_limits: Option<HeapLimits>,
    ) {
        let effects = (passes & (FOLD | REUSE | FACTS | LOADS | FIXED | DEAD | RAW_FUSE) != 0)
            .then(|| self.effects());
        let mut dead_clean = false;
        let mut ped_search = branches == AmdBranches::Skinning && passes & FACTS != 0;
        if passes & (FOLD | REUSE | FACTS | LOADS | FIXED) != 0 {
            let effects = effects.as_deref().expect("effects computed");
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            for _ in 0..4 {
                let mut changed = false;
                if passes & FOLD != 0 && self.fold_known_zero_xe2(effects, passes & DEAD != 0) {
                    changed = true;
                    dead_clean = false;
                }
                changed |= self.merge(passes, effects);
                if ped_search && self.fold_ped_search() {
                    ped_search = false;
                    changed = true;
                    dead_clean = false;
                }
                let mut reached = None;
                if passes & FOLD != 0 {
                    changed |= self.retype_float_phis();
                    changed |= self.simplify_guarded_uses();
                    changed |= self.fold_few_values();
                    let pruned = self.prune();
                    changed |= pruned;
                    if branches == AmdBranches::Plain {
                        changed |= self.branch_on_plain_conditions();
                    }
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
            if passes & DEAD != 0 {
                if !dead_clean {
                    self.drop_dead_insts(effects);
                    dead_clean = true;
                }
                if self.shrink_raw_buffer_loads() {
                    dead_clean = false;
                }
            }
            let limits = (passes & BOUNDED_BIAS != 0).then(|| {
                override_limits.unwrap_or_else(|| HeapLimits {
                    title: crate::emit::view_title_limit(),
                    heap: crate::emit::view_heap_limit(),
                })
            });
            let allow_xe2_dyn_pair = passes & FOLD != 0
                && passes & DEAD != 0
                && crate::emit::lower::intel_xe2_idiom_gate();
            if self.fuse_raw_loads(effects, limits, allow_xe2_dyn_pair) {
                dead_clean = false;
            }
        }
        if passes & UMIN_FOLD != 0 && self.fold_bounded_umins() {
            dead_clean = false;
        }
        if passes & (FOLD | RAW_FUSE | DEAD) == (FOLD | RAW_FUSE | DEAD)
            && self.fold_residual_carry_umax()
        {
            dead_clean = false;
        }
        if passes & LEGACY_MUL_CLEAN != 0 && self.clean_legacy_mul() {
            dead_clean = false;
        }
        if passes & (FOLD | DEAD) == (FOLD | DEAD)
            && !self.blocks.is_empty()
            && !crate::emit::loop_report()
            && self.strip_bounded_loop_guards()
        {
            let _ = self.prune();
            let _ = self.simplify_cfg(None);
            dead_clean = false;
        }
        if branches == AmdBranches::Plain && passes & FOLD != 0 && self.branch_on_plain_conditions() {
            dead_clean = false;
        }
        if passes & DEAD != 0 {
            if !dead_clean {
                let effects = self.effects();
                self.drop_dead_insts(&effects);
            }
            if self.shrink_raw_buffer_loads() {
                let effects = self.effects();
                self.drop_dead_insts(&effects);
            }
            if passes & IDLE_FENCES != 0 {
                self.clean_idle_fences();
            }
            self.drop_unused_functions();
            self.drop_unused_tables();
        } else if passes & IDLE_FENCES != 0 {
            self.clean_idle_fences();
        }
    }

    /// Rewrites all instruction, phi, and terminator operands through `repl`.
    pub(super) fn rewrite_values(&mut self, repl: &[Option<V>]) {
        for blk in &self.blocks {
            for &id in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut self.insts[id as usize].op, |v| resolve(repl, v));
            }
        }
        for blk in &mut self.blocks {
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(repl, c), t, f));
            }
        }
    }

    /// The mode of a `dx.op.barrier` call; a non-constant mode returns `u32::MAX`.
    pub(super) fn barrier_mode(&self, id: u32, barrier: u32) -> Option<u32> {
        match &self.insts[id as usize].op {
            Op::Call(f, args) if *f == barrier => Some(
                args.get(1)
                    .and_then(|&mode| self.int_k(mode))
                    .map_or(u32::MAX, |(_, mode)| mode as u32),
            ),
            _ => None,
        }
    }

    /// Clean `FENCES` (`ASTRA_V09_PHASE2_SHADER_GATE.md` §4b): downgrades
    /// `dx.op.barrier(11)` (`Sync | UavGlobal | Tgsm`) to `9` (`Sync | Tgsm`)
    /// ONLY when no reachable UAV access precedes ANY reachable UAV fence on
    /// any entry or back-edge path. Unknown barrier modes, ambiguous handles,
    /// `rayQuery_Proceed`, atomics, or any UAV read/write before a UAV fence
    /// conservatively abort. Modes `2, 8, 9, 13` are never modified.
    pub(super) fn clean_idle_fences(&mut self) -> bool {
        let Some(&barrier) = self.func_ids.get("dx.op.barrier") else {
            return false;
        };
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        // Forward dataflow: None (unreachable) < Some(false) (clean) < Some(true) (may touch UAV).
        let mut entry: Vec<Option<bool>> = vec![None; self.blocks.len()];
        entry[0] = Some(false);
        let mut work = vec![0usize];
        while let Some(b) = work.pop() {
            let mut touched = entry[b].expect("queued block is reachable");
            for &i in &self.blocks[b].body {
                if !self.is_barrier_call(i, barrier) {
                    touched |= self.may_touch_uav(&effects, i);
                }
            }
            let out = Some(touched);
            for &s in successors(self.blocks[b].term).iter() {
                if entry[s] < out {
                    entry[s] = out;
                    work.push(s);
                }
            }
        }
        let mut idle = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            let Some(mut touched) = entry[b] else {
                continue;
            };
            for &i in &blk.body {
                if !self.is_barrier_call(i, barrier) {
                    if self.is_uav_atomic_call(i) {
                        return false;
                    }
                    touched |= self.may_touch_uav(&effects, i);
                    continue;
                }
                // Bits 1 (2: device UAV) and 2 (4: group UAV).
                match self.barrier_mode(i, barrier) {
                    Some(mode) if mode != u32::MAX && mode & 6 == 0 => {}
                    Some(mode) if mode != u32::MAX && !touched => {
                        if mode == 11 {
                            idle.push(i);
                        }
                    }
                    _ => return false,
                }
            }
        }
        if idle.is_empty() {
            return false;
        }
        let mode9 = self.i32(9);
        for i in idle {
            if let Op::Call(_, args) = &mut self.insts[i as usize].op {
                args[1] = mode9;
            }
        }
        true
    }

    fn is_barrier_call(&self, i: u32, barrier: u32) -> bool {
        matches!(&self.insts[i as usize].op, Op::Call(f, _) if *f == barrier)
    }

    fn is_uav_atomic_call(&self, i: u32) -> bool {
        matches!(
            &self.insts[i as usize].op,
            Op::Call(f, _) if self.funcs[*f as usize].name.contains("atomic")
        )
    }

    /// Conservative UAV touch check: any `Effect::Writes` call (including
    /// stores, atomics, `rayQuery_Proceed`, unknown calls) returns `true`;
    /// `Effect::Reads` returns `true` unless the view handle is directly an
    /// `annotateHandle` with UAV bit `0x1000` clear.
    fn may_touch_uav(&self, effects: &[Effect], i: u32) -> bool {
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        let name = self.funcs[*f as usize].name.as_str();
        if name == "dx.op.barrier" || name.starts_with("dx.op.createHandle") {
            return false;
        }
        match effects[*f as usize] {
            Effect::Pure | Effect::Lanes => false,
            Effect::Reads => !args.get(1).is_some_and(|&view| self.is_known_readonly_view(view)),
            Effect::Writes => true,
        }
    }

    fn is_known_readonly_view(&self, view: V) -> bool {
        let V::Inst(id) = view else { return false };
        let Op::Call(f, args) = &self.insts[id as usize].op else {
            return false;
        };
        if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
            return false;
        }
        let Some(&V::Const(props)) = args.get(2) else {
            return false;
        };
        let Const::Aggregate(words) = &self.consts[props as usize].1 else {
            return false;
        };
        words
            .first()
            .and_then(|&w| self.int_k(V::Const(w)))
            .is_some_and(|(bits, k)| bits == 32 && k & 0x1000 == 0)
    }

    #[cfg(test)]
    fn finish_control_flow(&mut self, passes: u32, branches: AmdBranches) {
        if branches == AmdBranches::Plain && passes & FOLD != 0 {
            self.branch_on_plain_conditions();
        }
        if passes & DEAD != 0 {
            let effects = self.effects();
            self.drop_dead_insts(&effects);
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
            number,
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

    /// Conservative check for immediately undefined or poison integer operands
    /// (`Const::Undef`, out-of-range constant shift, or division/remainder by zero).
    fn is_undef_or_poison_int(&self, v: V) -> bool {
        if self.is_undef(v) {
            return true;
        }
        let V::Inst(id) = v else {
            return false;
        };
        let inst = &self.insts[id as usize];
        let Some(bits) = self.int_bits(inst.ty) else {
            return false;
        };
        match inst.op {
            Op::Bin(Bin::Shl | Bin::LShr | Bin::AShr, _, sh) => {
                self.int_k(sh).is_some_and(|(_, k)| k >= u64::from(bits))
            }
            Op::Bin(Bin::UDiv | Bin::SDiv | Bin::URem, _, d) => {
                self.int_k(d).is_some_and(|(_, k)| k == 0)
            }
            _ => false,
        }
    }

    /// Matches `Shl(v, 16)` on 32-bit integers, returning `v` when defined.
    fn match_shl16(&self, v: V) -> Option<V> {
        let V::Inst(id) = v else { return None };
        let inst = &self.insts[id as usize];
        if self.int_bits(inst.ty) != Some(32) {
            return None;
        }
        let Op::Bin(Bin::Shl, x, sh) = inst.op else {
            return None;
        };
        (self.int_k(sh) == Some((32, 16)) && !self.is_undef_or_poison_int(x)).then_some(x)
    }

    /// One exact peeling step for `Trunc i32 -> i16` on defined packed-16 operands:
    /// - `And(a, k)` / `And(k, a)` with `(k & 0xFFFF) == 0xFFFF` -> `a`
    /// - `Or(a, Shl(b, 16))` / `Or(Shl(b, 16), a)` -> `a`
    /// - `LShr(Shl(b, 16), 16)` -> `b`
    /// - `LShr(Or(a, Shl(b, 16)), 16)` / `LShr(Or(Shl(b, 16), a), 16)` -> `b`
    ///   ONLY when `known_u32_max(a, 4)` proves `a <= 0xFFFF` (high 16 bits zero).
    fn peel_trunc_i16(&self, x: V) -> Option<V> {
        let V::Inst(id) = x else { return None };
        let inst = &self.insts[id as usize];
        if self.int_bits(inst.ty) != Some(32) {
            return None;
        }
        match inst.op {
            Op::Bin(Bin::And, a, b) => {
                if self
                    .int_k(b)
                    .is_some_and(|(w, k)| w == 32 && (k & 0xFFFF) == 0xFFFF)
                    && !self.is_undef_or_poison_int(a)
                {
                    return Some(a);
                }
                if self
                    .int_k(a)
                    .is_some_and(|(w, k)| w == 32 && (k & 0xFFFF) == 0xFFFF)
                    && !self.is_undef_or_poison_int(b)
                {
                    return Some(b);
                }
                None
            }
            Op::Bin(Bin::Or, a, b) => {
                if self.match_shl16(b).is_some() && !self.is_undef_or_poison_int(a) {
                    return Some(a);
                }
                if self.match_shl16(a).is_some() && !self.is_undef_or_poison_int(b) {
                    return Some(b);
                }
                None
            }
            Op::Bin(Bin::LShr, inner, sh) => {
                if self.int_k(sh) != Some((32, 16)) {
                    return None;
                }
                if let Some(b) = self.match_shl16(inner) {
                    return Some(b);
                }
                let V::Inst(oid) = inner else { return None };
                let oinst = &self.insts[oid as usize];
                if self.int_bits(oinst.ty) != Some(32) {
                    return None;
                }
                let Op::Bin(Bin::Or, a, b) = oinst.op else {
                    return None;
                };
                if let Some(hi) = self.match_shl16(b)
                    && !self.is_undef_or_poison_int(a)
                    && self.known_u32_max(a, 4).is_some_and(|m| m <= 0xFFFF)
                {
                    return Some(hi);
                }
                if let Some(hi) = self.match_shl16(a)
                    && !self.is_undef_or_poison_int(b)
                    && self.known_u32_max(b, 4).is_some_and(|m| m <= 0xFFFF)
                {
                    return Some(hi);
                }
                None
            }
            _ => None,
        }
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
                if let Some(v) = match (op, ka, kb) {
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
                } {
                    return Some(v);
                }
                if (1..=64).contains(&bits)
                    && matches!(op, Bin::And | Bin::Or | Bin::Xor)
                    && self.type_of(a) == ty
                    && self.type_of(b) == ty
                    && !self.is_undef_or_poison_int(a)
                    && !self.is_undef_or_poison_int(b)
                {
                    let is_not = |cand: V, target: V| -> bool {
                        let V::Inst(j) = cand else { return false };
                        let inst = &self.insts[j as usize];
                        if inst.ty != ty {
                            return false;
                        }
                        let Op::Bin(Bin::Xor, p, q) = inst.op else {
                            return false;
                        };
                        (p == target && self.int_k(q) == Some((bits, all)))
                            || (q == target && self.int_k(p) == Some((bits, all)))
                    };
                    if is_not(b, a) || is_not(a, b) {
                        let r = if op == Bin::And { 0 } else { all };
                        return Some(self.k(ty, bits, r));
                    }
                    if matches!(op, Bin::And | Bin::Or) {
                        let dual = if op == Bin::And { Bin::Or } else { Bin::And };
                        for (inner_v, other) in [(b, a), (a, b)] {
                            let V::Inst(j) = inner_v else { continue };
                            let inst = &self.insts[j as usize];
                            if inst.ty != ty {
                                continue;
                            }
                            if let Op::Bin(inner_op, p, q) = inst.op
                                && (p == other || q == other)
                                && !self.is_undef_or_poison_int(p)
                                && !self.is_undef_or_poison_int(q)
                            {
                                if inner_op == dual {
                                    // Lattice absorption: `x & (x | y) -> x`, `x | (x & y) -> x`.
                                    return Some(other);
                                }
                                if inner_op == op {
                                    // Same-op idempotence: `x & (x & y) -> x & y`,
                                    // `x | (x | y) -> x | y`.
                                    return Some(inner_v);
                                }
                            }
                        }
                    }
                }
                None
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
                        if op == Cast::Trunc {
                            // Exact packed 32 -> 16 extractions on defined operands.
                            let mut cur = x;
                            if to == 16 && self.int_bits(from) == Some(32) {
                                for _ in 0..8 {
                                    let Some(next) = self.peel_trunc_i16(cur) else {
                                        break;
                                    };
                                    cur = next;
                                }
                            }
                            if cur != x {
                                if let Some((_, k)) = self.int_k(cur) {
                                    return Some(self.k(ty, to, k));
                                }
                                if let V::Inst(y) = cur
                                    && let Op::Cast(Cast::ZExt | Cast::SExt, z) =
                                        self.insts[y as usize].op
                                    && self.type_of(z) == ty
                                    && !self.is_undef_or_poison_int(z)
                                {
                                    return Some(z);
                                }
                                self.insts[i as usize].op = Op::Cast(Cast::Trunc, cur);
                                *changed = true;
                                return None;
                            }
                            // Widened and narrowed again.
                            if let Some((Cast::ZExt | Cast::SExt, z)) = through
                                && self.type_of(z) == ty
                            {
                                return Some(z);
                            }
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

    /// [`FIXED`]: whether `i` is a bounded raw-SRV directory read of
    /// [`crate::emit::shader::SLOT_MEMORY`] (`t254`), verified with the full
    /// [`Self::host_table_read`] raw annotation, singleton root binding
    /// `[254, 254, ROOT_CBV_SPACE, 0]`, exact constant index `254`, and
    /// `nonUniform = false`. Kept separate from [`Self::fixed_read`] so
    /// uniform atomic reduction never treats `t254` loads as uniform.
    fn fixed_memory_directory_read(&self, i: u32) -> bool {
        use crate::emit::shader::SLOT_MEMORY;
        if !self.host_table_read(i) {
            return false;
        }
        let Op::Call(_, args) = &self.insts[i as usize].op else {
            return false;
        };
        let Some(raw) = self.raw_srv(args[1]) else {
            return false;
        };
        let Some(&[_bind, index, non_uniform]) =
            self.dx_args(raw, "dx.op.createHandleFromBinding", 217)
        else {
            return false;
        };
        self.int_k(index) == Some((32, u64::from(SLOT_MEMORY)))
            && self.int_k(non_uniform) == Some((1, 0))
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
        debug_assert_eq!(effects.len(), self.funcs.len(), "stale effects table");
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
                    Effect::Reads => fixed.as_ref().is_some_and(|(every, ff)| {
                        self.fixed_read(i, *every, ff) || self.fixed_memory_directory_read(i)
                    }),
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

    /// Whether a `dx.op.*` name and arguments represent a pure value-only math
    /// intrinsic safe to execute speculatively (never accesses descriptors,
    /// resources, inputs, memory, or neighbor quad lanes, and never traps on
    /// any bit pattern).
    pub(super) fn is_speculatable_pure_call(&self, name: &str, args: &[V]) -> bool {
        let base = name.split('.').next().unwrap_or(name);
        let const_opcode = || match args.first() {
            Some(&V::Const(c)) => match self.consts.get(c as usize) {
                Some((_, Const::Int(op))) => Some(*op),
                _ => None,
            },
            _ => None,
        };
        match base {
            // Allow only pure per-lane math opcodes (6..=30); screen
            // derivatives (`DerivCoarseX/Y` = 83..=84, `DerivFineX/Y` = 85..=86)
            // read neighbor quad lanes and must not unwrap guarded operands.
            "unary" => matches!(const_opcode(), Some(6..=30)),
            // Allow only verified non-trapping `dx.op.binary` opcodes:
            // `FMax` (35), `FMin` (36), `IMax` (37), `IMin` (38), `UMax` (39), `UMin` (40).
            // Fail closed on any unknown or non-constant opcode.
            "binary" => matches!(const_opcode(), Some(35..=40)),
            "unaryBits"
            | "tertiary"
            | "quaternary"
            | "isSpecialFloat"
            | "legacyF16ToF32"
            | "legacyF32ToF16"
            | "bitcastI16toF16"
            | "bitcastF16toI16"
            | "makeDouble"
            | "splitDouble"
            | "dot2AddHalf"
            | "dot2"
            | "dot3"
            | "dot4" => true,
            _ => false,
        }
    }

    /// Whether instruction `i` must stay whatever reads it.
    pub(super) fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// Computes `(reached_blocks, live_insts)` by backward marking from side-effecting
    /// instructions and branch terminators in reachable blocks. Shared by [`Self::drop_dead_insts`]
    /// and live-only Xe2 planning passes.
    fn live_insts(&self, effects: &[Effect]) -> (Vec<bool>, Vec<bool>) {
        debug_assert_eq!(effects.len(), self.funcs.len(), "stale effects table");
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
        (reached, live)
    }

    /// Keeps the instructions with an effect, the branch conditions, and what
    /// they read, transitively; empties unreachable blocks and returns
    /// reachability (leaving function/table cleanup to [`Self::optimise`]).
    fn drop_dead_insts(&mut self, effects: &[Effect]) -> Vec<bool> {
        let (reached, live) = self.live_insts(effects);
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

    /// S1.2: runs strictly AFTER `RAW_FUSE` and `UMIN_FOLD`, BEFORE `LEGACY_MUL_CLEAN` and final
    /// DCE. Replaces surviving unsigned carry fallbacks `s = Add(o, b); c = Cmp(IULT, s, b);
    /// Select(c, o, s)` feeding a live direct raw-SRV load address (or its original `UMin` clamp)
    /// in place with `dx.op.binary.i32` opcode `39` (`UMax(o, s)`), ONLY when a pure
    /// `dx.op.binary.i32` declaration already exists in the module.
    fn fold_residual_carry_umax(&mut self) -> bool {
        if !crate::emit::lower::intel_xe2_idiom_gate() || self.blocks.is_empty() {
            return false;
        }
        let Some(bin_fn) = self.funcs.iter().position(|f| {
            f.name == "dx.op.binary.i32"
                && f.attr == Some(Attr::ReadNone)
                && matches!(
                    self.types.get(f.ty.0 as usize),
                    Some(TypeDef::Func(ret, args))
                        if self.int_bits(*ret) == Some(32)
                            && args.len() == 3
                            && args.iter().all(|&a| self.int_bits(a) == Some(32))
                )
        }) else {
            return false;
        };
        let bin_fn = bin_fn as u32;

        let n = self.insts.len();
        if n == 0 {
            return false;
        }
        let effects = self.effects();
        let (reached, live) = self.live_insts(&effects);

        // 1. Collect def blocks, module-wide use counts, and terminator uses across reachable blocks.
        let mut def_block = vec![usize::MAX; n];
        let mut use_count = vec![0u32; n];
        let mut term_used = vec![false; n];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                def_block[p as usize] = b;
            }
            for &id in &blk.body {
                def_block[id as usize] = b;
            }
            for &id in blk.phis.iter().chain(&blk.body) {
                visit_operands(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v {
                        use_count[u as usize] = use_count[u as usize].saturating_add(1);
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(u), ..)) = blk.term {
                term_used[u as usize] = true;
                use_count[u as usize] = use_count[u as usize].saturating_add(1);
            }
        }

        // 2. Mark direct raw-SRV load addresses (and their original `UMin` clamp inputs) for
        //    truly live loads (reaching an effect or terminator, not mere syntactic uses).
        let mut raw_addr_target = vec![false; n];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &id in &blk.body {
                if !live[id as usize] {
                    continue;
                }
                let Op::Call(f, args) = &self.insts[id as usize].op else {
                    continue;
                };
                let fname = self.funcs.get(*f as usize).map_or("", |fd| fd.name.as_str());
                if !matches!(
                    fname,
                    "dx.op.rawBufferLoad.f32" | "dx.op.rawBufferLoad.i32"
                ) || args.len() != 6
                    || self.int_k(args[0]) != Some((32, 139))
                    || self.raw_srv(args[1]).is_none()
                {
                    continue;
                }
                if let V::Inst(off_id) = args[2] {
                    raw_addr_target[off_id as usize] = true;
                    if let Op::Call(cf, cargs) = &self.insts[off_id as usize].op
                        && let Some((V::Inst(inner_id), _)) = self.match_umin_const(*cf, cargs)
                    {
                        raw_addr_target[inner_id as usize] = true;
                    }
                }
            }
        }

        // 3. Match exact `s = Add(o, b)`, same-block single-use `c = Cmp(IULT, s, b)`,
        //    `Select(c, o, s)` feeding a live direct raw-load address or its original `UMin`.
        let mut matches: Vec<(u32, V, V)> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &sel_id in &blk.body {
                if !raw_addr_target[sel_id as usize] || !live[sel_id as usize] {
                    continue;
                }
                if self.int_bits(self.insts[sel_id as usize].ty) != Some(32) {
                    continue;
                }
                let Op::Select(V::Inst(cmp_id), o, V::Inst(sum_id)) =
                    self.insts[sel_id as usize].op
                else {
                    continue;
                };
                // Same-block single-use unsigned `<` compare (no shared compares, no signed compares).
                if def_block[cmp_id as usize] != b
                    || term_used[cmp_id as usize]
                    || use_count[cmp_id as usize] != 1
                {
                    continue;
                }
                let Op::Cmp(pred::IULT, lhs, rhs) = self.insts[cmp_id as usize].op else {
                    continue;
                };
                if lhs != V::Inst(sum_id) {
                    continue;
                }
                let Op::Bin(Bin::Add, a, b_arg) = self.insts[sum_id as usize].op else {
                    continue;
                };
                let b_val = if a == o {
                    b_arg
                } else if b_arg == o {
                    a
                } else {
                    continue;
                };
                // Require exact `Cmp(IULT, s, b)` (or symmetric `Cmp(IULT, s, o)`), defined i32 operands.
                if (rhs != b_val && rhs != o)
                    || self.is_undef(o)
                    || self.is_undef(b_val)
                    || self.int_bits(self.type_of(o)) != Some(32)
                    || self.int_bits(self.type_of(b_val)) != Some(32)
                {
                    continue;
                }
                matches.push((sel_id, o, V::Inst(sum_id)));
            }
        }

        if matches.is_empty() {
            return false;
        }
        let op39 = self.i32(39);
        for (sel_id, o, s) in matches {
            self.insts[sel_id as usize].op = Op::Call(bin_fn, vec![op39, o, s]);
        }
        true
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

    /// Strict definedness proof for DXIL resource handles (`P1-D`): accepts ONLY recognized
    /// handle chains whose dynamic index is guaranteed defined. Fails closed on depth exhaustion,
    /// cycles, or unknown handle producers.
    fn is_defined_handle(
        &self,
        v: V,
        depth: u32,
        visiting: &mut Vec<u32>,
        proven: &mut FxHashMap<u32, ()>,
    ) -> bool {
        let V::Inst(id) = v else {
            return false;
        };
        if depth == 0 || visiting.contains(&id) {
            return false;
        }
        let Some(inst) = self.insts.get(id as usize) else {
            return false;
        };
        visiting.push(id);
        let ok = match &inst.op {
            Op::Call(f, args) => {
                let fname = self.funcs.get(*f as usize).map_or("", |fd| fd.name.as_str());
                match fname {
                    "dx.op.annotateHandle" => {
                        args.len() == 3
                            && self.int_k(args[0]) == Some((32, 216))
                            && self.is_defined_handle(args[1], depth - 1, visiting, proven)
                    }
                    "dx.op.createHandleFromHeap" => {
                        args.len() == 4
                            && self.int_k(args[0]) == Some((32, 218))
                            && self.is_guaranteed_defined(args[1], depth - 1, visiting, proven)
                    }
                    "dx.op.createHandleFromBinding" => {
                        args.len() == 4
                            && self.int_k(args[0]) == Some((32, 217))
                            && self.is_guaranteed_defined(args[2], depth - 1, visiting, proven)
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        visiting.pop();
        ok
    }

    /// Strict definedness proof (`S1.5`): returns `true` ONLY when `v` is guaranteed free of
    /// `undef` and `poison` across its entire dependency cone within `depth`. Fails closed
    /// (`false`) on depth exhaustion, cycles, unknown producers, `undef`, out-of-range/dynamic
    /// shifts, unproven/zero divisors, `FpToUi`/`FpToSi`, `Op::Load`, and unvetted calls/extracts.
    /// Traverses narrow casts, `Select` conditions, and PHI operands; allows vetted defined data
    /// extracts from raw loads without treating the load's required `undef` `elem_off` as poison.
    fn is_guaranteed_defined(
        &self,
        v: V,
        depth: u32,
        visiting: &mut Vec<u32>,
        proven: &mut FxHashMap<u32, ()>,
    ) -> bool {
        match v {
            V::Const(c) => match self.consts.get(c as usize) {
                Some((_, Const::Int(_) | Const::Float(_))) => true,
                Some((_, Const::Aggregate(elems))) => {
                    elems.iter().all(|&ec| self.is_guaranteed_defined(V::Const(ec), depth, visiting, proven))
                }
                _ => false,
            },
            V::Global(_) | V::Func(_) => false,
            V::Inst(id) => {
                if proven.contains_key(&id) {
                    return true;
                }
                if depth == 0 || visiting.contains(&id) {
                    return false;
                }
                let Some(inst) = self.insts.get(id as usize) else {
                    return false;
                };
                visiting.push(id);
                let ok = match &inst.op {
                    Op::Bin(op, a, b) => {
                        let ops_ok = self.is_guaranteed_defined(*a, depth - 1, visiting, proven)
                            && self.is_guaranteed_defined(*b, depth - 1, visiting, proven);
                        if !ops_ok {
                            false
                        } else if let Some(w) = self.int_bits(inst.ty) {
                            match op {
                                Bin::Shl | Bin::LShr | Bin::AShr => self
                                    .int_k(*b)
                                    .is_some_and(|(bw, k)| bw == w && k < u64::from(w)),
                                Bin::UDiv | Bin::URem => {
                                    self.int_k(*b).is_some_and(|(bw, d)| bw == w && d != 0)
                                }
                                Bin::SDiv => {
                                    let neg_one = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
                                    self.int_k(*b)
                                        .is_some_and(|(bw, d)| bw == w && d != 0 && d != neg_one)
                                }
                                Bin::Add | Bin::Sub | Bin::Mul | Bin::And | Bin::Or | Bin::Xor => {
                                    true
                                }
                            }
                        } else if self.types.get(inst.ty.0 as usize) == Some(&TypeDef::Float) {
                            matches!(op, Bin::Add | Bin::Sub | Bin::Mul | Bin::SDiv | Bin::URem)
                        } else {
                            false
                        }
                    }
                    Op::Cmp(_, a, b) => {
                        self.is_guaranteed_defined(*a, depth - 1, visiting, proven)
                            && self.is_guaranteed_defined(*b, depth - 1, visiting, proven)
                    }
                    Op::Select(cond, a, b) => {
                        self.is_guaranteed_defined(*cond, depth - 1, visiting, proven)
                            && self.is_guaranteed_defined(*a, depth - 1, visiting, proven)
                            && self.is_guaranteed_defined(*b, depth - 1, visiting, proven)
                    }
                    Op::Cast(cast, x) => match cast {
                        Cast::Trunc
                        | Cast::ZExt
                        | Cast::SExt
                        | Cast::Bitcast
                        | Cast::UiToFp
                        | Cast::SiToFp
                        | Cast::FpTrunc => {
                            self.is_guaranteed_defined(*x, depth - 1, visiting, proven)
                        }
                        Cast::FpToUi | Cast::FpToSi => false,
                    },
                    Op::Phi(incoming) => {
                        !incoming.is_empty()
                            && incoming.iter().all(|&(iv, _)| {
                                self.is_guaranteed_defined(iv, depth - 1, visiting, proven)
                            })
                    }
                    Op::Extract(V::Inst(agg_id), comp) => {
                        if visiting.contains(agg_id) {
                            false
                        } else if let Some(agg) = self.insts.get(*agg_id as usize) {
                            match &agg.op {
                                Op::Call(f, args) => {
                                    let fname = self
                                        .funcs
                                        .get(*f as usize)
                                        .map_or("", |fd| fd.name.as_str());
                                    match fname {
                                        "dx.op.rawBufferLoad.f32" | "dx.op.rawBufferLoad.i32" => {
                                            // Required `elem_off` (`args[3]`) is `undef` for raw
                                            // loads and is NOT data poison; verify handle chain has
                                            // a defined index, byte offset `args[2]` is defined,
                                            // and extracted component `comp` is inside the mask.
                                            *comp < 4
                                                && args.len() == 6
                                                && self.int_k(args[0]) == Some((32, 139))
                                                && self.is_defined_handle(
                                                    args[1],
                                                    depth,
                                                    visiting,
                                                    proven,
                                                )
                                                && self.is_undef(args[3])
                                                && self.int_k(args[4]).is_some_and(|(bw, m)| {
                                                    bw == 8 && (m & (1u64 << *comp)) != 0
                                                })
                                                && self.int_k(args[5]).is_some()
                                                && self.is_guaranteed_defined(
                                                    args[2],
                                                    depth - 1,
                                                    visiting,
                                                    proven,
                                                )
                                        }
                                        "dx.op.cbufferLoadLegacy.i32"
                                        | "dx.op.cbufferLoadLegacy.f32" => {
                                            *comp < 4
                                                && args.len() == 3
                                                && self.int_k(args[0]) == Some((32, 59))
                                                && self.is_defined_handle(
                                                    args[1],
                                                    depth,
                                                    visiting,
                                                    proven,
                                                )
                                                && self.is_guaranteed_defined(
                                                    args[2],
                                                    depth - 1,
                                                    visiting,
                                                    proven,
                                                )
                                        }
                                        "dx.op.bufferLoad.f32" | "dx.op.bufferLoad.i32" => {
                                            *comp < 4
                                                && args.len() == 4
                                                && self.int_k(args[0]) == Some((32, 68))
                                                && self.is_defined_handle(
                                                    args[1],
                                                    depth,
                                                    visiting,
                                                    proven,
                                                )
                                                && self.is_guaranteed_defined(
                                                    args[2],
                                                    depth - 1,
                                                    visiting,
                                                    proven,
                                                )
                                                && (self.is_undef(args[3])
                                                    || self.is_guaranteed_defined(
                                                        args[3],
                                                        depth - 1,
                                                        visiting,
                                                        proven,
                                                    ))
                                        }
                                        "dx.op.binaryWithTwoOutputs.i32" => {
                                            *comp < 2
                                                && args.len() == 3
                                                && matches!(
                                                    self.int_k(args[0]),
                                                    Some((32, 41 | 42))
                                                )
                                                && self.is_guaranteed_defined(
                                                    args[1],
                                                    depth - 1,
                                                    visiting,
                                                    proven,
                                                )
                                                && self.is_guaranteed_defined(
                                                    args[2],
                                                    depth - 1,
                                                    visiting,
                                                    proven,
                                                )
                                        }
                                        "dx.op.binaryWithCarryOrBorrow.i32" => {
                                            *comp < 2
                                                && args.len() == 3
                                                && matches!(
                                                    self.int_k(args[0]),
                                                    Some((32, 44 | 45))
                                                )
                                                && self.is_guaranteed_defined(
                                                    args[1],
                                                    depth - 1,
                                                    visiting,
                                                    proven,
                                                )
                                                && self.is_guaranteed_defined(
                                                    args[2],
                                                    depth - 1,
                                                    visiting,
                                                    proven,
                                                )
                                        }
                                        _ => false,
                                    }
                                }
                                _ => false,
                            }
                        } else {
                            false
                        }
                    }
                    Op::Call(f, args) => {
                        let fname = self.funcs.get(*f as usize).map_or("", |fd| fd.name.as_str());
                        match fname {
                            "dx.op.binary.i32" => {
                                args.len() == 3
                                    && matches!(self.int_k(args[0]), Some((32, 37..=40)))
                                    && self.is_guaranteed_defined(args[1], depth - 1, visiting, proven)
                                    && self.is_guaranteed_defined(args[2], depth - 1, visiting, proven)
                            }
                            "dx.op.unaryBits.i32" => {
                                args.len() == 2
                                    && matches!(self.int_k(args[0]), Some((32, 30..=34)))
                                    && self.is_guaranteed_defined(args[1], depth - 1, visiting, proven)
                            }
                            "dx.op.tertiary.i32" => {
                                args.len() == 4
                                    && matches!(self.int_k(args[0]), Some((32, 46..=52)))
                                    && self.is_guaranteed_defined(args[1], depth - 1, visiting, proven)
                                    && self.is_guaranteed_defined(args[2], depth - 1, visiting, proven)
                                    && self.is_guaranteed_defined(args[3], depth - 1, visiting, proven)
                            }
                            "dx.op.threadId.i32"
                            | "dx.op.groupId.i32"
                            | "dx.op.threadIdInGroup.i32" => {
                                args.len() == 2
                                    && matches!(self.int_k(args[0]), Some((32, 93..=95)))
                                    && self.int_k(args[1]).is_some()
                            }
                            "dx.op.flattenedThreadIdInGroup.i32" => {
                                args.len() == 1 && self.int_k(args[0]) == Some((32, 96))
                            }
                            "dx.op.waveGetLaneIndex" | "dx.op.waveGetLaneCount" => {
                                args.len() == 1
                                    && matches!(self.int_k(args[0]), Some((32, 111 | 112)))
                            }
                            "dx.op.loadInput.i32" | "dx.op.loadInput.f32" => {
                                args.len() >= 4
                                    && self.int_k(args[0]) == Some((32, 4))
                                    && self.int_k(args[1]).is_some()
                                    && self.int_k(args[2]).is_some()
                                    && self.int_k(args[3]).is_some()
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                };
                visiting.pop();
                if ok {
                    proven.insert(id, ());
                }
                ok
            }
        }
    }

    /// Bit-knowledge helper for values already proven defined by [`Self::is_guaranteed_defined`],
    /// including exact carry-in bit propagation for `Add`.
    fn known_zero_bits_exact(&self, v: V, depth: u32) -> u32 {
        if depth == 0 {
            return 0;
        }
        if let Some((32, c)) = self.int_k(v) {
            return !(c as u32);
        }
        let V::Inst(id) = v else {
            return 0;
        };
        let Some(inst) = self.insts.get(id as usize) else {
            return 0;
        };
        if self.int_bits(inst.ty) != Some(32) {
            return 0;
        }
        match &inst.op {
            Op::Bin(Bin::And, a, b) => {
                self.known_zero_bits_exact(*a, depth - 1)
                    | self.known_zero_bits_exact(*b, depth - 1)
            }
            Op::Bin(Bin::Or | Bin::Xor, a, b) => {
                self.known_zero_bits_exact(*a, depth - 1)
                    & self.known_zero_bits_exact(*b, depth - 1)
            }
            Op::Bin(Bin::Shl, a, b) => {
                let Some((32, k)) = self.int_k(*b) else {
                    return 0;
                };
                let Ok(k) = u32::try_from(k) else {
                    return 0;
                };
                if k >= 32 {
                    return 0;
                }
                let low = if k == 0 { 0 } else { u32::MAX >> (32 - k) };
                (self.known_zero_bits_exact(*a, depth - 1) << k) | low
            }
            Op::Bin(Bin::LShr, a, b) => {
                let Some((32, k)) = self.int_k(*b) else {
                    return 0;
                };
                let Ok(k) = u32::try_from(k) else {
                    return 0;
                };
                if k >= 32 {
                    return 0;
                }
                let high = if k == 0 { 0 } else { !0u32 << (32 - k) };
                (self.known_zero_bits_exact(*a, depth - 1) >> k) | high
            }
            Op::Bin(Bin::Add, a, b) => {
                let za = self.known_zero_bits_exact(*a, depth - 1);
                let zb = self.known_zero_bits_exact(*b, depth - 1);
                // Exact upper bound on carry-in at every bit `k`: if neither `a[k]` nor
                // `b[k]` can be 1 and no carry can enter bit `k`, bit `k` of `a + b` is 0.
                let pa = u64::from(!za);
                let pb = u64::from(!zb);
                let carry_possible = ((pa + pb) ^ pa ^ pb) as u32;
                za & zb & !carry_possible
            }
            Op::Bin(Bin::Sub, a, b) => {
                let za = self.known_zero_bits_exact(*a, depth - 1);
                let zb = self.known_zero_bits_exact(*b, depth - 1);
                let tz = za.trailing_ones().min(zb.trailing_ones());
                if tz == 0 {
                    0
                } else if tz >= 32 {
                    !0
                } else {
                    (1u32 << tz) - 1
                }
            }
            Op::Bin(Bin::Mul, a, b) => {
                let za = self.known_zero_bits_exact(*a, depth - 1);
                let zb = self.known_zero_bits_exact(*b, depth - 1);
                let tz = (za.trailing_ones() + zb.trailing_ones()).min(32);
                if tz == 0 {
                    0
                } else if tz >= 32 {
                    !0
                } else {
                    (1u32 << tz) - 1
                }
            }
            Op::Select(_, a, b) => {
                self.known_zero_bits_exact(*a, depth - 1)
                    & self.known_zero_bits_exact(*b, depth - 1)
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(w) if w < 32 => !((1u32 << w) - 1),
                _ => 0,
            },
            Op::Call(f, args) => {
                if let Some((a, b)) = self.match_umin_args(*f, args) {
                    let za = self.known_zero_bits_exact(a, depth - 1);
                    let zb = self.known_zero_bits_exact(b, depth - 1);
                    let high_from = |x: V| match self.int_k(x) {
                        Some((32, 0)) => !0,
                        Some((32, k)) => {
                            let lz = (k as u32).leading_zeros();
                            if lz == 0 { 0 } else { !0u32 << (32 - lz) }
                        }
                        _ => 0,
                    };
                    (za & zb) | high_from(a) | high_from(b)
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    /// Strict known-zero-bits proof for defined 32-bit integers (`S1.5`): separates
    /// guaranteed definedness ([`Self::is_guaranteed_defined`], fail-closed on depth exhaustion,
    /// cycles, unknown producers, and undef/poison) from bit knowledge
    /// ([`Self::known_zero_bits_exact`]).
    fn known_zero_bits_defined(&self, v: V, depth: u32) -> Option<u32> {
        if self.int_bits(self.type_of(v)) != Some(32) {
            return None;
        }
        let mut visiting = Vec::new();
        let mut proven = FxHashMap::default();
        if !self.is_guaranteed_defined(v, depth, &mut visiting, &mut proven) {
            return None;
        }
        Some(self.known_zero_bits_exact(v, depth))
    }

    /// S1.5 pre-fusion `FOLD` consumer of strict known-zero bits (gated on `T₁`):
    /// (a) Half transport: `And(x, 0xffff)` -> `x` when `x` is `LShr(_, 16)` or `ZExt(<=16)`
    ///     with `known_zero_bits_defined(x, 8) & 0xffff_0000 == 0xffff_0000`, outside handle-index
    ///     cones, and single-use or already live through replacement uses.
    /// (b) Short SRV straddle (only when `allow_short_straddle`, i.e., `DEAD` is enabled):
    ///     `Cmp(EQ, And(byte, 3), 3)` -> `false` ONLY for the truly live read-only raw SRV
    ///     data-select form `select(straddles, shl(as_int(extract(rawBufferLoad(h, next,
    ///     undef, 1, 4), 0)), 8), 0)` with single-use load/extract/shift/select, no status
    ///     extract, no other observer, no store/atomic (NEVER `buffer_store_short`), and
    ///     `(known_zero_bits_defined(byte, 8) & 3) != 0` proven after bias.
    fn fold_known_zero_xe2(&mut self, effects: &[Effect], allow_short_straddle: bool) -> bool {
        if !crate::emit::lower::intel_xe2_idiom_gate() || self.blocks.is_empty() {
            return false;
        }
        let n = self.insts.len();
        if n == 0 {
            return false;
        }
        let (reached, live) = self.live_insts(effects);

        // 1. Mark every instruction in any heap/binding handle-index backward cone using
        //    exact handle op + arity (`createHandleFromHeap` -> arg 1,
        //    `createHandleFromBinding` -> arg 2).
        let mut handle_cone = vec![false; n];
        let mut cone_work = Vec::new();
        for inst in &self.insts {
            let Op::Call(f, args) = &inst.op else {
                continue;
            };
            let fname = self.funcs.get(*f as usize).map_or("", |fd| fd.name.as_str());
            let idx_arg = match fname {
                "dx.op.createHandleFromHeap"
                    if args.len() == 4 && self.int_k(args[0]) == Some((32, 218)) =>
                {
                    Some(args[1])
                }
                "dx.op.createHandleFromBinding"
                    if args.len() == 4 && self.int_k(args[0]) == Some((32, 217)) =>
                {
                    Some(args[2])
                }
                _ => None,
            };
            if let Some(V::Inst(idx)) = idx_arg
                && !handle_cone[idx as usize]
            {
                handle_cone[idx as usize] = true;
                cone_work.push(idx);
            }
        }
        while let Some(u) = cone_work.pop() {
            visit_operands(&self.insts[u as usize].op, |v| {
                if let V::Inst(op_id) = v
                    && !handle_cone[op_id as usize]
                {
                    handle_cone[op_id as usize] = true;
                    cone_work.push(op_id);
                }
            });
        }

        // 2. Build exact module-wide use counts, single-use owners, terminator uses, and block positions.
        let mut inst_pos = vec![(usize::MAX, usize::MAX); n];
        for (b, blk) in self.blocks.iter().enumerate() {
            for (pos, &p) in blk.phis.iter().enumerate() {
                inst_pos[p as usize] = (b, pos);
            }
            let phi_len = blk.phis.len();
            for (pos, &id) in blk.body.iter().enumerate() {
                inst_pos[id as usize] = (b, phi_len + pos);
            }
        }
        let mut use_count = vec![0u32; n];
        let mut term_used = vec![false; n];
        let mut single_use_inst = vec![None::<u32>; n];
        let mut same_blk_max_use = vec![0usize; n];
        let mut other_blk_used = vec![false; n];
        for (b, blk) in self.blocks.iter().enumerate() {
            for &id in blk.phis.iter().chain(&blk.body) {
                let user_pos = inst_pos[id as usize];
                visit_operands(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v {
                        let ui = u as usize;
                        use_count[ui] = use_count[ui].saturating_add(1);
                        if use_count[ui] == 1 {
                            single_use_inst[ui] = Some(id);
                        } else {
                            single_use_inst[ui] = None;
                        }
                        if inst_pos[ui].0 == b {
                            same_blk_max_use[ui] = same_blk_max_use[ui].max(user_pos.1);
                        } else {
                            other_blk_used[ui] = true;
                        }
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(u), _, _)) = blk.term {
                let ui = u as usize;
                term_used[ui] = true;
                use_count[ui] = use_count[ui].saturating_add(1);
                single_use_inst[ui] = None;
            }
        }

        // 3. Collect replacements strictly matching (a) half-mask or (b) short-SRV straddle.
        let mut repl: Vec<Option<V>> = vec![None; n];
        let mut false_v: Option<V> = None;
        let mut changed = false;

        for b in 0..self.blocks.len() {
            if !reached[b] {
                continue;
            }
            let body_len = self.blocks[b].body.len();
            for idx in 0..body_len {
                let i = self.blocks[b].body[idx];
                let ii = i as usize;
                if handle_cone[ii] || !live[ii] {
                    continue;
                }
                match &self.insts[ii].op {
                    // (a) Half transport: `And(x, 0xffff)` (or symmetric).
                    Op::Bin(Bin::And, a, b_op)
                        if self.int_bits(self.insts[ii].ty) == Some(32) =>
                    {
                        let x = if self.int_k(*b_op) == Some((32, 0xFFFF)) {
                            *a
                        } else if self.int_k(*a) == Some((32, 0xFFFF)) {
                            *b_op
                        } else {
                            continue;
                        };
                        let V::Inst(x_id) = x else { continue };
                        let xi = x_id as usize;
                        if handle_cone[xi] {
                            continue;
                        }
                        let eligible_producer = match &self.insts[xi].op {
                            Op::Bin(Bin::LShr, _, sh) => self.int_k(*sh) == Some((32, 16)),
                            Op::Cast(Cast::ZExt, src) => {
                                self.int_bits(self.type_of(*src)).is_some_and(|w| w <= 16)
                            }
                            _ => false,
                        };
                        if !eligible_producer {
                            continue;
                        }
                        if !self
                            .known_zero_bits_defined(x, 8)
                            .is_some_and(|z| z & 0xFFFF_0000 == 0xFFFF_0000)
                        {
                            continue;
                        }
                        let liveness_ok = (use_count[xi] == 1 && !term_used[xi])
                            || (inst_pos[xi].0 == inst_pos[ii].0
                                && !term_used[ii]
                                && !other_blk_used[ii]
                                && same_blk_max_use[xi] >= same_blk_max_use[ii]);
                        if liveness_ok {
                            repl[ii] = Some(x);
                            changed = true;
                        }
                    }
                    // (b) Short SRV straddle: `Cmp(EQ, And(byte, 3), 3)` -> `false` for
                    // truly live read-only SRV data-select form only when `DEAD` is enabled
                    // (NEVER `buffer_store_short`).
                    Op::Cmp(pred::EQ, a, b_op) if allow_short_straddle => {
                        let within = if self.int_k(*b_op) == Some((32, 3)) {
                            *a
                        } else if self.int_k(*a) == Some((32, 3)) {
                            *b_op
                        } else {
                            continue;
                        };
                        let V::Inst(within_id) = within else {
                            continue;
                        };
                        if handle_cone[within_id as usize] {
                            continue;
                        }
                        let byte = match &self.insts[within_id as usize].op {
                            Op::Bin(Bin::And, ba, bb) if self.int_k(*bb) == Some((32, 3)) => *ba,
                            Op::Bin(Bin::And, ba, bb) if self.int_k(*ba) == Some((32, 3)) => *bb,
                            _ => continue,
                        };
                        if let V::Inst(bid) = byte
                            && handle_cone[bid as usize]
                        {
                            continue;
                        }
                        if !self
                            .known_zero_bits_defined(byte, 8)
                            .is_some_and(|z| (z & 3) != 0)
                        {
                            continue;
                        }
                        // Strict SRV-only data-select consumer check:
                        // `straddles` must have exactly 1 use (no terminator/CondBr, no other observer):
                        // `Select(straddles, Shl(Bitcast?(Extract(rawBufferLoad(srv_h, next, undef, 1, 4), 0)), 8), 0)`.
                        if term_used[ii] || use_count[ii] != 1 {
                            continue;
                        }
                        let Some(sel_id) = single_use_inst[ii] else {
                            continue;
                        };
                        if !live[sel_id as usize] {
                            continue;
                        }
                        let Op::Select(V::Inst(cond_id), V::Inst(shl_id), false_arm) =
                            self.insts[sel_id as usize].op
                        else {
                            continue;
                        };
                        if cond_id != i || self.int_k(false_arm) != Some((32, 0)) {
                            continue;
                        }
                        if term_used[shl_id as usize]
                            || use_count[shl_id as usize] != 1
                            || !live[shl_id as usize]
                        {
                            continue;
                        }
                        let Op::Bin(Bin::Shl, V::Inst(hi_id), sh_k) =
                            self.insts[shl_id as usize].op
                        else {
                            continue;
                        };
                        if self.int_k(sh_k) != Some((32, 8)) || !live[hi_id as usize] {
                            continue;
                        }
                        let ext_id = match self.insts[hi_id as usize].op {
                            Op::Cast(Cast::Bitcast, V::Inst(eid)) => {
                                if term_used[hi_id as usize] || use_count[hi_id as usize] != 1 {
                                    continue;
                                }
                                eid
                            }
                            Op::Extract(_, _) => hi_id,
                            _ => continue,
                        };
                        if term_used[ext_id as usize]
                            || use_count[ext_id as usize] != 1
                            || !live[ext_id as usize]
                        {
                            continue;
                        }
                        let Op::Extract(V::Inst(load_id), 0) = self.insts[ext_id as usize].op
                        else {
                            continue;
                        };
                        // Load must be truly live and single-use (only `ext_id`): guarantees no
                        // status extract, no other observer, and no shared high load.
                        if term_used[load_id as usize]
                            || use_count[load_id as usize] != 1
                            || !live[load_id as usize]
                        {
                            continue;
                        }
                        let Op::Call(f, args) = &self.insts[load_id as usize].op else {
                            continue;
                        };
                        let fname = self.funcs.get(*f as usize).map_or("", |fd| fd.name.as_str());
                        if !matches!(
                            fname,
                            "dx.op.rawBufferLoad.f32" | "dx.op.rawBufferLoad.i32"
                        ) || args.len() < 6
                            || self.int_k(args[0]) != Some((32, 139))
                            || self.raw_srv(args[1]).is_none()
                            || !matches!(args[3], V::Const(ci) if matches!(self.consts.get(ci as usize).map(|(_, k)| k), Some(Const::Undef)))
                            || self.int_k(args[4]) != Some((8, 1))
                            || self.int_k(args[5]) != Some((32, 4))
                        {
                            continue;
                        }
                        let no = *false_v.get_or_insert_with(|| self.bool(false));
                        repl[ii] = Some(no);
                        changed = true;
                    }
                    _ => {}
                }
            }
        }

        if !changed {
            return false;
        }
        for b in 0..self.blocks.len() {
            let phis = self.blocks[b].phis.clone();
            for p in phis {
                map_operands(&mut self.insts[p as usize].op, |v| resolve(&repl, v));
            }
            self.blocks[b].body.retain(|&id| repl[id as usize].is_none());
            let body = self.blocks[b].body.clone();
            for id in body {
                map_operands(&mut self.insts[id as usize].op, |v| resolve(&repl, v));
            }
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                self.blocks[b].term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        true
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
                if self.is_undef_or_poison_int(*a) || self.is_undef_or_poison_int(*b) {
                    return None;
                }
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
                if self.is_undef_or_poison_int(*a) {
                    return None;
                }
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
                if self.is_undef_or_poison_int(*a) {
                    return None;
                }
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
                if self.is_undef_or_poison_int(*a) || self.is_undef_or_poison_int(*b) {
                    return None;
                }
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
                if self.is_undef_or_poison_int(*a) {
                    return None;
                }
                let (32, d) = self.int_k(*b)? else { return None };
                let d = d as u32;
                (d != 0).then(|| self.known_u32_max(*a, depth - 1).unwrap_or(u32::MAX) / d)
            }
            Op::Bin(Bin::URem, a, b) => {
                if self.is_undef_or_poison_int(*a) {
                    return None;
                }
                let (32, d) = self.int_k(*b)? else { return None };
                let d = d as u32;
                (d != 0).then(|| (d - 1).min(self.known_u32_max(*a, depth - 1).unwrap_or(u32::MAX)))
            }
            Op::Select(cond, a, b) => {
                if self.is_undef_or_poison_int(*cond) {
                    return None;
                }
                Some(self.known_u32_max(*a, depth - 1)?.max(self.known_u32_max(*b, depth - 1)?))
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(w) if (1..32).contains(&w) && !self.is_undef_or_poison_int(*x) => {
                    Some((1u32 << w) - 1)
                }
                _ => None,
            },
            Op::Call(f, args) => {
                if let Some((a, b)) = self.match_umin_args(*f, args) {
                    if self.is_undef_or_poison_int(a) || self.is_undef_or_poison_int(b) {
                        return None;
                    }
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

    /// Bounded upper value for S1.7 dynamic pair proofs: delegates to [`Self::known_u32_max`]
    /// and additionally handles checked `Mul` for `index * stride` dynamic bases without
    /// changing excluded-host behavior.
    fn dyn_pair_u32_max(&self, v: V, depth: u32) -> Option<u32> {
        if let Some(m) = self.known_u32_max(v, depth) {
            return Some(m);
        }
        if depth == 0 {
            return None;
        }
        let V::Inst(id) = v else { return None };
        let inst = self.insts.get(id as usize)?;
        if self.int_bits(inst.ty) != Some(32) {
            return None;
        }
        match inst.op {
            Op::Bin(Bin::Mul, a, b) => {
                let ma = self.dyn_pair_u32_max(a, depth - 1)?;
                let mb = self.dyn_pair_u32_max(b, depth - 1)?;
                ma.checked_mul(mb)
            }
            Op::Bin(Bin::Add, a, b) => {
                let ma = self.dyn_pair_u32_max(a, depth - 1)?;
                let mb = self.dyn_pair_u32_max(b, depth - 1)?;
                ma.checked_add(mb)
            }
            _ => None,
        }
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

    /// Tightens `dx.op.rawBufferLoad.*` masks to the smallest legal contiguous
    /// prefix `{1, 3, 7, 15}` covering all live in-mask extracted data lanes (`0..=3`),
    /// preserving the exact byte address, element offset, alignment, and extract
    /// indices (NO single-lane address rebase; `ASTRA_BATCH_2_SHADERS.md` Item 6.10).
    fn shrink_raw_buffer_loads(&mut self) -> bool {
        let n = self.insts.len();
        if n == 0 || self.blocks.is_empty() {
            return false;
        }
        let is_raw_load: Vec<bool> = self
            .funcs
            .iter()
            .map(|f| f.name.starts_with("dx.op.rawBufferLoad.") && effect(f) == Effect::Reads)
            .collect();
        if !is_raw_load.iter().any(|&b| b) {
            return false;
        }

        let reached = self.reached();
        // Count live uses so dead `Extract` instructions before DCE do not pin high lanes.
        let mut inst_uses = vec![0u32; n];
        for (bi, blk) in self.blocks.iter().enumerate() {
            if !reached[bi] {
                continue;
            }
            for &id in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(src) = v {
                        inst_uses[src as usize] = inst_uses[src as usize].saturating_add(1);
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = blk.term {
                inst_uses[c as usize] = inst_uses[c as usize].saturating_add(1);
            }
        }

        // Bitmask of live extracted data lanes (bits 0..=3); `UNSAFE` marks any
        // residency/status extract (`lane >= 4`) or aggregate/non-extract user.
        const UNSAFE: u8 = 0xFF;
        let mut lane_mask = vec![0u8; n];
        let mut dead_extracts: Vec<(u32, u32, u32)> = Vec::new();

        for (bi, blk) in self.blocks.iter().enumerate() {
            if !reached[bi] {
                continue;
            }
            for &id in blk.phis.iter().chain(&blk.body) {
                match &self.insts[id as usize].op {
                    Op::Extract(V::Inst(src), lane) if *lane < 4 => {
                        if inst_uses[id as usize] == 0 {
                            dead_extracts.push((id, *src, *lane));
                            continue;
                        }
                        let slot = &mut lane_mask[*src as usize];
                        if *slot != UNSAFE {
                            *slot |= 1u8 << (*lane as u8);
                        }
                    }
                    other => {
                        for_each_operand(other, |v| {
                            if let V::Inst(src) = v {
                                lane_mask[src as usize] = UNSAFE;
                            }
                        });
                    }
                }
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = blk.term {
                lane_mask[c as usize] = UNSAFE;
            }
        }

        let mut patches: Vec<(usize, u8, u32)> = Vec::new();
        for (bi, blk) in self.blocks.iter().enumerate() {
            if !reached[bi] {
                continue;
            }
            for &id in &blk.body {
                let lm = lane_mask[id as usize];
                if lm == 0 || lm == UNSAFE {
                    continue;
                }
                let Op::Call(f, args) = &self.insts[id as usize].op else {
                    continue;
                };
                if !is_raw_load[*f as usize] || args.len() != 6 {
                    continue;
                }
                if self.int_k(args[0]) != Some((32, 139)) {
                    continue;
                }
                // Strictly require a legal contiguous DXIL prefix mask `{1, 3, 7, 15}`
                // and every live extract strictly inside `cur_mask`.
                let Some((8, cur_mask @ (1 | 3 | 7 | 15))) = self.int_k(args[4]) else {
                    continue;
                };
                let cur_mask = cur_mask as u8;
                if (lm & !cur_mask) != 0 {
                    continue;
                }
                let hi = 7 - lm.leading_zeros() as u8;
                if hi >= 3 {
                    continue;
                }
                let needed_mask = (1u8 << (hi + 1)) - 1;
                if (needed_mask & !cur_mask) == 0 && needed_mask < cur_mask {
                    patches.push((id as usize, needed_mask, u32::from(hi)));
                }
            }
        }

        if patches.is_empty() {
            return false;
        }

        let mut drop_dead_ext = vec![false; n];
        for (id, needed_mask, hi) in patches {
            let mask_val = self.i8(needed_mask);
            if let Op::Call(_, args) = &mut self.insts[id].op {
                args[4] = mask_val;
            }
            for &(ext_id, src_id, lane) in &dead_extracts {
                if src_id == id as u32 && lane > hi {
                    drop_dead_ext[ext_id as usize] = true;
                }
            }
        }

        if drop_dead_ext.iter().any(|&d| d) {
            for (bi, blk) in self.blocks.iter_mut().enumerate() {
                if reached[bi] {
                    blk.body.retain(|&id| {
                        (id as usize) >= drop_dead_ext.len() || !drop_dead_ext[id as usize]
                    });
                }
            }
        }
        true
    }

    /// [`RAW_FUSE`]: fuses consecutive same-block `dx.op.rawBufferLoad.{f32,i32}` calls
    /// on the same handle and base into wider 2..=4 dword `align = 4` loads when
    /// contiguous, proven non-wrapping in `u32`, free of intervening `Effect::Writes`,
    /// within [`RAW_FUSE_MAX_WINDOW`] instructions, and without residency status reads.
    fn fuse_raw_loads(
        &mut self,
        effects: &[Effect],
        limits: Option<HeapLimits>,
        allow_xe2_dyn_pair: bool,
    ) -> bool {
        debug_assert_eq!(effects.len(), self.funcs.len(), "stale effects table");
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

        // S1.7: record dynamic-pair proofs on ORIGINAL trees BEFORE `proofs` mutates clamps!
        // Gated on `intel_xe2_idiom_gate()` so excluded hosts do zero work and produce 0-byte delta.
        #[derive(Clone, Copy)]
        struct DynBiasInfo {
            func: u32,
            handle: V,
            root_a: V,
            delta_a: u32,
            max_a: u32,
            bias: V,
            orig_off: V,
            clamp: u32,
            sel: u32,
            carry: u32,
            sum: u32,
            add_a: Option<u32>,
            carry_uses_base: bool,
        }
        let mut dyn_info: FxHashMap<u32, DynBiasInfo> = FxHashMap::default();
        let xe2_dyn_pair = allow_xe2_dyn_pair
            && limits.is_some()
            && crate::emit::lower::intel_xe2_idiom_gate();
        let (dyn_reached, dyn_live) = if xe2_dyn_pair {
            self.live_insts(effects)
        } else {
            (Vec::new(), Vec::new())
        };
        if xe2_dyn_pair {
            let limits = limits.expect("checked");
            for id in 0..n_insts {
                if cand_width[id] != 1
                    || !has_data_use[id]
                    || !dyn_live[id]
                    || bad_use[id]
                    || self.class(effects, id as u32) != Effect::Reads
                {
                    continue;
                }
                let Op::Call(func, args) = &self.insts[id].op else {
                    continue;
                };
                if self.int_k(args[5]) != Some((32, 4)) {
                    continue;
                }
                let orig_off = args[2];
                let V::Inst(clamp) = orig_off else { continue };
                let Some(&[V::Inst(sel), lim_v]) = self.dx_args(orig_off, "dx.op.binary.i32", 40)
                else {
                    continue;
                };
                if self.int_k(lim_v) != Some((32, 0x7FFF_FFC0)) {
                    continue;
                }
                let Op::Select(V::Inst(carry), base, V::Inst(sum)) = self.insts[sel as usize].op
                else {
                    continue;
                };
                let Op::Cmp(pred::IULT, lhs, rhs) = self.insts[carry as usize].op else {
                    continue;
                };
                let Op::Bin(Bin::Add, sa, sb) = self.insts[sum as usize].op else {
                    continue;
                };
                if lhs != V::Inst(sum) || (rhs != sa && rhs != sb) || (base != sa && base != sb) {
                    continue;
                }
                let bias = if sa == base { sb } else { sa };
                let carry_uses_base = rhs == base;
                // Strictly direct ResourceHeap raw SRV provenance (refuses table/mixed `Select`,
                // sentinel `0x80`, RTAS, UAV, and unknown handles).
                if !matches!(self.defining_op(bias), Some(Op::Cast(Cast::Bitcast, _)))
                    || self.raw_bias_max(args[1], bias, limits) != Some(12)
                {
                    continue;
                }
                // Dynamic base only (constant bases belong to generic `proofs`/`buckets`).
                if self.int_k(base).is_some() {
                    continue;
                }
                let (root_a, delta_a, add_a) = match base {
                    V::Inst(aid) => match self.insts[aid as usize].op {
                        Op::Bin(Bin::Add, x, y) => match (self.int_k(x), self.int_k(y)) {
                            (None, Some((32, c))) if c > 0 && c % 4 == 0 => {
                                (x, c as u32, Some(aid))
                            }
                            (Some((32, c)), None) if c > 0 && c % 4 == 0 => {
                                (y, c as u32, Some(aid))
                            }
                            _ => (base, 0, None),
                        },
                        _ => (base, 0, None),
                    },
                    _ => continue,
                };
                // `root_a` must be dword-aligned with a proven finite upper bound (fail closed).
                if self.known_zero_bits(root_a, 8) & 3 != 3 {
                    continue;
                }
                let Some(max_a) = self.dyn_pair_u32_max(root_a, 8) else {
                    continue;
                };
                dyn_info.insert(
                    id as u32,
                    DynBiasInfo {
                        func: *func,
                        handle: args[1],
                        root_a,
                        delta_a,
                        max_a,
                        bias,
                        orig_off,
                        clamp,
                        sel,
                        carry,
                        sum,
                        add_a,
                        carry_uses_base,
                    },
                );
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

        // Module-wide use counts, single users, body positions, and bitcast counts
        // for S1.7 single-use second-address-chain and local contiguous unpack verification.
        let (
            dyn_use_count,
            dyn_term_used,
            dyn_single_user,
            dyn_def_pos,
            dyn_bc_count,
        ) = if dyn_info.len() >= 2 {
            let mut def_pos = vec![(usize::MAX, usize::MAX); n_insts];
            for (b, blk) in self.blocks.iter().enumerate() {
                for (pos, &id) in blk.body.iter().enumerate() {
                    def_pos[id as usize] = (b, pos);
                }
            }
            let mut uc = vec![0u32; n_insts];
            let mut tu = vec![false; n_insts];
            let mut su = vec![None::<u32>; n_insts];
            let mut bc_count = vec![0u32; n_insts];
            for blk in &self.blocks {
                for &id in blk.phis.iter().chain(&blk.body) {
                    if let Op::Cast(Cast::Bitcast, V::Inst(u)) = self.insts[id as usize].op {
                        bc_count[u as usize] = bc_count[u as usize].saturating_add(1);
                    }
                    visit_operands(&self.insts[id as usize].op, |v| {
                        if let V::Inst(u) = v {
                            let ui = u as usize;
                            uc[ui] = uc[ui].saturating_add(1);
                            if uc[ui] == 1 {
                                su[ui] = Some(id);
                            } else {
                                su[ui] = None;
                            }
                        }
                    });
                }
                if let Some(Term::CondBr(V::Inst(u), ..)) = blk.term {
                    let ui = u as usize;
                    tu[ui] = true;
                    uc[ui] = uc[ui].saturating_add(1);
                    su[ui] = None;
                }
            }
            (uc, tu, su, def_pos, bc_count)
        } else {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new())
        };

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
        let mut dyn_paired = if dyn_info.len() >= 2 {
            vec![false; n_insts]
        } else {
            Vec::new()
        };

        for b in 0..n_blocks {
            if tin[b] == usize::MAX || self.blocks[b].body.len() < 2 {
                continue;
            }
            bucket_keys.clear();
            buckets.clear();
            bucket_map.clear();
            block_plans.clear();

            // S1.7: match proven contiguous dynamic biased pairs BEFORE generic buckets,
            // anchoring mask-3 at the first existing capped address and excluding both IDs
            // from generic buckets so neither double-fuses.
            if !dyn_paired.is_empty() && dyn_reached[b] {
                let body = &self.blocks[b].body;
                for pos1 in 0..body.len() {
                    let id1 = body[pos1];
                    if dyn_paired[id1 as usize] {
                        continue;
                    }
                    let Some(&info1) = dyn_info.get(&id1) else {
                        continue;
                    };
                    // `id1` must have a unique, truly live, local `extract(id1, 0)` unpack.
                    if dyn_term_used[id1 as usize] || dyn_use_count[id1 as usize] != 1 {
                        continue;
                    }
                    let Some(ext1) = dyn_single_user[id1 as usize] else {
                        continue;
                    };
                    if !dyn_live[ext1 as usize]
                        || !matches!(self.insts[ext1 as usize].op, Op::Extract(V::Inst(s), 0) if s == id1)
                    {
                        continue;
                    }
                    let (ext1_blk, ext1_pos) = dyn_def_pos[ext1 as usize];
                    if ext1_blk != b || ext1_pos <= pos1 {
                        continue;
                    }
                    let Some(next_delta) = info1.delta_a.checked_add(4) else {
                        continue;
                    };
                    if u64::from(info1.max_a) + u64::from(info1.delta_a) + 4 + 12
                        > 0x7FFF_FFC0u64
                    {
                        continue;
                    }
                    let max_pos2 = (pos1 + RAW_FUSE_MAX_WINDOW).min(body.len() - 1);
                    for pos2 in (pos1 + 1)..=max_pos2 {
                        let id2 = body[pos2];
                        if self.class(effects, id2) == Effect::Writes {
                            break;
                        }
                        if !dyn_paired[id2 as usize]
                            && let Some(&info2) = dyn_info.get(&id2)
                            && info2.func == info1.func
                            && info2.handle == info1.handle
                            && info2.root_a == info1.root_a
                            && info2.bias == info1.bias
                            && info2.delta_a == next_delta
                        {
                            // `id2` must have a unique, truly live, local `extract(id2, 0)` unpack
                            // strictly after `pos2` and `ext1_pos`.
                            let ext2_opt = if !dyn_term_used[id2 as usize]
                                && dyn_use_count[id2 as usize] == 1
                                && let Some(ext2) = dyn_single_user[id2 as usize]
                                && dyn_live[ext2 as usize]
                                && matches!(self.insts[ext2 as usize].op, Op::Extract(V::Inst(s), 0) if s == id2)
                                && dyn_def_pos[ext2 as usize].0 == b
                                && dyn_def_pos[ext2 as usize].1 > pos2
                                && ext1_pos < dyn_def_pos[ext2 as usize].1
                            {
                                Some((ext2, dyn_def_pos[ext2 as usize].1))
                            } else {
                                None
                            };
                            let Some((ext2, ext2_pos)) = ext2_opt else {
                                continue;
                            };

                            // Optional permitted local unpack bitcasts (`P1-H`): `ext1` / `ext2`
                            // must have EITHER zero bitcast users (`dyn_bc_count == 0`), OR a
                            // single total user (`dyn_use_count == 1 && !dyn_term_used`) which is
                            // a live local bitcast (`bc1` strictly between `ext1_pos` and
                            // `ext2_pos`, `bc2` contiguous at `ext2_pos + 1`). Rejects any mixed,
                            // multiple, nonlocal, or delayed bitcast.
                            let bc1_ok = if dyn_bc_count[ext1 as usize] == 0 {
                                Some(None)
                            } else if !dyn_term_used[ext1 as usize]
                                && dyn_use_count[ext1 as usize] == 1
                                && let Some(u1) = dyn_single_user[ext1 as usize]
                                && matches!(self.insts[u1 as usize].op, Op::Cast(Cast::Bitcast, V::Inst(e)) if e == ext1)
                            {
                                let (bc1_blk, bc1_pos) = dyn_def_pos[u1 as usize];
                                if dyn_live[u1 as usize]
                                    && bc1_blk == b
                                    && ext1_pos < bc1_pos
                                    && bc1_pos < ext2_pos
                                {
                                    Some(Some(u1))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let Some(bc1) = bc1_ok else {
                                continue;
                            };
                            let bc2_ok = if dyn_bc_count[ext2 as usize] == 0 {
                                true
                            } else if !dyn_term_used[ext2 as usize]
                                && dyn_use_count[ext2 as usize] == 1
                                && let Some(u2) = dyn_single_user[ext2 as usize]
                                && matches!(self.insts[u2 as usize].op, Op::Cast(Cast::Bitcast, V::Inst(e)) if e == ext2)
                            {
                                dyn_live[u2 as usize]
                                    && dyn_def_pos[u2 as usize] == (b, ext2_pos + 1)
                            } else {
                                false
                            };
                            if !bc2_ok {
                                continue;
                            }

                            // Verify second load's address chain is strictly single-use
                            // (all address nodes die when `id2` is fused; non-increasing peak live).
                            let add2_ok = match info2.add_a {
                                Some(aid) => {
                                    // `a2` is used by `sum2`, `sel2`, and optionally `carry2`
                                    // (or only `sum2` if `proofs` already rewrote `clamp2` -> `sum2`,
                                    // while `sel2`/`carry2` still reference `a2` until DCE).
                                    let expected = if info2.carry_uses_base { 3 } else { 2 };
                                    !dyn_term_used[aid as usize]
                                        && dyn_use_count[aid as usize] == expected
                                        && Some(aid) != info1.add_a
                                }
                                None => false,
                            };
                            let sum2_expected = if proofs.contains_key(&id2) { 3 } else { 2 };
                            let sel2_expected = if proofs.contains_key(&id2) { 0 } else { 1 };
                            let chain2_single = add2_ok
                                && !dyn_term_used[info2.clamp as usize]
                                && dyn_use_count[info2.clamp as usize] == 1
                                && !dyn_term_used[info2.sel as usize]
                                && dyn_use_count[info2.sel as usize] == sel2_expected
                                && !dyn_term_used[info2.carry as usize]
                                && dyn_use_count[info2.carry as usize] == 1
                                && !dyn_term_used[info2.sum as usize]
                                && dyn_use_count[info2.sum as usize] == sum2_expected
                                && info2.clamp != info1.clamp
                                && info2.sel != info1.sel
                                && info2.carry != info1.carry
                                && info2.sum != info1.sum;

                            // Contiguous address/unpack sequence check through `ext2_pos`:
                            // every instruction in `(pos1 + 1)..ext2_pos` (excluding `pos2`)
                            // must be ONLY `ext1`, its permitted `bc1`, or a node in `info2`'s
                            // single-use address chain before `pos2`. No earlier consumer of
                            // `id1`/`ext1`/`bc1` may appear at or before `ext2_pos` (ensuring
                            // `unpack1` was already live at `pos2..=ext2_pos` and `fused` dies
                            // immediately at `ext2_pos`, guaranteeing non-increasing peak live
                            // dwords across the block and all outgoing edges/PHIs).
                            let is_info2_addr = |mid: u32| {
                                mid == info2.clamp
                                    || mid == info2.sel
                                    || mid == info2.carry
                                    || mid == info2.sum
                                    || info2.add_a == Some(mid)
                            };
                            let unpack1 = bc1.unwrap_or(ext1);
                            let mut early_use = false;
                            for m in (pos1 + 1)..=ext2_pos {
                                let mid = body[m];
                                if Some(mid) == bc1 {
                                    continue;
                                }
                                visit_operands(&self.insts[mid as usize].op, |v| {
                                    if v == V::Inst(ext1) || v == V::Inst(unpack1) {
                                        early_use = true;
                                    }
                                });
                            }
                            let contiguous = chain2_single
                                && !early_use
                                && ((pos1 + 1)..ext2_pos).all(|m| {
                                    if m == pos2 {
                                        return true;
                                    }
                                    let mid = body[m];
                                    mid == ext1
                                        || Some(mid) == bc1
                                        || (m < pos2 && is_info2_addr(mid))
                                });
                            if contiguous {
                                let Op::Call(_, anchor_args) = &self.insts[id1 as usize].op else {
                                    unreachable!()
                                };
                                block_plans.push(FusionPlan {
                                    anchor_pos: pos1,
                                    func: info1.func,
                                    ty: self.insts[id1 as usize].ty,
                                    opcode: anchor_args[0],
                                    handle: info1.handle,
                                    elem_off: anchor_args[3],
                                    base: Some(info1.orig_off),
                                    min_off: 0,
                                    anchor_reuse_off: Some(info1.orig_off),
                                    fused_mask: 3,
                                    members: vec![(id1, 0), (id2, 1)],
                                });
                                dyn_paired[id1 as usize] = true;
                                dyn_paired[id2 as usize] = true;
                                break;
                            }
                        }
                        // If `id2` is an intervening send (any Call other than `UMin` clamp,
                        // Load, Store, AtomicRmw, CmpXchg), stop searching forward for `id1`.
                        let stops_window = match &self.insts[id2 as usize].op {
                            Op::Load(_) | Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => {
                                true
                            }
                            Op::Call(f, args) => self.match_umin_const(*f, args).is_none(),
                            _ => false,
                        };
                        if stops_window {
                            break;
                        }
                    }
                }
            }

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
                if !dyn_paired.is_empty() && dyn_paired[id as usize] {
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

    /// [`UMIN_FOLD`]: post-`fuse_raw_loads()` folding of nested `UMin(UMin(x, a), b)`
    /// (`UMin(x, min(a, b))`) and proven-bounded `UMin(x, limit)` (`known_u32_max(x, 8) <= limit`).
    /// Runs strictly AFTER `fuse_raw_loads()` so `raw_bias_max()`'s exact `capped_at()` checks
    /// stay untouched during raw-load fusion.
    fn fold_bounded_umins(&mut self) -> bool {
        let reached = self.reached();
        let mut any_changed = false;

        for _ in 0..2 {
            let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
            let mut round_changed = false;
            let mut any_repl = false;

            for (b, blk) in self.blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &id in &blk.body {
                    let (f, args) = match &self.insts[id as usize].op {
                        Op::Call(f, args) => (*f, args.as_slice()),
                        _ => continue,
                    };
                    let Some((raw_x, limit)) = self.match_umin_const(f, args) else {
                        continue;
                    };
                    let const_is_lhs = self.int_k(args[1]) == Some((32, u64::from(limit)));
                    let limit_v = if const_is_lhs { args[1] } else { args[2] };

                    let mut x = resolve(&repl, raw_x);
                    let mut peeled = x != raw_x;
                    // Peel inner constant UMin clamps with `limit <= inner_limit`:
                    // `UMin(UMin(y, a), b) == UMin(y, b)` whenever `b <= a`.
                    for _ in 0..8 {
                        let V::Inst(inner_id) = x else { break };
                        let Op::Call(fi, iargs) = &self.insts[inner_id as usize].op else {
                            break;
                        };
                        let Some((iy, inner_limit)) = self.match_umin_const(*fi, iargs) else {
                            break;
                        };
                        if limit <= inner_limit {
                            x = resolve(&repl, iy);
                            peeled = true;
                        } else {
                            break;
                        }
                    }

                    if let Some((32, cx)) = self.int_k(x) {
                        let target = if (cx as u32) <= limit { x } else { limit_v };
                        repl[id as usize] = Some(target);
                        any_repl = true;
                        round_changed = true;
                    } else if self.known_u32_max(x, 8).is_some_and(|m| m <= limit) {
                        // Also catches `UMin(UMin(y, a), b)` with `a <= b` since
                        // `known_u32_max(UMin(y, a), 8) <= a <= b`.
                        repl[id as usize] = Some(x);
                        any_repl = true;
                        round_changed = true;
                    } else if peeled {
                        if let Op::Call(_, args) = &mut self.insts[id as usize].op {
                            if const_is_lhs {
                                args[2] = x;
                            } else {
                                args[1] = x;
                            }
                            round_changed = true;
                        }
                    }
                }
            }

            if any_repl {
                for (b, blk) in self.blocks.iter().enumerate() {
                    if !reached[b] {
                        continue;
                    }
                    for &id in blk.phis.iter().chain(&blk.body) {
                        map_operands(&mut self.insts[id as usize].op, |v| resolve(&repl, v));
                    }
                }
                for md in &mut self.mds {
                    if let MdDef::Value(_, v) = md {
                        *v = resolve(&repl, *v);
                    }
                }
            }

            if !round_changed {
                break;
            }
            any_changed = true;
        }
        any_changed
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
        let k4 = k.m.i32(4);
        let more = k.m.cmp(head, pred::IULT, next_idx, k4);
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
        let k4 = k.m.i32(4);
        let more = k.m.cmp(head, pred::IULT, next_idx, k4);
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
        let k4 = k.m.i32(4);
        let more = k.m.cmp(head, pred::IULT, next_idx, k4);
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
                assert!(m.fuse_raw_loads(&m.effects(), Some(LIMITS), false));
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

    #[test]
    fn t254_fixed_read_singleton_mismatches_alias_stores_and_uniform_atomics() {
        use crate::emit::shader::{MEMORY_PAGES, SLOT_FAULTS, SLOT_MEMORY};

        let make_raw_load_pair = |lower: u32,
                                  upper: u32,
                                  space: u32,
                                  class: u8,
                                  index: Option<u32>,
                                  non_uniform: bool,
                                  props: [u32; 2],
                                  bounded_offset: bool,
                                  store_slot: u8|
         -> usize {
            let mut s = Shader::new(false);
            s.threads = Some([32, 1, 1]);
            let b = s.entry;
            let b2 = s.m.new_block();
            let (z, k3, k4, undef, mask3) = (
                s.m.i32(0),
                s.m.i32(3),
                s.m.i32(4),
                s.m.undef(s.t.i32),
                s.m.i8(3),
            );
            let tid = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[z]);
            let off = if bounded_offset {
                let last = s.m.i32(MEMORY_PAGES - 1);
                let page = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[tid, last]);
                s.m.bin(b, Bin::Shl, page, k3)
            } else {
                tid
            };
            let (c_lo, c_hi, c_sp, c_cl) = (
                s.m.i32(lower),
                s.m.i32(upper),
                s.m.i32(space),
                s.m.i8(class),
            );
            let bind = s.m.aggregate(s.t.bind, &[c_lo, c_hi, c_sp, c_cl]);
            let idx = index.map_or(tid, |k| s.m.i32(k));
            let nu = s.m.bool(non_uniform);
            let h = s.op(
                b,
                "createHandleFromBinding",
                Attr::ReadNone,
                s.t.handle,
                217,
                &[bind, idx, nu],
            );
            let h = s.annotate(b, h, props[0], props[1]);
            let l1 = s.op(
                b,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                s.t.res_ret,
                139,
                &[h, off, undef, mask3, k4],
            );
            let e1 = s.m.extract(b, l1, 0);
            let v1 = s.m.cast(b, Cast::Bitcast, e1, s.t.i32);
            // Intervening unrelated UAV store (or fault UAV store u254).
            let uav = s.root_uav_handle(store_slot);
            let mask1 = s.m.i8(1);
            s.op(
                b,
                "rawBufferStore.i32",
                Attr::NoUnwind,
                s.t.void,
                140,
                &[uav, z, undef, v1, undef, undef, undef, mask1, k4],
            );
            s.m.terminate(b, Term::Br(b2));
            let l2 = s.op(
                b2,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                s.t.res_ret,
                139,
                &[h, off, undef, mask3, k4],
            );
            let e2 = s.m.extract(b2, l2, 0);
            let v2 = s.m.cast(b2, Cast::Bitcast, e2, s.t.i32);
            let sum = s.m.bin(b2, Bin::Add, v1, v2);
            s.op(
                b2,
                "rawBufferStore.i32",
                Attr::NoUnwind,
                s.t.void,
                140,
                &[uav, k4, undef, sum, undef, undef, undef, mask1, k4],
            );
            s.m.terminate(b2, Term::Ret);
            s.m.optimise(FIXED | REUSE | FOLD | DEAD);
            raw_loads_in(&s.m, b).len() + raw_loads_in(&s.m, b2).len()
        };

        let m = u32::from(SLOT_MEMORY);
        // Valid singleton t254 raw SRV directory read IS reused across unrelated title UAV and fault UAV stores.
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 0, Some(m), false, [11, 0], true, 0), 1);
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 0, Some(m), false, [11, 0], true, SLOT_FAULTS), 1);

        // Mismatched class (UAV=1), space (0), range ([254, 255]), index (0 or dynamic),
        // non-uniform (true), non-raw annotation ({10, 0}), or unbounded offset MUST NOT reuse across stores.
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 1, Some(m), false, [11, 0], true, 0), 2);
        assert_eq!(make_raw_load_pair(m, m, 0, 0, Some(m), false, [11, 0], true, 0), 2);
        assert_eq!(make_raw_load_pair(m, m + 1, ROOT_CBV_SPACE, 0, Some(m), false, [11, 0], true, 0), 2);
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 0, Some(0), false, [11, 0], true, 0), 2);
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 0, None, false, [11, 0], true, 0), 2);
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 0, Some(m), true, [11, 0], true, 0), 2);
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 0, Some(m), false, [10, 0], true, 0), 2);
        assert_eq!(make_raw_load_pair(m, m, ROOT_CBV_SPACE, 0, Some(m), false, [11, 0], false, 0), 2);

        // Alias store to writable heap buffer MUST NOT reuse across stores.
        {
            let mut s = Shader::new(false);
            let b = s.entry;
            let (z, k4, undef, mask1) = (s.m.i32(0), s.m.i32(4), s.m.undef(s.t.i32), s.m.i8(1));
            let h_uav = s.heap_handle(b, z, false, false, (0x100b, 0));
            let l1 = s.op(b, "rawBufferLoad.i32", Attr::ReadOnly, s.t.res_ret, 139, &[h_uav, z, undef, mask1, k4]);
            let v1 = s.m.extract(b, l1, 0);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[h_uav, z, undef, k4, undef, undef, undef, mask1, k4]);
            let l2 = s.op(b, "rawBufferLoad.i32", Attr::ReadOnly, s.t.res_ret, 139, &[h_uav, z, undef, mask1, k4]);
            let v2 = s.m.extract(b, l2, 0);
            let sum = s.m.bin(b, Bin::Add, v1, v2);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[h_uav, k4, undef, sum, undef, undef, undef, mask1, k4]);
            s.m.terminate(b, Term::Ret);
            s.m.optimise(FIXED | LOADS | REUSE | FOLD | DEAD);
            assert_eq!(raw_loads_in(&s.m, b).len(), 2, "heap alias load across store must not CSE");
        }

        // Uniform atomic reduction MUST stay untouched by t254 loads (even at uniform offset 0).
        {
            let mut s = Shader::new(false);
            s.threads = Some([32, 1, 1]);
            let b = s.entry;
            let (z, k1, k4, undef, mask1) = (s.m.i32(0), s.m.i32(1), s.m.i32(4), s.m.undef(s.t.i32), s.m.i8(1));
            let dir = s.root_srv_handle(SLOT_MEMORY);
            let entry = s.op(b, "rawBufferLoad.i32", Attr::ReadOnly, s.t.res_ret, 139, &[dir, z, undef, mask1, k4]);
            let addr = s.m.extract(b, entry, 0);
            let uav = s.root_uav_handle(0);
            s.op(b, "atomicBinOp.i32", Attr::NoUnwind, s.t.i32, 78, &[uav, z, addr, undef, undef, k1]);
            s.m.terminate(b, Term::Ret);
            assert!(
                !s.m.reduce_uniform_atomic_adds([32, 1, 1]),
                "t254 load must NEVER feed uniform atomic add reduction"
            );
        }
    }

    #[test]
    fn guarded_facts_select_chains_phi_dominance_poison_and_boundaries() {
        let count_selects_all = |m: &Module| -> usize {
            m.blocks
                .iter()
                .flat_map(|b| &b.body)
                .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
                .count()
        };

        // 1. Nested select chain unwraps when inner select is only demanded under matching guard.
        {
            let Kit { mut m, b, reads, writes } = kit();
            let (z, k1, k2, k3) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3));
            let r0 = m.call(b, reads, vec![z, k1]);
            let x = m.call(b, reads, vec![z, k2]);
            let y = m.call(b, reads, vec![z, k3]);
            let g = m.cmp(b, pred::NE, r0, z);
            let inner = m.select(b, g, x, y);
            let outer = m.select(b, g, inner, k3);
            m.call(b, writes, vec![outer, z]);
            m.terminate(b, Term::Ret);
            m.optimise(FOLD | DEAD);
            assert_eq!(count_selects_all(&m), 1, "inner select must unwrap into x");
        }

        // 2. Mixed-user intersection: select used under `g` AND unguarded MUST NOT unwrap.
        {
            let Kit { mut m, b, reads, writes } = kit();
            let (z, k1, k2, k3) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3));
            let r0 = m.call(b, reads, vec![z, k1]);
            let x = m.call(b, reads, vec![z, k2]);
            let y = m.call(b, reads, vec![z, k3]);
            let g = m.cmp(b, pred::NE, r0, z);
            let shared = m.select(b, g, x, y);
            let outer = m.select(b, g, shared, k3);
            m.call(b, writes, vec![outer, shared]);
            m.terminate(b, Term::Ret);
            m.optimise(FOLD | DEAD);
            assert_eq!(count_selects_all(&m), 2, "mixed-user select must stay intact");
        }

        // 3. Strict PHI dominance: header condition `c` defined in same block as PHI `p`
        //    must NOT unwrap back-edge `select(c, a, b)`.
        {
            let Kit { mut m, b, reads, writes } = kit();
            let i32t = m.int(32);
            let (z, k1, k2, k3) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3));
            let init_v = m.call(b, reads, vec![z, k1]);
            let a = m.call(b, reads, vec![z, k2]);
            let b_val = m.call(b, reads, vec![z, k3]);
            let head = m.new_block();
            let latch = m.new_block();
            let exit = m.new_block();
            m.terminate(b, Term::Br(head));
            let p = m.phi(head, i32t);
            let step = m.call(head, reads, vec![k1, z]);
            let c = m.cmp(head, pred::NE, step, z);
            m.terminate(head, Term::CondBr(c, latch, exit));
            let v = m.select(latch, c, a, b_val);
            m.terminate(latch, Term::Br(head));
            m.set_phi(p, vec![(init_v, b), (v, latch)]);
            let out = m.select(exit, c, p, k3);
            m.call(exit, writes, vec![out, z]);
            m.terminate(exit, Term::Ret);
            m.optimise(FOLD | DEAD);
            let V::Inst(pid) = p else { unreachable!() };
            let Op::Phi(inc) = &m.insts[pid as usize].op else { panic!() };
            assert!(
                inc.iter().any(|&(val, from)| from == latch && val == v),
                "same-block header condition must not unwrap back-edge select"
            );
        }

        // 4. Astra poison fix (`guarded_facts.rs:287-288`): eager `and(g, rhs)` MUST NOT
        //    unwrap selects when `rhs` depends on `Op::Load`, an `Effect::Reads` call,
        //    integer shift, or `FpToSi` (false `g` cannot hide poison in `rhs`).
        for kind in 0..4u8 {
            let Kit { mut m, b, reads, writes } = kit();
            let (i32t, f32t) = (m.int(32), m.float());
            let (z, k1, k2) = (m.i32(0), m.i32(1), m.i32(2));
            let r0 = m.call(b, reads, vec![z, k1]);
            let g = m.cmp(b, pred::NE, r0, z);
            let leaf = match kind {
                0 => {
                    let arr = m.array(4, i32t);
                    let glb = m.global("lds_leaf", arr, 3);
                    let ptr = m.element(b, glb, z);
                    m.load(b, ptr)
                }
                _ => m.call(b, reads, vec![z, k2]),
            };
            let rhs = match kind {
                0 | 1 => {
                    let inner = m.select(b, g, leaf, z);
                    m.cmp(b, pred::NE, inner, z)
                }
                2 => {
                    let inner = m.select(b, g, leaf, z);
                    let shifted = m.bin(b, Bin::Shl, k1, inner);
                    m.cmp(b, pred::NE, shifted, z)
                }
                _ => {
                    let xf = m.cast(b, Cast::Bitcast, leaf, f32t);
                    let zf = m.f32(0.0f32.to_bits());
                    let inner = m.select(b, g, xf, zf);
                    let conv = m.cast(b, Cast::FpToSi, inner, i32t);
                    m.cmp(b, pred::NE, conv, z)
                }
            };
            let cond = m.bin(b, Bin::And, g, rhs);
            let (tb, fb) = (m.new_block(), m.new_block());
            m.terminate(b, Term::CondBr(cond, tb, fb));
            m.call(tb, writes, vec![k1, z]);
            m.terminate(tb, Term::Ret);
            m.call(fb, writes, vec![z, z]);
            m.terminate(fb, Term::Ret);
            m.optimise(FOLD | DEAD);
            assert_eq!(
                count_selects_all(&m),
                1,
                "kind={kind}: eager `and` must NOT unwrap select over unproved/poison leaf"
            );
        }

        // 5. Wave and screen-derivative boundaries MUST block demand propagation.
        for is_deriv in [false, true] {
            let Kit { mut m, b, reads, writes } = kit();
            let i32t = m.int(32);
            let (z, k1, k2, k3) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3));
            let r0 = m.call(b, reads, vec![z, k1]);
            let x = m.call(b, reads, vec![z, k2]);
            let y = m.call(b, reads, vec![z, k3]);
            let g = m.cmp(b, pred::NE, r0, z);
            let inner = m.select(b, g, x, y);
            let crossed = if is_deriv {
                let ft = m.func_ty(i32t, vec![i32t, i32t]);
                let d_fn = m.function("dx.op.unary.f32", ft, Some(Attr::ReadNone), false);
                let op83 = m.i32(83); // DerivCoarseX
                m.call(b, d_fn, vec![op83, inner])
            } else {
                let ft = m.func_ty(i32t, vec![i32t, i32t]);
                let w_fn = m.function("dx.op.waveReadLaneFirst.i32", ft, Some(Attr::NoUnwind), false);
                let op118 = m.i32(118);
                m.call(b, w_fn, vec![op118, inner])
            };
            let outer = m.select(b, g, crossed, k3);
            m.call(b, writes, vec![outer, z]);
            m.terminate(b, Term::Ret);
            m.optimise(FOLD | DEAD);
            assert_eq!(
                count_selects_all(&m),
                2,
                "is_deriv={is_deriv}: wave/derivative call must block guarded demand propagation"
            );
        }
    }

    #[test]
    fn raw_load_prefix_shrink_live_dead_status_malformed_no_rebase_and_fuse_order() {
        let mask_and_off = |m: &Module, v: V| -> (u64, V) {
            let V::Inst(id) = v else { panic!("expected inst") };
            let Op::Call(_, args) = &m.insts[id as usize].op else { panic!("expected call") };
            (m.int_k(args[4]).unwrap().1, args[2])
        };

        // 1. Live/dead extracts, status bit refusal, aggregate refusal, malformed mask refusal,
        //    and single non-zero lane MUST NOT rebase (keeps byte offset + prefix mask 7).
        {
            let mut s = Shader::new(false);
            let b = s.entry;
            let h = s.root_srv_handle(SLOT_TABLES);
            let uav = s.root_uav_handle(0);
            let (off0, off16, off32, off48, off64, off80, undef, k4) = (
                s.m.i32(0),
                s.m.i32(16),
                s.m.i32(32),
                s.m.i32(48),
                s.m.i32(64),
                s.m.i32(80),
                s.m.undef(s.t.i32),
                s.m.i32(4),
            );
            let m15 = s.m.i8(15);
            let m_bad = s.m.i8(6); // malformed non-prefix mask 0b0110
            let m1 = s.m.i8(1);

            // A: live lane 0 + dead extract of lane 3 -> shrinks to mask 1, dead extract dropped.
            let r_a = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off0, undef, m15, k4]);
            let orig_off_a = mask_and_off(&s.m, r_a).1;
            let xa = s.m.extract(b, r_a, 0);
            let _dead_a3 = s.m.extract(b, r_a, 3);

            // B: single non-zero lane 2 at offset 16 -> shrinks to prefix mask 7, MUST NOT rebase!
            let r_b = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off16, undef, m15, k4]);
            let orig_off_b = mask_and_off(&s.m, r_b).1;
            let xb = s.m.extract(b, r_b, 2);

            // C: lane 4 residency status used -> must stay mask 15.
            let r_c = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off32, undef, m15, k4]);
            let orig_off_c = mask_and_off(&s.m, r_c).1;
            let xc = s.m.extract(b, r_c, 0);
            let st_raw = s.m.extract(b, r_c, 4);
            let st_c = s.m.cast(b, Cast::Bitcast, st_raw, s.t.f32);

            // D: aggregate use via Select -> must stay mask 15.
            let r_d = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off48, undef, m15, k4]);
            let orig_off_d = mask_and_off(&s.m, r_d).1;
            let r_d2 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off64, undef, m15, k4]);
            let tid = s.op(b, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[off0]);
            let cond = s.m.cmp(b, pred::NE, tid, off0);
            let picked = s.m.select(b, cond, r_d, r_d2);
            let xd = s.m.extract(b, picked, 0);

            // E: malformed mask 6 (0b0110) -> must stay untouched (6).
            let r_e = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off80, undef, m_bad, k4]);
            let orig_off_e = mask_and_off(&s.m, r_e).1;
            let xe = s.m.extract(b, r_e, 1);

            let s1 = s.m.bin(b, Bin::Add, xa, xb);
            let s2 = s.m.bin(b, Bin::Add, xc, st_c);
            let s3 = s.m.bin(b, Bin::Add, xd, xe);
            let s12 = s.m.bin(b, Bin::Add, s1, s2);
            let tot = s.m.bin(b, Bin::Add, s12, s3);
            let out = s.m.cast(b, Cast::Bitcast, tot, s.t.i32);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, off0, undef, out, undef, undef, undef, m1, k4]);
            s.m.terminate(b, Term::Ret);

            s.m.optimise(ALL);

            assert_eq!(mask_and_off(&s.m, r_a), (1, orig_off_a), "live lane 0 shrinks to mask 1");
            assert_eq!(mask_and_off(&s.m, r_b), (7, orig_off_b), "single lane 2 shrinks to prefix 7 with identical offset (NO rebase)");
            let V::Inst(xb_id) = xb else { panic!() };
            assert!(matches!(s.m.insts[xb_id as usize].op, Op::Extract(_, 2)), "extract lane 2 must stay 2 (NO rebase)");
            assert_eq!(mask_and_off(&s.m, r_c), (15, orig_off_c), "status bit lane 4 must keep mask 15");
            assert_eq!(mask_and_off(&s.m, r_d), (15, orig_off_d), "aggregate use must keep mask 15");
            assert_eq!(mask_and_off(&s.m, r_e), (6, orig_off_e), "malformed mask must not be rewritten");
        }

        // 2. Fusion ordering: mask=15 with only lane 0 live shrinks to mask=1 BEFORE RAW_FUSE,
        //    enabling fusion with adjacent off=4 mask=1 into a single off=0 mask=3 load!
        {
            let mut s = Shader::new(false);
            let b = s.entry;
            let h = s.root_srv_handle(SLOT_TABLES);
            let uav = s.root_uav_handle(0);
            let (off0, off4, undef, k4, m15, m1) = (
                s.m.i32(0),
                s.m.i32(4),
                s.m.undef(s.t.i32),
                s.m.i32(4),
                s.m.i8(15),
                s.m.i8(1),
            );
            let l0 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off0, undef, m15, k4]);
            let x0 = s.m.extract(b, l0, 0);
            let l1 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, off4, undef, m1, k4]);
            let x1 = s.m.extract(b, l1, 0);
            let sum_f = s.m.bin(b, Bin::Add, x0, x1);
            let sum = s.m.cast(b, Cast::Bitcast, sum_f, s.t.i32);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, off0, undef, sum, undef, undef, undef, m1, k4]);
            s.m.terminate(b, Term::Ret);

            s.m.optimise(MODULE | RAW_FUSE);
            let loads = raw_loads_in(&s.m, b);
            assert_eq!(loads.len(), 1, "shrunk mask=15 -> 1 must fuse with adjacent off=4 mask=1");
            assert_eq!(loads[0].1, 3, "fused rawBufferLoad must have mask 3");
            assert_eq!(loads[0].2, 4, "fused rawBufferLoad must have align 4");
        }
    }

    fn count_umin_calls(m: &Module) -> usize {
        let mut n = 0usize;
        for blk in &m.blocks {
            for &id in &blk.body {
                if let Op::Call(f, args) = &m.insts[id as usize].op
                    && m.match_umin_args(*f, args).is_some()
                {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn umin_fold_eliminates_nested_and_bounded_umins_post_raw_fuse() {
        assert_eq!((MODULE | ALL) & UMIN_FOLD, 0, "UMIN_FOLD must stay outside MODULE and ALL");

        let build = || {
            let mut k = raw_fuse_kit();
            let uav_h = k.h_b;
            let zero = k.m.i32(0);
            let raw_in = k.raw_i32(uav_h, zero, 1);
            let x = k.m.extract(k.b, raw_in, 0);

            // 1. Nested UMin(UMin(x, 2_097_151), 1_703_934) -> single UMin(x, 1_703_934).
            let c_heap = k.m.i32(2_097_151);
            let c_title = k.m.i32(1_703_934);
            let u1_in = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, x, c_heap]);
            let u1_out = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, u1_in, c_title]);

            // 2. Reverse nested UMin(UMin(x, 1_703_934), 2_097_151) -> UMin(x, 1_703_934) (outer dropped).
            let u2_in = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, x, c_title]);
            let u2_out = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, u2_in, c_heap]);

            // 3. Bounded metadata shift: UMin(shl(UMin(x, 2_097_151), 2), 0x7FFF_FFC0) -> shl(...) (outer dropped).
            let k2 = k.m.i32(2);
            let c_raw = k.m.i32(0x7FFF_FFC0);
            let u3_slot = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, x, c_heap]);
            let u3_shl = k.m.bin(k.b, Bin::Shl, u3_slot, k2);
            let u3_out = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, u3_shl, c_raw]);

            // 4. Active clamp UMin(x, 100) must remain intact.
            let c100 = k.m.i32(100);
            let u4_active = k.m.call(k.b, k.f_bin_i32, vec![k.op_umin, x, c100]);

            let s1 = k.m.bin(k.b, Bin::Xor, u1_out, u2_out);
            let s2 = k.m.bin(k.b, Bin::Xor, u3_out, u4_active);
            let tot = k.m.bin(k.b, Bin::Xor, s1, s2);
            k.m.call(k.b, k.f_sink, vec![tot]);
            k.m.terminate(k.b, Term::Ret);
            k
        };

        let mut baseline = build();
        baseline.m.optimise(ALL);
        let base_umins = count_umin_calls(&baseline.m);

        let mut k = build();
        k.m.optimise(ALL | UMIN_FOLD);
        let folded_umins = count_umin_calls(&k.m);
        // Remaining UMin calls: UMin(x, 1_703_934) (2 copies or CSE'd to 1), UMin(x, 2_097_151) for shl, UMin(x, 100).
        assert!(
            folded_umins < base_umins,
            "UMIN_FOLD must remove nested and bounded UMin clamps: base={base_umins} folded={folded_umins}"
        );
        // Specifically verify the 0x7FFF_FFC0 clamp on `shl(UMin(x, 2_097_151), 2)` is gone.
        let has_raw_clamp = k.m.blocks.iter().flat_map(|b| &b.body).any(|&id| {
            matches!(&k.m.insts[id as usize].op, Op::Call(f, args) if k.m.match_umin_const(*f, args).is_some_and(|(_, lim)| lim == 0x7FFF_FFC0))
        });
        assert!(!has_raw_clamp, "bounded 0x7FFF_FFC0 clamp on shl(UMin(x, 2097151), 2) must be folded away");
        // Active UMin(x, 100) must still be present.
        let has_active_100 = k.m.blocks.iter().flat_map(|b| &b.body).any(|&id| {
            matches!(&k.m.insts[id as usize].op, Op::Call(f, args) if k.m.match_umin_const(*f, args).is_some_and(|(_, lim)| lim == 100))
        });
        assert!(has_active_100, "active UMin(x, 100) clamp must be preserved");
        k.m.write();
    }

    #[test]
    fn umin_fold_preserves_raw_bias_max_capped_at_during_raw_fuse() {
        // `shifted_reads(mixed, 4)` relies on `raw_bias_max()` matching `capped_at()`
        // on the heap handle index (including nested `UMin(UMin(x, title), heap)` when
        // `mixed == false`) and the `SLOT_SHIFTS` `t253` index during `fuse_raw_loads()`.
        // Enabling `UMIN_FOLD` alongside `RAW_FUSE | BOUNDED_BIAS` must STILL fuse all 4
        // shifted raw loads into 1 mask=15 load AND fold redundant nested/bounded UMin
        // clamps strictly AFTER `fuse_raw_loads()` completes.
        let prev_title = crate::emit::view_title_limit();
        let prev_heap = crate::emit::view_heap_limit();
        for mixed in [false, true] {
            // `biased_view` emits its own explicit `LIMITS` clamps assuming global limits are 0.
            crate::emit::set_view_title_limit(0);
            crate::emit::set_view_heap_limit(0);
            let mut without_fold = shifted_reads(mixed, 4);
            let mut with_fold = shifted_reads(mixed, 4);

            crate::emit::set_view_title_limit(LIMITS.title);
            crate::emit::set_view_heap_limit(LIMITS.heap);
            without_fold.optimise(ALL | RAW_FUSE | BOUNDED_BIAS);
            with_fold.optimise(ALL | RAW_FUSE | BOUNDED_BIAS | UMIN_FOLD);

            // Both must fuse the 4 shifted reads into 1 mask=15 load (+ root + t253 = 3 loads total).
            assert_eq!(raw_loads_in(&without_fold, 0).len(), 3, "mixed={mixed}");
            assert_eq!(raw_loads_in(&with_fold, 0).len(), 3, "mixed={mixed}");
            assert_eq!(raw_loads_in(&with_fold, 0)[2].1, 15, "mixed={mixed}: 4 shifted reads must still fuse to mask=15");
            assert!(
                count_umin_calls(&with_fold) < count_umin_calls(&without_fold),
                "mixed={mixed}: post-RAW_FUSE UMIN_FOLD must drop redundant nested/t253 UMin: without={} with={}",
                count_umin_calls(&without_fold),
                count_umin_calls(&with_fold)
            );
            with_fold.write();
        }
        crate::emit::set_view_title_limit(prev_title);
        crate::emit::set_view_heap_limit(prev_heap);
    }

    #[test]
    fn umin_fold_non_intel_immunity() {
        // Non-Intel (`intel_forms() == 0`) must NEVER trigger `UMIN_FOLD`:
        // `Shader::finish()` under `TEST_INTEL_FORMS = Some(0)` must produce 0-byte DXIL delta vs `ALL`.
        let build = |forms: u32| -> Vec<u8> {
            let prev_forms = crate::emit::lower::TEST_INTEL_FORMS.replace(Some(forms));
            let mut s = Shader::new(false);
            let b = s.entry;
            let h = s.root_srv_handle(SLOT_TABLES);
            let uav = s.root_uav_handle(0);
            let zero = s.m.i32(0);
            let undef = s.m.undef(s.t.i32);
            let k4 = s.m.i32(4);
            let m1 = s.m.i8(1);
            let r = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, zero, undef, m1, k4]);
            let xf = s.m.extract(b, r, 0);
            let x = s.m.cast(b, Cast::Bitcast, xf, s.t.i32);
            let c_heap = s.m.i32(2_097_151);
            let c_raw = s.m.i32(0x7FFF_FFC0);
            let k2 = s.m.i32(2);
            let u1 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[x, c_heap]);
            let sh = s.m.bin(b, Bin::Shl, u1, k2);
            let u2 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[sh, c_raw]);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, zero, undef, u2, undef, undef, undef, m1, k4]);
            s.m.terminate(b, Term::Ret);
            let dxil = s.finish();
            crate::emit::lower::TEST_INTEL_FORMS.set(prev_forms);
            dxil
        };

        let non_intel_dxil = build(0);
        let non_intel_other = build(crate::emit::INTEL_COMMITTED_GUARD);
        assert_eq!(
            non_intel_dxil, non_intel_other,
            "without INTEL_BOUNDED_BIAS, UMIN_FOLD must stay inactive (0-byte DXIL delta)"
        );
        if cfg!(windows) {
            let intel_dxil = build(crate::emit::INTEL_BOUNDED_BIAS);
            assert_ne!(
                non_intel_dxil, intel_dxil,
                "native Windows Intel with INTEL_BOUNDED_BIAS must activate UMIN_FOLD"
            );
        }
    }

    struct Xe2OptHostGuard {
        amd: Option<bool>,
        amd_win: Option<bool>,
        intel_win: Option<bool>,
        xe_hpg: Option<bool>,
        min_wave: Option<u32>,
        forms: Option<u32>,
        opt_bits: Option<u32>,
    }

    impl Xe2OptHostGuard {
        fn set(
            amd: bool,
            amd_win: bool,
            intel_win: bool,
            xe_hpg: bool,
            min_wave: u32,
            forms: u32,
            opt_bits: Option<u32>,
        ) -> Self {
            Self {
                amd: crate::emit::lower::TEST_HOST_AMD.replace(Some(amd)),
                amd_win: crate::emit::lower::TEST_HOST_AMD_WINDOWS.replace(Some(amd_win)),
                intel_win: crate::emit::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(intel_win)),
                xe_hpg: crate::emit::lower::TEST_HOST_INTEL_XE_HPG.replace(Some(xe_hpg)),
                min_wave: crate::emit::lower::TEST_HOST_MIN_WAVE.replace(Some(min_wave)),
                forms: crate::emit::lower::TEST_INTEL_FORMS.replace(Some(forms)),
                opt_bits: crate::emit::TEST_SHADER_OPT.replace(opt_bits),
            }
        }

        fn xe2() -> Self {
            Self::set(
                false,
                false,
                true,
                false,
                16,
                crate::emit::INTEL_WAVE16_AGNOSTIC,
                Some(ALL),
            )
        }

        fn excluded_nv() -> Self {
            Self::set(false, false, false, false, 32, 0, Some(ALL))
        }
    }

    impl Drop for Xe2OptHostGuard {
        fn drop(&mut self) {
            crate::emit::lower::TEST_HOST_AMD.set(self.amd);
            crate::emit::lower::TEST_HOST_AMD_WINDOWS.set(self.amd_win);
            crate::emit::lower::TEST_HOST_INTEL_WINDOWS.set(self.intel_win);
            crate::emit::lower::TEST_HOST_INTEL_XE_HPG.set(self.xe_hpg);
            crate::emit::lower::TEST_HOST_MIN_WAVE.set(self.min_wave);
            crate::emit::lower::TEST_INTEL_FORMS.set(self.forms);
            crate::emit::TEST_SHADER_OPT.set(self.opt_bits);
        }
    }

    #[test]
    fn zero_bits_half_and_straddle() {
        // 1. Exhaustive bit-exactness across all 65,536 16-bit half payloads in both low and high
        // positions (including all NaNs, signed zeros, subnormals, RTZ/SDWA patterns).
        for half in 0u32..=0xFFFF {
            let hi_word = (half << 16) | (half ^ 0xA55A);
            assert_eq!((hi_word >> 16) & 0xFFFF, hi_word >> 16);
            let lo_zext = u32::from(half as u16);
            assert_eq!(lo_zext & 0xFFFF, lo_zext);
        }

        // 2. Half transport IR fold: `And(LShr(x, 16), 0xFFFF)` and `And(ZExt(i16), 0xFFFF)`
        // fold away the redundant mask on Xe2, while `And(x, 0xFFFF)` (unproven high bits),
        // `And(LShr(undef, 16), 0xFFFF)` (undef), `And(LShr(x, 32), 0xFFFF)` (poison shift),
        // and handle-index cones refuse!
        let build_half_mod = |kind: &str| -> Module {
            let mut s = Shader::new(false);
            let b = s.entry;
            let h = s.root_srv_handle(SLOT_TABLES);
            let uav = s.root_uav_handle(0);
            let zero = s.m.i32(0);
            let undef = s.m.undef(s.t.i32);
            let k4 = s.m.i32(4);
            let k16 = s.m.i32(16);
            let k32 = s.m.i32(32);
            let m16 = s.m.i32(0xFFFF);
            let m1 = s.m.i8(1);
            let r = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, zero, undef, m1, k4]);
            let xf = s.m.extract(b, r, 0);
            let x = s.m.cast(b, Cast::Bitcast, xf, s.t.i32);
            let out = match kind {
                "lshr16" => {
                    let hi = s.m.bin(b, Bin::LShr, x, k16);
                    s.m.bin(b, Bin::And, hi, m16)
                }
                "lshr16_sym" => {
                    let hi = s.m.bin(b, Bin::LShr, x, k16);
                    s.m.bin(b, Bin::And, m16, hi)
                }
                "zext16" => {
                    let i16t = s.m.int(16);
                    let tr = s.m.cast(b, Cast::Trunc, x, i16t);
                    let zx = s.m.cast(b, Cast::ZExt, tr, s.t.i32);
                    s.m.bin(b, Bin::And, zx, m16)
                }
                "low_unproven" => s.m.bin(b, Bin::And, x, m16),
                "undef_lshr" => {
                    let hi = s.m.bin(b, Bin::LShr, undef, k16);
                    s.m.bin(b, Bin::And, hi, m16)
                }
                "poison_sh32" => {
                    let hi = s.m.bin(b, Bin::LShr, x, k32);
                    s.m.bin(b, Bin::And, hi, m16)
                }
                "zext_trunc_poison_sh32" => {
                    let p = s.m.bin(b, Bin::Shl, x, k32);
                    let i16t = s.m.int(16);
                    let tr = s.m.cast(b, Cast::Trunc, p, i16t);
                    let zx = s.m.cast(b, Cast::ZExt, tr, s.t.i32);
                    s.m.bin(b, Bin::And, zx, m16)
                }
                "phi_undef_lshr" => {
                    let cond = s.m.cmp(b, pred::NE, x, zero);
                    let bt = s.m.new_block();
                    let bf = s.m.new_block();
                    let bj = s.m.new_block();
                    s.m.terminate(b, Term::CondBr(cond, bt, bf));
                    s.m.terminate(bt, Term::Br(bj));
                    s.m.terminate(bf, Term::Br(bj));
                    let phi = s.m.phi(bj, s.t.i32);
                    s.m.set_phi(phi, vec![(x, bt), (undef, bf)]);
                    let hi = s.m.bin(bj, Bin::LShr, phi, k16);
                    let masked = s.m.bin(bj, Bin::And, hi, m16);
                    s.op(bj, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, zero, undef, masked, undef, undef, undef, m1, k4]);
                    s.m.terminate(bj, Term::Ret);
                    return s.m;
                }
                "handle_cone" => {
                    let hi = s.m.bin(b, Bin::LShr, x, k16);
                    let masked = s.m.bin(b, Bin::And, hi, m16);
                    let hh = s.heap_handle(b, masked, false, false, (11, 0));
                    let r2 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[hh, zero, undef, m1, k4]);
                    let f2 = s.m.extract(b, r2, 0);
                    s.m.cast(b, Cast::Bitcast, f2, s.t.i32)
                }
                "binding_handle_cone" => {
                    let hi = s.m.bin(b, Bin::LShr, x, k16);
                    let masked = s.m.bin(b, Bin::And, hi, m16);
                    let r0 = s.m.i32(0);
                    let r3 = s.m.i32(3);
                    let cls0 = s.m.i8(0);
                    let bind = s.m.aggregate(s.t.bind, &[r0, r3, zero, cls0]);
                    let no = s.m.bool(false);
                    let bh_raw = s.op(b, "createHandleFromBinding", Attr::ReadNone, s.t.handle, 217, &[bind, masked, no]);
                    let res_props = s.m.named_struct("dx.types.ResourceProperties", vec![s.t.i32, s.t.i32]);
                    let k11 = s.m.i32(11);
                    let props = s.m.aggregate(res_props, &[k11, zero]);
                    let bh = s.op(b, "annotateHandle", Attr::ReadNone, s.t.handle, 216, &[bh_raw, props]);
                    let r2 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[bh, zero, undef, m1, k4]);
                    let f2 = s.m.extract(b, r2, 0);
                    s.m.cast(b, Cast::Bitcast, f2, s.t.i32)
                }
                "defined_heap_handle_lshr16" => {
                    let hh = s.heap_handle(b, x, false, false, (11, 0));
                    let r2 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[hh, zero, undef, m1, k4]);
                    let f2 = s.m.extract(b, r2, 0);
                    let x2 = s.m.cast(b, Cast::Bitcast, f2, s.t.i32);
                    let hi = s.m.bin(b, Bin::LShr, x2, k16);
                    s.m.bin(b, Bin::And, hi, m16)
                }
                "poison_heap_handle_lshr16" => {
                    let bad_idx = s.m.bin(b, Bin::Shl, x, k32);
                    let hh = s.heap_handle(b, bad_idx, false, false, (11, 0));
                    let r2 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[hh, zero, undef, m1, k4]);
                    let f2 = s.m.extract(b, r2, 0);
                    let x2 = s.m.cast(b, Cast::Bitcast, f2, s.t.i32);
                    let hi = s.m.bin(b, Bin::LShr, x2, k16);
                    s.m.bin(b, Bin::And, hi, m16)
                }
                "poison_binding_handle_lshr16" => {
                    let bad_idx = s.m.bin(b, Bin::Shl, x, k32);
                    let r0 = s.m.i32(0);
                    let r3 = s.m.i32(3);
                    let cls0 = s.m.i8(0);
                    let bind = s.m.aggregate(s.t.bind, &[r0, r3, zero, cls0]);
                    let no = s.m.bool(false);
                    let bh_raw = s.op(b, "createHandleFromBinding", Attr::ReadNone, s.t.handle, 217, &[bind, bad_idx, no]);
                    let res_props = s.m.named_struct("dx.types.ResourceProperties", vec![s.t.i32, s.t.i32]);
                    let k11 = s.m.i32(11);
                    let props = s.m.aggregate(res_props, &[k11, zero]);
                    let bh = s.op(b, "annotateHandle", Attr::ReadNone, s.t.handle, 216, &[bh_raw, props]);
                    let r2 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[bh, zero, undef, m1, k4]);
                    let f2 = s.m.extract(b, r2, 0);
                    let x2 = s.m.cast(b, Cast::Bitcast, f2, s.t.i32);
                    let hi = s.m.bin(b, Bin::LShr, x2, k16);
                    s.m.bin(b, Bin::And, hi, m16)
                }
                _ => unreachable!(),
            };
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, zero, undef, out, undef, undef, undef, m1, k4]);
            s.m.terminate(b, Term::Ret);
            s.m
        };

        let count_and_ffff = |m: &Module| -> usize {
            m.blocks
                .iter()
                .flat_map(|blk| &blk.body)
                .filter(|&&id| match m.insts[id as usize].op {
                    Op::Bin(Bin::And, a, b) => {
                        m.int_k(a) == Some((32, 0xFFFF)) || m.int_k(b) == Some((32, 0xFFFF))
                    }
                    _ => false,
                })
                .count()
        };

        for kind in ["lshr16", "lshr16_sym", "zext16", "defined_heap_handle_lshr16"] {
            let mut xe2 = build_half_mod(kind);
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2.optimise(ALL);
            }
            let mut nv = build_half_mod(kind);
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                nv.optimise(ALL);
            }
            assert_eq!(count_and_ffff(&xe2), 0, "{kind}: Xe2 must fold redundant & 0xFFFF");
            assert_eq!(count_and_ffff(&nv), 1, "{kind}: excluded host must keep & 0xFFFF");
            xe2.write();
        }
        for kind in [
            "low_unproven",
            "undef_lshr",
            "poison_sh32",
            "zext_trunc_poison_sh32",
            "phi_undef_lshr",
            "handle_cone",
            "binding_handle_cone",
            "poison_heap_handle_lshr16",
            "poison_binding_handle_lshr16",
        ] {
            let mut xe2 = build_half_mod(kind);
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2.optimise(ALL);
            }
            let mut nv = build_half_mod(kind);
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                nv.optimise(ALL);
            }
            assert_eq!(xe2.write(), nv.write(), "{kind}: must refuse with 0-byte delta");
        }
        // Independent half-mask fold stays available under `FOLD` even when `DEAD` is off.
        {
            let mut xe2_fold = build_half_mod("lshr16");
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2_fold.optimise(FOLD);
            }
            assert_eq!(
                count_and_ffff(&xe2_fold),
                0,
                "half-mask fold must remain available under FOLD without DEAD"
            );
        }

        // 3. Short SRV straddle (`buffer_load_ushort` / `buffer_load_sshort`) across residues 0..=3,
        // signed extension, wrap, unknown bias, poison, masked poison, dead extract, status extract,
        // shared high load, UAV load, AND explicit negative test for `buffer_store_short`!
        #[derive(Clone, Copy)]
        enum ShortCase {
            SrvResidue { residue: u32, signed: bool },
            SrvUnknownBias,
            SrvPoisonByte,
            SrvMaskedPoisonByte,
            SrvDeadExtract,
            SrvStatusExtract,
            SrvSharedHigh,
            UavLoad,
            StoreShort,
        }

        let build_short_mod = |case: ShortCase| -> Module {
            let mut s = Shader::new(false);
            let b = s.entry;
            let src_idx_h = s.root_srv_handle(SLOT_TABLES);
            let srv_h = s.root_srv_handle(SLOT_SHIFTS);
            let uav_h = s.root_uav_handle(0);
            let zero = s.m.i32(0);
            let undef = s.m.undef(s.t.i32);
            let k2 = s.m.i32(2);
            let k3 = s.m.i32(3);
            let k4 = s.m.i32(4);
            let k8 = s.m.i32(8);
            let k16 = s.m.i32(16);
            let k32 = s.m.i32(32);
            let ones = s.m.i32(0xFFFF);
            let m1 = s.m.i8(1);

            // Dynamic index `idx` from root SRV t252[0].
            let ri = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[src_idx_h, zero, undef, m1, k4]);
            let rf = s.m.extract(b, ri, 0);
            let idx = s.m.cast(b, Cast::Bitcast, rf, s.t.i32);

            let byte = match case {
                ShortCase::SrvResidue { .. }
                | ShortCase::SrvDeadExtract
                | ShortCase::SrvStatusExtract
                | ShortCase::SrvSharedHigh
                | ShortCase::UavLoad
                | ShortCase::StoreShort => {
                    let res = match case {
                        ShortCase::SrvResidue { residue, .. } => residue,
                        _ => 2, // proven even!
                    };
                    let sh = s.m.bin(b, Bin::Shl, idx, k2); // 4 * idx (bit 0 and bit 1 = 0)
                    let r = s.m.i32(res);
                    s.m.bin(b, Bin::Add, sh, r)
                }
                ShortCase::SrvUnknownBias => {
                    let sh = s.m.bin(b, Bin::Shl, idx, k2);
                    // Unknown dynamic bias from t253[4]
                    let rb = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[srv_h, k4, undef, m1, k4]);
                    let bf = s.m.extract(b, rb, 0);
                    let bias = s.m.cast(b, Cast::Bitcast, bf, s.t.i32);
                    s.m.bin(b, Bin::Add, sh, bias)
                }
                ShortCase::SrvPoisonByte => {
                    let sh = s.m.bin(b, Bin::Shl, idx, k32); // poison shift >= 32!
                    s.m.bin(b, Bin::Add, sh, k2)
                }
                ShortCase::SrvMaskedPoisonByte => {
                    let sh = s.m.bin(b, Bin::Shl, idx, k32); // poison shift >= 32!
                    let even_mask = s.m.i32(0xFFFF_FFFE); // clears bit 0 syntactically, still poison!
                    s.m.bin(b, Bin::And, sh, even_mask)
                }
            };

            let within = s.m.bin(b, Bin::And, byte, k3);
            let aligned = s.m.bin(b, Bin::Sub, byte, within);
            let shift = s.m.bin(b, Bin::Shl, within, k3);
            let next = s.m.bin(b, Bin::Add, aligned, k4);
            let straddles = s.m.cmp(b, pred::EQ, within, k3);

            if matches!(case, ShortCase::StoreShort) {
                // Mirror exact `lower.rs` `buffer_store_short`: `CondBr(straddles, hi_blk, done_blk)`
                // with UAV `atomicBinOp.i32` on both `aligned` and `next`!
                let op_and = s.m.i32(1);
                let op_or = s.m.i32(2);
                let keep = s.m.i32(0xFFFF_0000);
                let set = s.m.i32(0x0000_1234);
                s.op(b, "atomicBinOp.i32", Attr::NoUnwind, s.t.i32, 78, &[uav_h, op_and, aligned, undef, undef, keep]);
                s.op(b, "atomicBinOp.i32", Attr::NoUnwind, s.t.i32, 78, &[uav_h, op_or, aligned, undef, undef, set]);
                let hi_blk = s.m.new_block();
                let done_blk = s.m.new_block();
                s.m.terminate(b, Term::CondBr(straddles, hi_blk, done_blk));
                let keep_next = s.m.i32(0xFFFF_FF00);
                let set_next = s.m.i32(0x0000_0012);
                s.op(hi_blk, "atomicBinOp.i32", Attr::NoUnwind, s.t.i32, 78, &[uav_h, op_and, next, undef, undef, keep_next]);
                s.op(hi_blk, "atomicBinOp.i32", Attr::NoUnwind, s.t.i32, 78, &[uav_h, op_or, next, undef, undef, set_next]);
                s.m.terminate(hi_blk, Term::Br(done_blk));
                s.m.terminate(done_blk, Term::Ret);
                return s.m;
            }

            let load_h = if matches!(case, ShortCase::UavLoad) { uav_h } else { srv_h };
            let r_lo = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[load_h, aligned, undef, m1, k4]);
            let low_f = s.m.extract(b, r_lo, 0);
            let low = s.m.cast(b, Cast::Bitcast, low_f, s.t.i32);
            let mut x = s.m.bin(b, Bin::LShr, low, shift);

            let r_hi = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[load_h, next, undef, m1, k4]);
            let hi_raw = s.m.extract(b, r_hi, 0);
            let hi_int = s.m.cast(b, Cast::Bitcast, hi_raw, s.t.i32);
            let hi_sh = s.m.bin(b, Bin::Shl, hi_int, k8);
            let hi_sel = s.m.select(b, straddles, hi_sh, zero);
            x = s.m.bin(b, Bin::Or, x, hi_sel);
            x = s.m.bin(b, Bin::And, x, ones);
            if matches!(case, ShortCase::SrvResidue { signed: true, .. }) {
                x = s.m.bin(b, Bin::Shl, x, k16);
                x = s.m.bin(b, Bin::AShr, x, k16);
            }
            if matches!(case, ShortCase::SrvStatusExtract) {
                let st = s.m.extract(b, r_hi, 4);
                x = s.m.bin(b, Bin::Or, x, st);
            }
            if matches!(case, ShortCase::SrvSharedHigh) {
                let extra_f = s.m.extract(b, r_hi, 0);
                let extra = s.m.cast(b, Cast::Bitcast, extra_f, s.t.i32);
                s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav_h, k4, undef, extra, undef, undef, undef, m1, k4]);
            }
            let store_val = if matches!(case, ShortCase::SrvDeadExtract) { idx } else { x };
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav_h, zero, undef, store_val, undef, undef, undef, m1, k4]);
            s.m.terminate(b, Term::Ret);
            s.m
        };

        // Residues 0, 1, 2 (both unsigned & signed): Xe2 drops the second `rawBufferLoad` completely!
        // (1 index load + 1 low load = 2 loads total vs 3 on baseline; and low load mask stays 1, NEVER widened!)
        for residue in [0u32, 1, 2] {
            for signed in [false, true] {
                let mut xe2 = build_short_mod(ShortCase::SrvResidue { residue, signed });
                {
                    let _g = Xe2OptHostGuard::xe2();
                    xe2.optimise(ALL | RAW_FUSE);
                }
                let mut nv = build_short_mod(ShortCase::SrvResidue { residue, signed });
                {
                    let _g = Xe2OptHostGuard::excluded_nv();
                    nv.optimise(ALL | RAW_FUSE);
                }
                let xe2_loads = raw_loads_in(&xe2, 0);
                let nv_loads = raw_loads_in(&nv, 0);
                assert_eq!(
                    xe2_loads.len(),
                    2,
                    "residue={residue} signed={signed}: Xe2 must drop dead high load (expected 2 loads: idx + low)"
                );
                assert_eq!(
                    xe2_loads[1].1, 1,
                    "residue={residue} signed={signed}: low load mask must stay 1 (never widened)"
                );
                assert!(
                    nv_loads.len() == 3 || nv_loads[1].1 > 1,
                    "baseline should still carry the high load"
                );
                xe2.write();
            }
        }

        // Residue 3, unknown bias, poison byte, masked poison byte, status extract, shared high
        // load, UAV load, and CRITICAL `buffer_store_short`: ALL MUST REFUSE with 0-byte delta!
        for (label, case) in [
            ("residue 3", ShortCase::SrvResidue { residue: 3, signed: false }),
            ("unknown bias", ShortCase::SrvUnknownBias),
            ("poison shift", ShortCase::SrvPoisonByte),
            ("masked poison shift", ShortCase::SrvMaskedPoisonByte),
            ("status extract", ShortCase::SrvStatusExtract),
            ("shared high load", ShortCase::SrvSharedHigh),
            ("UAV load", ShortCase::UavLoad),
            ("buffer_store_short", ShortCase::StoreShort),
        ] {
            let mut xe2 = build_short_mod(case);
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2.optimise(ALL);
            }
            let mut nv = build_short_mod(case);
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                nv.optimise(ALL);
            }
            assert_eq!(
                xe2.write(),
                nv.write(),
                "zero_bits_half_and_straddle must refuse {label} with 0-byte delta"
            );
        }

        // P1-F: `FOLD | RAW_FUSE` without `DEAD` must NOT rewrite short-SRV straddle or silently
        // run DCE, and reachable dead extracts must NOT qualify for straddle deletion!
        {
            let mut xe2_nodead = build_short_mod(ShortCase::SrvResidue { residue: 2, signed: false });
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2_nodead.optimise(FOLD | RAW_FUSE);
            }
            let mut nv_nodead = build_short_mod(ShortCase::SrvResidue { residue: 2, signed: false });
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                nv_nodead.optimise(FOLD | RAW_FUSE);
            }
            assert_eq!(
                xe2_nodead.write(),
                nv_nodead.write(),
                "FOLD | RAW_FUSE without DEAD must refuse short-SRV straddle deletion"
            );
            // Reachable dead extract: direct `fold_known_zero_xe2(..., true)` before DCE must refuse.
            let mut dead_m = build_short_mod(ShortCase::SrvDeadExtract);
            let effects = dead_m.effects();
            let changed = {
                let _g = Xe2OptHostGuard::xe2();
                dead_m.fold_known_zero_xe2(&effects, true)
            };
            assert!(
                !changed,
                "reachable dead short-SRV extract must not qualify for straddle deletion"
            );
        }

        // 4. Excluded-host 0-byte identity across Alchemist, NVIDIA, AMD Wave64, Wine,
        // unknown capabilities, and FOLD=0.
        let base_bytes = {
            let mut m = build_short_mod(ShortCase::SrvResidue { residue: 2, signed: false });
            let _g = Xe2OptHostGuard::excluded_nv();
            m.optimise(ALL);
            m.write()
        };
        for &(label, amd, amd_w, intel_w, xe_hpg, min_w, forms) in &[
            ("Alchemist xe_hpg", false, false, true, true, 8, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("AMD Wave64", true, true, false, false, 32, 0),
            ("Wine", false, false, false, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("Unknown min_wave=0", false, false, true, false, 0, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("AMD veto", true, true, true, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC),
        ] {
            let mut m = build_short_mod(ShortCase::SrvResidue { residue: 2, signed: false });
            let _g = Xe2OptHostGuard::set(amd, amd_w, intel_w, xe_hpg, min_w, forms, Some(ALL));
            m.optimise(ALL);
            assert_eq!(m.write(), base_bytes, "S1.5 excluded-host 0-byte identity failed for {label}");
        }
        // FOLD=0 on Xe2 must match FOLD=0 on excluded host byte-for-byte.
        let xe2_no_fold = {
            let mut m = build_short_mod(ShortCase::SrvResidue { residue: 2, signed: false });
            let _g = Xe2OptHostGuard::set(
                false, false, true, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC, Some(0),
            );
            m.optimise(ALL & !FOLD);
            m.write()
        };
        let nv_no_fold = {
            let mut m = build_short_mod(ShortCase::SrvResidue { residue: 2, signed: false });
            let _g = Xe2OptHostGuard::set(false, false, false, false, 32, 0, Some(0));
            m.optimise(ALL & !FOLD);
            m.write()
        };
        assert_eq!(xe2_no_fold, nv_no_fold, "S1.5 FOLD=0 0-byte identity");
    }

    /// Thread-safe variant of `biased_view` that builds `createHandleFromHeap` + `annotateHandle`
    /// with explicit `LIMITS.heap` without reading the process-global `VIEW_LIMIT` atomic, so
    /// parallel test runs cannot race with tests that temporarily mutate `set_view_heap_limit`.
    fn biased_view_isolated(mixed: bool) -> (Shader, V, V) {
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
        let no = s.m.bool(false);
        let raw_h = s.op(b, "createHandleFromHeap", Attr::ReadNone, s.t.handle, 218, &[heap, no, no]);
        let res_props = s.m.named_struct("dx.types.ResourceProperties", vec![s.t.i32, s.t.i32]);
        let k11 = s.m.i32(11);
        let props = s.m.aggregate(res_props, &[k11, zero]);
        let h = s.op(b, "annotateHandle", Attr::ReadNone, s.t.handle, 216, &[raw_h, props]);
        let shifts = s.root_srv_handle(SLOT_SHIFTS);
        let index = capped(&mut s, word, crate::emit::shader::SLOT_STRIDES_COUNT - 1);
        let byte = s.m.bin(b, Bin::Shl, index, two);
        let shift = dword(&mut s, shifts, byte);
        let bias = fed.map_or(shift, |(tag, offset)| s.m.select(b, tag, offset, shift));
        (s, h, bias)
    }

    #[test]
    fn raw_dynamic_pair_once() {
        // Exact arithmetic check across all raw biases {0, 4, 8, 12} up to threshold `0x7fffffc0 - 16`.
        for &bias in &[0u32, 4, 8, 12] {
            for &a in &[0u32, 4, 100, 0x7FFF_FFA8, 0x7FFF_FFB0] {
                assert_eq!(a & 3, 0);
                let s1 = a.checked_add(bias).unwrap();
                let a2 = a.checked_add(4).unwrap();
                let s2 = a2.checked_add(bias).unwrap();
                assert!(s1 <= 0x7FFF_FFC0);
                assert!(s2 <= 0x7FFF_FFC0);
                assert_eq!(s2, s1 + 4);
                assert!(u64::from(s2) + 4 <= u64::from(u32::MAX));
            }
        }

        // Helper: builds a direct-raw-heap dynamic biased pair `(A, A + 4)` with configurable
        // base bound, alignment, bias mode, handle, intervening ops, status, and generic overlap.
        #[derive(Clone, Copy)]
        enum DynPairCase {
            AtThreshold,          // max(A) = 0x7fffffc0 - 16 (ACCEPTED -> mask 3)
            OverThresholdPlus4,   // max(A) = 0x7fffffc0 - 12 (REJECTED)
            IndexTimesStride12,   // UMin(idx, 1000) * 12 (ACCEPTED -> mask 3)
            MixedTableBias,       // biased_view(true) Op::Select bias (REJECTED)
            Sentinel0x80,         // SHIFT_STRUCTURE 0x80 constant bias (REJECTED)
            UnalignedA,           // UMin(idx, 1000) not dword-aligned (REJECTED)
            UnboundedA,           // idx << 2 with no upper bound (REJECTED)
            DifferentHandles,     // h1 vs h2 (REJECTED)
            Gap8Bytes,            // A and A + 8 (non-adjacent -> REJECTED)
            StatusExtract,        // extract(r2, 4) residency status (REJECTED)
            InterveningWrite,     // rawBufferStore between load1 and load2 (REJECTED)
            InterveningBarrier,   // barrier between load1 and load2 (REJECTED)
            InterveningSend,      // unrelated rawBufferLoad between load1 and load2 (REJECTED)
            EarlyConsumer,          // xor(x1, 7) between load1 and load2 (REJECTED)
            EarlyConsumerAfterLoad2,// xor(x1, 7) between load2 and extract2 (P1-H REJECTED)
            Ext2MixedDirectAndBitcast, // extract2 has BOTH live direct user AND later local bitcast (P1-H REJECTED)
            Ext1MixedDirectAndBitcast, // extract1 has BOTH live local bitcast AND live direct user (P1-H REJECTED)
            DeadSecondExtract,      // extract(r2, 0) reachable but discarded (P1-F REJECTED)
            SharedSecondAddr,       // Add(A, 4) also stored externally (REJECTED)
            GenericOverlap,         // constant 112/116 + dynamic A/A+4 in same block (each fuses ONCE)
        }

        let build_case = |case: DynPairCase| -> Module {
            let mixed = matches!(case, DynPairCase::MixedTableBias);
            let (mut s, h, raw_bias) = biased_view_isolated(mixed);
            let b = s.entry;
            let k2 = s.m.i32(2);
            let k4 = s.m.i32(4);
            let k8 = s.m.i32(8);
            let k12 = s.m.i32(12);
            let zero = s.m.i32(0);
            let undef = s.m.undef(s.t.i32);
            let m1 = s.m.i8(1);
            let uav = s.root_uav_handle(0);
            let idx_srv = s.root_srv_handle(1);
            let idx = dword(&mut s, idx_srv, zero);

            let bias = match case {
                DynPairCase::Sentinel0x80 => s.m.i32(crate::emit::SHIFT_STRUCTURE),
                _ => raw_bias,
            };

            let base_a = match case {
                DynPairCase::AtThreshold | DynPairCase::GenericOverlap => {
                    // max = (0x7fffffc0 - 16) = 0x7fffffb0 = 0x1fffffec << 2
                    let c = capped(&mut s, idx, 0x1FFF_FFEC);
                    s.m.bin(b, Bin::Shl, c, k2)
                }
                DynPairCase::OverThresholdPlus4 => {
                    // max = 0x7fffffb4 (+4 above threshold!)
                    let c = capped(&mut s, idx, 0x1FFF_FFED);
                    s.m.bin(b, Bin::Shl, c, k2)
                }
                DynPairCase::IndexTimesStride12 => {
                    let c = capped(&mut s, idx, 1000);
                    s.m.bin(b, Bin::Mul, c, k12)
                }
                DynPairCase::UnalignedA => capped(&mut s, idx, 1000),
                DynPairCase::UnboundedA => s.m.bin(b, Bin::Shl, idx, k2),
                _ => {
                    let c = capped(&mut s, idx, 1000);
                    s.m.bin(b, Bin::Shl, c, k2)
                }
            };

            let h2 = if matches!(case, DynPairCase::DifferentHandles) {
                s.root_srv_handle(2)
            } else {
                h
            };

            // Optional generic constant-base pair (112, 116) before dynamic pair.
            let mut acc = zero;
            if matches!(case, DynPairCase::GenericOverlap) {
                for off_c in [112u32, 116] {
                    let bk = s.m.i32(off_c);
                    let sel = guarded(&mut s, bk, bias, false);
                    let x = dword(&mut s, h, sel);
                    acc = s.m.bin(b, Bin::Xor, acc, x);
                }
            }

            // Load 1 at `A`.
            let sel1 = guarded(&mut s, base_a, bias, false);
            let r1 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, sel1, undef, m1, k4]);
            let f1 = s.m.extract(b, r1, 0);
            let x1 = s.m.cast(b, Cast::Bitcast, f1, s.t.i32);

            let mut early_val = zero;
            match case {
                DynPairCase::InterveningWrite => {
                    s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, k8, undef, zero, undef, undef, undef, m1, k4]);
                }
                DynPairCase::InterveningBarrier => {
                    let mode = s.m.i32(1);
                    s.op(b, "barrier", Attr::NoDuplicate, s.t.void, 80, &[mode]);
                }
                DynPairCase::InterveningSend => {
                    let other_srv = s.root_srv_handle(3);
                    early_val = dword(&mut s, other_srv, k4);
                }
                DynPairCase::EarlyConsumer => {
                    let k7 = s.m.i32(7);
                    early_val = s.m.bin(b, Bin::Xor, x1, k7);
                }
                _ => {}
            }

            // Load 2 at `A + 4` (or `A + 8` for gap rejection).
            let step = if matches!(case, DynPairCase::Gap8Bytes) { k8 } else { k4 };
            let a2 = s.m.bin(b, Bin::Add, base_a, step);
            let sel2 = guarded(&mut s, a2, bias, false);
            let r2 = s.op(b, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h2, sel2, undef, m1, k4]);
            if matches!(case, DynPairCase::EarlyConsumerAfterLoad2) {
                // P1-H counterexample: consumes `x1` strictly AFTER `load2` and BEFORE `extract2`!
                let k7 = s.m.i32(7);
                early_val = s.m.bin(b, Bin::Xor, x1, k7);
            }
            let f2 = s.m.extract(b, r2, 0);
            let mut x2 = if matches!(case, DynPairCase::Ext2MixedDirectAndBitcast) {
                // P1-H: `f2` has a live direct float consumer AND a later live local bitcast
                // in the same block (`dyn_use_count[f2] > 1` with a local bitcast).
                let one_f = s.m.f32(1.0f32.to_bits());
                let f2_add = s.m.bin(b, Bin::Add, f2, one_f);
                let f2_add_i = s.m.cast(b, Cast::Bitcast, f2_add, s.t.i32);
                let f2_bc_late = s.m.cast(b, Cast::Bitcast, f2, s.t.i32);
                s.m.bin(b, Bin::Xor, f2_add_i, f2_bc_late)
            } else {
                s.m.cast(b, Cast::Bitcast, f2, s.t.i32)
            };
            if matches!(case, DynPairCase::Ext1MixedDirectAndBitcast) {
                // P1-H: `f1` has a live local bitcast `x1` AND a live direct float consumer
                // after `ext2` (`dyn_use_count[f1] > 1` with a local bitcast).
                let one_f = s.m.f32(1.0f32.to_bits());
                let f1_add = s.m.bin(b, Bin::Add, f1, one_f);
                let f1_add_i = s.m.cast(b, Cast::Bitcast, f1_add, s.t.i32);
                x2 = s.m.bin(b, Bin::Xor, x2, f1_add_i);
            }
            if matches!(case, DynPairCase::StatusExtract) {
                let st = s.m.extract(b, r2, 4);
                x2 = s.m.bin(b, Bin::Or, x2, st);
            }
            if matches!(case, DynPairCase::SharedSecondAddr) {
                s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, k4, undef, a2, undef, undef, undef, m1, k4]);
            }

            let out = if matches!(case, DynPairCase::DeadSecondExtract) {
                // Keep `f2`/`x2` reachable in block 0, but discard them (store only `x1`).
                x1
            } else {
                let out = s.m.bin(b, Bin::Xor, x1, x2);
                let out = s.m.bin(b, Bin::Xor, out, early_val);
                s.m.bin(b, Bin::Xor, out, acc)
            };
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, zero, undef, out, undef, undef, undef, m1, k4]);
            s.m.terminate(b, Term::Ret);
            s.m
        };

        let run_opt = |case: DynPairCase, xe2: bool| -> Module {
            let mut m = build_case(case);
            {
                let _g = if xe2 { Xe2OptHostGuard::xe2() } else { Xe2OptHostGuard::excluded_nv() };
                m.optimise(ALL & !DEAD);
                let effects = m.effects();
                m.fuse_raw_loads(&effects, Some(LIMITS), true);
                m.optimise(DEAD);
            }
            m
        };

        // 1. Positive cases: AtThreshold (0x7fffffc0 - 16) and IndexTimesStride12 fuse to 1 mask-3 load!
        for (label, case) in [
            ("AtThreshold", DynPairCase::AtThreshold),
            ("IndexTimesStride12", DynPairCase::IndexTimesStride12),
        ] {
            let xe2 = run_opt(case, true);
            let nv = run_opt(case, false);
            let x_loads = raw_loads_in(&xe2, 0);
            let n_loads = raw_loads_in(&nv, 0);
            // Expected loads on Xe2: src, t253, idx, + 1 fused mask-3 load = 4 loads (vs 5 on NV).
            assert_eq!(x_loads.len(), 4, "{label}: expected 4 raw loads (1 fused mask-3), got {x_loads:?}");
            assert_eq!(n_loads.len(), 5, "{label}: baseline should have 5 raw loads (2 mask-1), got {n_loads:?}");
            assert_eq!(x_loads[3].1, 3, "{label}: fused load must have mask=3");
            assert_eq!(x_loads[3].2, 4, "{label}: fused load must have align=4");
            xe2.write();
        }
        // Also verify full `optimise_with_limits(ALL | RAW_FUSE | BOUNDED_BIAS, LIMITS)` runs S1.7!
        {
            let mut m = build_case(DynPairCase::AtThreshold);
            {
                let _g = Xe2OptHostGuard::xe2();
                m.optimise_with_limits(ALL | RAW_FUSE | BOUNDED_BIAS, LIMITS);
            }
            let loads = raw_loads_in(&m, 0);
            assert_eq!(loads.len(), 4, "optimise(ALL|RAW_FUSE|BOUNDED_BIAS) must fuse S1.7 pair");
            assert_eq!(loads[3].1, 3);
        }

        // 2. Generic overlap: constant 112/116 fuses to 1 mask-3 via generic buckets,
        // AND dynamic A/A+4 fuses to 1 mask-3 via S1.7 (neither double-fuses!).
        {
            let xe2 = run_opt(DynPairCase::GenericOverlap, true);
            let nv = run_opt(DynPairCase::GenericOverlap, false);
            let x_loads = raw_loads_in(&xe2, 0);
            let n_loads = raw_loads_in(&nv, 0);
            // Xe2: src, t253, idx, const-fused(mask=3), dyn-fused(mask=3) = 5 loads (vs 6 on NV).
            assert_eq!(x_loads.len(), 5, "GenericOverlap xe2 loads: {x_loads:?}");
            assert_eq!(n_loads.len(), 6, "GenericOverlap nv loads: {n_loads:?}");
            assert_eq!(x_loads.iter().filter(|l| l.1 == 3).count(), 2, "must have exactly 2 mask-3 fused loads");
            xe2.write();
        }

        // 3. Negative / rejection cases: ALL must refuse with 0-byte delta vs excluded host!
        for (label, case) in [
            ("OverThresholdPlus4", DynPairCase::OverThresholdPlus4),
            ("MixedTableBias", DynPairCase::MixedTableBias),
            ("Sentinel0x80", DynPairCase::Sentinel0x80),
            ("UnalignedA", DynPairCase::UnalignedA),
            ("UnboundedA", DynPairCase::UnboundedA),
            ("DifferentHandles", DynPairCase::DifferentHandles),
            ("Gap8Bytes", DynPairCase::Gap8Bytes),
            ("StatusExtract", DynPairCase::StatusExtract),
            ("InterveningWrite", DynPairCase::InterveningWrite),
            ("InterveningBarrier", DynPairCase::InterveningBarrier),
            ("InterveningSend", DynPairCase::InterveningSend),
            ("EarlyConsumer", DynPairCase::EarlyConsumer),
            ("EarlyConsumerAfterLoad2", DynPairCase::EarlyConsumerAfterLoad2),
            ("Ext2MixedDirectAndBitcast", DynPairCase::Ext2MixedDirectAndBitcast),
            ("Ext1MixedDirectAndBitcast", DynPairCase::Ext1MixedDirectAndBitcast),
            ("SharedSecondAddr", DynPairCase::SharedSecondAddr),
        ] {
            let xe2 = run_opt(case, true);
            let nv = run_opt(case, false);
            assert_eq!(
                xe2.write(),
                nv.write(),
                "raw_dynamic_pair_once must reject {label} with 0-byte delta"
            );
        }

        // 3b. P1-F: reachable dead second extract MUST NOT pair at planning time even before DCE!
        {
            let mut xe2_dead = build_case(DynPairCase::DeadSecondExtract);
            let mut nv_dead = build_case(DynPairCase::DeadSecondExtract);
            {
                let _g = Xe2OptHostGuard::xe2();
                let effects = xe2_dead.effects();
                xe2_dead.fuse_raw_loads(&effects, Some(LIMITS), true);
            }
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                let effects = nv_dead.effects();
                nv_dead.fuse_raw_loads(&effects, Some(LIMITS), false);
            }
            assert_eq!(
                xe2_dead.write(),
                nv_dead.write(),
                "DeadSecondExtract must refuse S1.7 pairing before DCE with 0-byte delta"
            );
            assert!(
                raw_loads_in(&xe2_dead, 0).iter().all(|l| l.1 == 1),
                "DeadSecondExtract must leave no mask-3 load"
            );
        }

        // 3c. P1-F & P1-G: partial pass masks and BOTH disagreeing global/local FOLD masks!
        // (i) `FOLD | RAW_FUSE | BOUNDED_BIAS` without `DEAD` (global ALL): S1.7 must refuse,
        //     and DCE must NOT run silently.
        {
            let mut xe2 = build_case(DynPairCase::AtThreshold);
            let mut nv = build_case(DynPairCase::AtThreshold);
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2.optimise_with_limits(FOLD | RAW_FUSE | BOUNDED_BIAS, LIMITS);
            }
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                nv.optimise_with_limits(FOLD | RAW_FUSE | BOUNDED_BIAS, LIMITS);
            }
            assert_eq!(
                xe2.write(),
                nv.write(),
                "FOLD | RAW_FUSE | BOUNDED_BIAS without DEAD must refuse S1.7"
            );
            assert_eq!(raw_loads_in(&xe2, 0).len(), 5);
        }
        // (ii) Global `FOLD` ON (`Some(ALL)`), local `FOLD` OFF (`RAW_FUSE | BOUNDED_BIAS | DEAD`):
        //      S1.7 must refuse while pre-existing `BOUNDED_BIAS` generic fusion still works.
        {
            let mut xe2 = build_case(DynPairCase::AtThreshold);
            let mut nv = build_case(DynPairCase::AtThreshold);
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2.optimise_with_limits(RAW_FUSE | BOUNDED_BIAS | DEAD, LIMITS);
            }
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                nv.optimise_with_limits(RAW_FUSE | BOUNDED_BIAS | DEAD, LIMITS);
            }
            assert_eq!(
                xe2.write(),
                nv.write(),
                "local FOLD OFF with global FOLD ON must refuse S1.7"
            );
            assert_eq!(raw_loads_in(&xe2, 0).len(), 5);

            // Verify pre-existing generic `BOUNDED_BIAS` fusion on constant 112/116 still fires!
            let mut gen_xe2 = build_case(DynPairCase::GenericOverlap);
            let mut gen_nv = build_case(DynPairCase::GenericOverlap);
            {
                let _g = Xe2OptHostGuard::xe2();
                gen_xe2.optimise_with_limits(RAW_FUSE | BOUNDED_BIAS | DEAD, LIMITS);
            }
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                gen_nv.optimise_with_limits(RAW_FUSE | BOUNDED_BIAS | DEAD, LIMITS);
            }
            assert_eq!(gen_xe2.write(), gen_nv.write());
            assert_eq!(
                raw_loads_in(&gen_xe2, 0).iter().filter(|l| l.1 == 3).count(),
                1,
                "existing generic BOUNDED_BIAS fusion must still run without local FOLD"
            );
        }
        // (iii) Global `FOLD` OFF (`Some(ALL & !FOLD)`), local `FOLD` ON (`FOLD | RAW_FUSE | BOUNDED_BIAS | DEAD`):
        //       S1.7 must refuse with 0-byte delta vs excluded host.
        {
            let mut xe2 = build_case(DynPairCase::AtThreshold);
            let mut nv = build_case(DynPairCase::AtThreshold);
            {
                let _g = Xe2OptHostGuard::set(
                    false,
                    false,
                    true,
                    false,
                    16,
                    crate::emit::INTEL_WAVE16_AGNOSTIC,
                    Some(ALL & !FOLD),
                );
                xe2.optimise_with_limits(FOLD | RAW_FUSE | BOUNDED_BIAS | DEAD, LIMITS);
            }
            {
                let _g = Xe2OptHostGuard::set(
                    false,
                    false,
                    false,
                    false,
                    32,
                    0,
                    Some(ALL & !FOLD),
                );
                nv.optimise_with_limits(FOLD | RAW_FUSE | BOUNDED_BIAS | DEAD, LIMITS);
            }
            assert_eq!(
                xe2.write(),
                nv.write(),
                "global FOLD OFF with local FOLD ON must refuse S1.7"
            );
            assert_eq!(raw_loads_in(&xe2, 0).len(), 5);
        }

        // 4. Excluded-host 0-byte identity across Alchemist, NVIDIA, AMD Wave64, Wine,
        // unknown capabilities, and FOLD=0 (without mutating process-wide heap limits).
        let run_host = |amd, amd_w, intel_w, xe_hpg, min_w, forms, opt_bits, fold_on| -> Vec<u8> {
            let mut m = build_case(DynPairCase::AtThreshold);
            let _g = Xe2OptHostGuard::set(amd, amd_w, intel_w, xe_hpg, min_w, forms, opt_bits);
            let passes = if fold_on {
                ALL | RAW_FUSE | BOUNDED_BIAS
            } else {
                (ALL & !FOLD) | RAW_FUSE | BOUNDED_BIAS
            };
            m.optimise_with_limits(passes, LIMITS);
            m.write()
        };
        let nv_base = run_host(false, false, false, false, 32, 0, Some(ALL), true);
        for &(label, amd, amd_w, intel_w, xe_hpg, min_w, forms) in &[
            ("Alchemist xe_hpg", false, false, true, true, 8, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("AMD Wave64", true, true, false, false, 32, 0),
            ("Wine", false, false, false, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("Unknown min_wave=0", false, false, true, false, 0, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("AMD veto", true, true, true, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC),
        ] {
            let got = run_host(amd, amd_w, intel_w, xe_hpg, min_w, forms, Some(ALL), true);
            assert_eq!(got, nv_base, "S1.7 excluded-host 0-byte identity failed for {label}");
        }
        let xe2_no_fold = run_host(
            false, false, true, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC, Some(0), false,
        );
        let nv_no_fold = run_host(false, false, false, false, 32, 0, Some(0), false);
        assert_eq!(xe2_no_fold, nv_no_fold, "S1.7 FOLD=0 0-byte identity");
    }

    #[test]
    fn raw_residual_umax() {
        // 1. Exhaustive reduced-width u8 proof over ALL 65,536 (o, b) pairs.
        for o in 0u8..=255 {
            for b in 0u8..=255 {
                let s = o.wrapping_add(b);
                let carry_b = s < b;
                let carry_o = s < o;
                assert_eq!(carry_b, carry_o);
                let orig = if carry_b { o } else { s };
                let umax = o.max(s);
                assert_eq!(orig, umax, "u8 mismatch o={o} b={b}");
            }
        }

        // 2. u32 wrap-neighbor verification (`0`, `0x7fffffc0`, `0xffffffff`, `b = 0/4/8/12/0x80`,
        //    and `2^32 - b ± 1`).
        let biases: &[u32] = &[0, 4, 8, 12, 0x80, 1, 0x7FFF_FFFF, 0xFFFF_FFFF];
        for &b in biases {
            let wrap = 0u32.wrapping_sub(b);
            let o_list = [
                0u32,
                1,
                0x7FFF_FFBF,
                0x7FFF_FFC0,
                0x7FFF_FFC1,
                0xFFFF_FFFE,
                0xFFFF_FFFF,
                wrap.wrapping_sub(1),
                wrap,
                wrap.wrapping_add(1),
            ];
            for o in o_list {
                let s = o.wrapping_add(b);
                let orig = if s < b { o } else { s };
                assert_eq!(orig, o.max(s), "u32 mismatch o={o:#x} b={b:#x}");
            }
        }

        let count_iult_and_umax = |m: &Module| -> (usize, usize) {
            let mut iult = 0;
            let mut umax = 0;
            for blk in &m.blocks {
                for &id in &blk.body {
                    match &m.insts[id as usize].op {
                        Op::Cmp(pred::IULT, ..) => iult += 1,
                        Op::Call(f, args) if m.match_umax_args(*f, args).is_some() => umax += 1,
                        _ => {}
                    }
                }
            }
            (iult, umax)
        };

        // 3. Positive case: unbounded dynamic raw SRV load retains carry fallback after RAW_FUSE
        //    and UMIN_FOLD, then S1.2 folds `Select(IULT, o, s)` in place to `UMax(o, s)` (op 39)
        //    and final DCE removes the `IULT` compare!
        #[derive(Clone, Copy)]
        enum UmaxCase {
            SurvivingUnbounded,   // POSITIVE: folds to UMax(o, s), 0 IULT compares left
            SurvivingMarker0x80,  // POSITIVE: marker bias 0x80 still obeys exact UMax identity
            SwappedArms,          // REJECT: Select(c, s, o)
            SharedCompare,        // REJECT: compare used twice
            SignedCompare,        // REJECT: Cmp(SLT, s, b)
            CrossBlockCompare,    // REJECT: compare in entry block, Select in block 1
            NoBinaryDecl,         // REJECT: no existing dx.op.binary.i32 declaration
            NonRawConsumer,       // REJECT: feeds UAV store data, not a raw SRV load address
            DeadExtract,          // REJECT (P1-F): reachable dead extract of raw load, independent live store
            PostS17MixedBlock,    // POSITIVE: S1.7 dynamic pair preserved + residual load -> UMax
        }

        let build_umax_case = |case: UmaxCase| -> Module {
            if matches!(case, UmaxCase::NoBinaryDecl) {
                // Build a minimal module with NO `dx.op.binary.i32` declaration at all.
                let mut s = Shader::new(false);
                let b = s.entry;
                let h = s.root_srv_handle(SLOT_TABLES);
                let uav = s.root_uav_handle(0);
                let zero = s.m.i32(0);
                let k4 = s.m.i32(4);
                let undef = s.m.undef(s.t.i32);
                let m1 = s.m.i8(1);
                // Direct `rawBufferLoad.f32` via `m.call` (bypasses `Shader::op`'s UMin clamp
                // so `dx.op.binary.i32` is never declared!).
                let i8t = s.m.int(8);
                let raw_fn_ty = s.m.func_ty(
                    s.t.res_ret,
                    vec![s.t.i32, s.t.handle, s.t.i32, s.t.i32, i8t, s.t.i32],
                );
                s.m.ptr(raw_fn_ty);
                let f_raw = s.m.function("dx.op.rawBufferLoad.f32", raw_fn_ty, Some(Attr::ReadOnly), false);
                let op139 = s.m.i32(139);
                let r0 = s.m.call(b, f_raw, vec![op139, h, zero, undef, m1, k4]);
                let f0 = s.m.extract(b, r0, 0);
                let o = s.m.cast(b, Cast::Bitcast, f0, s.t.i32);
                let r1 = s.m.call(b, f_raw, vec![op139, h, k4, undef, m1, k4]);
                let f1 = s.m.extract(b, r1, 0);
                let bv = s.m.cast(b, Cast::Bitcast, f1, s.t.i32);
                let sum = s.m.bin(b, Bin::Add, o, bv);
                let carry = s.m.cmp(b, pred::IULT, sum, bv);
                let sel = s.m.select(b, carry, o, sum);
                let r2 = s.m.call(b, f_raw, vec![op139, h, sel, undef, m1, k4]);
                let f2 = s.m.extract(b, r2, 0);
                let out = s.m.cast(b, Cast::Bitcast, f2, s.t.i32);
                let st_ty = s.m.func_ty(
                    s.t.void,
                    vec![s.t.i32, s.t.handle, s.t.i32, s.t.i32, s.t.i32, s.t.i32, s.t.i32, s.t.i32, i8t, s.t.i32],
                );
                s.m.ptr(st_ty);
                let f_st = s.m.function("dx.op.rawBufferStore.i32", st_ty, Some(Attr::NoUnwind), false);
                let op140 = s.m.i32(140);
                s.m.call(b, f_st, vec![op140, uav, zero, undef, out, undef, undef, undef, m1, k4]);
                s.m.terminate(b, Term::Ret);
                return s.m;
            }

            let (mut s, h, raw_bias) = biased_view_isolated(false);
            let b = s.entry;
            let zero = s.m.i32(0);
            let k2 = s.m.i32(2);
            let k4 = s.m.i32(4);
            let undef = s.m.undef(s.t.i32);
            let m1 = s.m.i8(1);
            let uav = s.root_uav_handle(0);
            let idx_srv = s.root_srv_handle(1);
            let o = dword(&mut s, idx_srv, zero); // unbounded dynamic offset!

            let bias = match case {
                UmaxCase::SurvivingMarker0x80 => s.m.i32(crate::emit::SHIFT_STRUCTURE),
                _ => raw_bias,
            };

            let mut extra_xor = zero;
            if matches!(case, UmaxCase::PostS17MixedBlock) {
                // Add an S1.7-eligible bounded dynamic pair `(A, A+4)` in the same block!
                let c = capped(&mut s, o, 1000);
                let base_a = s.m.bin(b, Bin::Shl, c, k2);
                let sel1 = guarded(&mut s, base_a, raw_bias, false);
                let x1 = dword(&mut s, h, sel1);
                let a2 = s.m.bin(b, Bin::Add, base_a, k4);
                let sel2 = guarded(&mut s, a2, raw_bias, false);
                let x2 = dword(&mut s, h, sel2);
                extra_xor = s.m.bin(b, Bin::Xor, x1, x2);
            }

            if matches!(case, UmaxCase::CrossBlockCompare) {
                let sum = s.m.bin(b, Bin::Add, o, bias);
                let carry = s.m.cmp(b, pred::IULT, sum, bias);
                let cond = s.m.cmp(b, pred::NE, o, zero);
                let b1 = s.m.new_block();
                let b2 = s.m.new_block();
                s.m.terminate(b, Term::CondBr(cond, b1, b2));
                let sel = s.m.select(b1, carry, o, sum);
                let r = s.op(b1, "rawBufferLoad.f32", Attr::ReadOnly, s.t.res_ret, 139, &[h, sel, undef, m1, k4]);
                let f = s.m.extract(b1, r, 0);
                let out = s.m.cast(b1, Cast::Bitcast, f, s.t.i32);
                s.op(b1, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, zero, undef, out, undef, undef, undef, m1, k4]);
                s.m.terminate(b1, Term::Br(b2));
                s.m.terminate(b2, Term::Ret);
                return s.m;
            }

            let sum = s.m.bin(b, Bin::Add, o, bias);
            let pred_code = if matches!(case, UmaxCase::SignedCompare) {
                pred::SLT
            } else {
                pred::IULT
            };
            let carry = s.m.cmp(b, pred_code, sum, bias);
            let sel = if matches!(case, UmaxCase::SwappedArms) {
                s.m.select(b, carry, sum, o)
            } else {
                s.m.select(b, carry, o, sum)
            };

            let out = if matches!(case, UmaxCase::NonRawConsumer) {
                sel
            } else if matches!(case, UmaxCase::DeadExtract) {
                // Reachable raw load with a syntactic extract whose result is discarded;
                // keep an independent live store of `o`.
                let _dead_x = dword(&mut s, h, sel);
                o
            } else {
                let x = dword(&mut s, h, sel);
                let x = s.m.bin(b, Bin::Xor, x, extra_xor);
                if matches!(case, UmaxCase::SharedCompare) {
                    let k1 = s.m.i32(1);
                    let flag = s.m.select(b, carry, k1, zero);
                    s.m.bin(b, Bin::Xor, x, flag)
                } else {
                    x
                }
            };
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[uav, zero, undef, out, undef, undef, undef, m1, k4]);
            s.m.terminate(b, Term::Ret);
            s.m
        };

        let run_umax = |case: UmaxCase, xe2: bool| -> Module {
            let mut m = build_umax_case(case);
            {
                let _g = if xe2 { Xe2OptHostGuard::xe2() } else { Xe2OptHostGuard::excluded_nv() };
                if matches!(case, UmaxCase::PostS17MixedBlock) {
                    // Run exact post-RAW_FUSE + UMIN_FOLD + S1.2 + DEAD pipeline with explicit
                    // `LIMITS` (no process-wide heap limit mutation, race-free under parallel tests).
                    m.optimise_with_limits(ALL | RAW_FUSE | BOUNDED_BIAS | UMIN_FOLD, LIMITS);
                } else {
                    m.optimise(ALL | RAW_FUSE | UMIN_FOLD);
                }
            }
            m
        };

        // Positive cases: SurvivingUnbounded & SurvivingMarker0x80 fold to UMax(o, s) and DCE IULT!
        for (label, case) in [
            ("SurvivingUnbounded", UmaxCase::SurvivingUnbounded),
            ("SurvivingMarker0x80", UmaxCase::SurvivingMarker0x80),
        ] {
            let xe2 = run_umax(case, true);
            let nv = run_umax(case, false);
            let (x_iult, x_umax) = count_iult_and_umax(&xe2);
            let (n_iult, n_umax) = count_iult_and_umax(&nv);
            assert_eq!(x_iult, 0, "{label}: Xe2 must DCE the IULT compare after UMax fold");
            assert_eq!(x_umax, 1, "{label}: Xe2 must emit exactly 1 UMax (op 39)");
            assert_eq!(n_iult, 1, "{label}: baseline must keep 1 IULT compare");
            assert_eq!(n_umax, 0, "{label}: baseline must emit 0 UMax calls");
            xe2.write();
        }

        // Post-S1.7 mixed block: S1.7 dynamic pair stays fused (mask 3) AND residual unbounded load
        // folds its carry fallback to UMax(o, s) with 0 IULT compares remaining!
        {
            let xe2 = run_umax(UmaxCase::PostS17MixedBlock, true);
            let nv = run_umax(UmaxCase::PostS17MixedBlock, false);
            let (x_iult, x_umax) = count_iult_and_umax(&xe2);
            assert_eq!(x_iult, 0, "PostS17MixedBlock: all IULT compares must be gone");
            assert_eq!(x_umax, 1, "PostS17MixedBlock: residual load must fold to 1 UMax");
            let x_loads = raw_loads_in(&xe2, 0);
            let n_loads = raw_loads_in(&nv, 0);
            assert_eq!(x_loads.len(), n_loads.len() - 1, "S1.7 pair must remain fused after S1.2");
            assert_eq!(x_loads.iter().filter(|l| l.1 == 3).count(), 1, "S1.7 mask-3 pair preserved");
            xe2.write();
        }

        // Rejection cases: swapped arms, shared compare, signed compare, cross-block compare,
        // missing binary.i32 decl, non-raw consumer -> ALL 0-byte delta vs excluded host!
        for (label, case) in [
            ("SwappedArms", UmaxCase::SwappedArms),
            ("SharedCompare", UmaxCase::SharedCompare),
            ("SignedCompare", UmaxCase::SignedCompare),
            ("CrossBlockCompare", UmaxCase::CrossBlockCompare),
            ("NoBinaryDecl", UmaxCase::NoBinaryDecl),
            ("NonRawConsumer", UmaxCase::NonRawConsumer),
        ] {
            let xe2 = run_umax(case, true);
            let nv = run_umax(case, false);
            assert_eq!(
                xe2.write(),
                nv.write(),
                "raw_residual_umax must reject {label} with 0-byte delta"
            );
            if matches!(case, UmaxCase::NoBinaryDecl) {
                assert!(
                    !xe2.funcs.iter().any(|f| f.name == "dx.op.binary.i32"),
                    "NoBinaryDecl must NEVER synthesize dx.op.binary.i32"
                );
            }
        }

        // P1-F: `FOLD | RAW_FUSE` without `DEAD` must NOT rewrite residual carry or silently run
        // DCE, and a reachable dead raw-load extract must NOT qualify before DCE!
        {
            let mut xe2_nodead = build_umax_case(UmaxCase::SurvivingUnbounded);
            let mut nv_nodead = build_umax_case(UmaxCase::SurvivingUnbounded);
            {
                let _g = Xe2OptHostGuard::xe2();
                xe2_nodead.optimise(FOLD | RAW_FUSE);
            }
            {
                let _g = Xe2OptHostGuard::excluded_nv();
                nv_nodead.optimise(FOLD | RAW_FUSE);
            }
            assert_eq!(
                xe2_nodead.write(),
                nv_nodead.write(),
                "FOLD | RAW_FUSE without DEAD must refuse S1.2 residual UMax"
            );
            assert_eq!(count_iult_and_umax(&xe2_nodead), (1, 0));

            let mut dead_m = build_umax_case(UmaxCase::DeadExtract);
            let changed = {
                let _g = Xe2OptHostGuard::xe2();
                dead_m.fold_residual_carry_umax()
            };
            assert!(
                !changed,
                "reachable dead raw-load extract must not qualify for S1.2 residual UMax"
            );
            assert_eq!(count_iult_and_umax(&dead_m), (1, 0));
        }

        // Excluded-host 0-byte identity across Alchemist, NVIDIA, AMD Wave64, Wine,
        // unknown capabilities, and FOLD=0 (race-free: no global heap-limit mutation).
        let run_host = |amd, amd_w, intel_w, xe_hpg, min_w, forms, opt_bits, passes| -> Vec<u8> {
            let mut m = build_umax_case(UmaxCase::SurvivingUnbounded);
            let _g = Xe2OptHostGuard::set(amd, amd_w, intel_w, xe_hpg, min_w, forms, opt_bits);
            m.optimise(passes);
            m.write()
        };
        let nv_base = run_host(false, false, false, false, 32, 0, Some(ALL), ALL | RAW_FUSE | UMIN_FOLD);
        for &(label, amd, amd_w, intel_w, xe_hpg, min_w, forms) in &[
            ("Alchemist xe_hpg", false, false, true, true, 8, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("AMD Wave64", true, true, false, false, 32, 0),
            ("Wine", false, false, false, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("Unknown min_wave=0", false, false, true, false, 0, crate::emit::INTEL_WAVE16_AGNOSTIC),
            ("AMD veto", true, true, true, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC),
        ] {
            let got = run_host(amd, amd_w, intel_w, xe_hpg, min_w, forms, Some(ALL), ALL | RAW_FUSE | UMIN_FOLD);
            assert_eq!(got, nv_base, "S1.2 excluded-host 0-byte identity failed for {label}");
        }
        let xe2_no_fold = run_host(
            false, false, true, false, 16, crate::emit::INTEL_WAVE16_AGNOSTIC, Some(0), (ALL & !FOLD) | RAW_FUSE | UMIN_FOLD,
        );
        let nv_no_fold = run_host(
            false, false, false, false, 32, 0, Some(0), (ALL & !FOLD) | RAW_FUSE | UMIN_FOLD,
        );
        assert_eq!(xe2_no_fold, nv_no_fold, "S1.2 FOLD=0 0-byte identity");
    }

    #[test]
    fn clean_idle_fences_downgrades_clean_11_and_refuses_uav_or_ambiguous_paths() {
        fn barrier_modes(m: &Module) -> Vec<u32> {
            let Some(&bar) = m.func_ids.get("dx.op.barrier") else {
                return Vec::new();
            };
            m.blocks
                .iter()
                .flat_map(|b| b.body.iter())
                .filter_map(|&id| m.barrier_mode(id, bar))
                .collect()
        }

        // 1. Clean SRV read-only handle + mode 11 -> downgraded to 9; modes 2, 8, 9, 13 untouched.
        {
            let mut m = Module::default();
            let i1t = m.int(1);
            let i8t = m.int(8);
            let i32t = m.int(32);
            let void = m.void();
            let p_i8 = m.ptr(i8t);
            let handle_ty = m.named_struct("dx.types.Handle", vec![p_i8]);
            let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
            let res_ret = m.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
            let b = m.new_block();
            let create = m.declare(
                "dx.op.createHandleFromHeap",
                handle_ty,
                &[i32t, i32t, i1t, i1t],
                Some(Attr::ReadNone),
            );
            let annot = m.declare(
                "dx.op.annotateHandle",
                handle_ty,
                &[i32t, handle_ty, props_ty],
                Some(Attr::ReadNone),
            );
            let load = m.declare(
                "dx.op.rawBufferLoad.i32",
                res_ret,
                &[i32t, handle_ty, i32t, i32t, i8t, i32t],
                Some(Attr::ReadOnly),
            );
            let bar = m.declare("dx.op.barrier", void, &[i32t, i32t], Some(Attr::NoDuplicate));
            let k0 = m.i32(0);
            let k4 = m.i32(4);
            let k11 = m.i32(11);
            let op80 = m.i32(80);
            let op139 = m.i32(139);
            let op216 = m.i32(216);
            let op218 = m.i32(218);
            let m1 = m.i8(1);
            let f = m.bool(false);
            let raw_h = m.call(b, create, vec![op218, k0, f, f]);
            // SRV raw buffer: 11 (bit 0x1000 clear)
            let p_srv = m.aggregate(props_ty, &[k11, k0]);
            let srv_h = m.call(b, annot, vec![op216, raw_h, p_srv]);
            let _ = m.call(b, load, vec![op139, srv_h, k0, k0, m1, k4]);
            for mode in [11u32, 2, 8, 9, 13] {
                let km = m.i32(mode);
                let _ = m.call(b, bar, vec![op80, km]);
            }
            m.terminate(b, Term::Ret);
            assert!(m.clean_idle_fences());
            assert_eq!(barrier_modes(&m), vec![9, 2, 8, 9, 13]);
        }

        // 2. Loop-carried UAV write after mode 11 flows around back-edge -> MUST refuse.
        {
            let mut m = Module::default();
            let i32t = m.int(32);
            let void = m.void();
            let entry = m.new_block();
            let loop_b = m.new_block();
            let exit = m.new_block();
            let bar = m.declare("dx.op.barrier", void, &[i32t, i32t], Some(Attr::NoDuplicate));
            let store = m.declare("dx.op.rawBufferStore.i32", void, &[i32t], Some(Attr::NoUnwind));
            let op80 = m.i32(80);
            let k11 = m.i32(11);
            let op140 = m.i32(140);
            let k0 = m.i32(0);
            let k1 = m.i32(1);
            m.terminate(entry, Term::Br(loop_b));
            let _ = m.call(loop_b, bar, vec![op80, k11]);
            let _ = m.call(loop_b, store, vec![op140]);
            let cond = m.cmp(loop_b, pred::EQ, k0, k1);
            m.terminate(loop_b, Term::CondBr(cond, loop_b, exit));
            m.terminate(exit, Term::Ret);
            assert!(!m.clean_idle_fences(), "loop-carried UAV store must prevent 11->9");
            assert_eq!(barrier_modes(&m), vec![11]);
        }

        // 3. Ambiguous handle (ReadOnly load from unannotated handle), UAV read,
        //    rayQuery_Proceed, or UAV atomic anywhere -> MUST refuse.
        for kind in ["ambiguous_handle", "uav_read", "rayquery_proceed", "uav_atomic_after"] {
            let mut m = Module::default();
            let i1t = m.int(1);
            let i8t = m.int(8);
            let i32t = m.int(32);
            let void = m.void();
            let p_i8 = m.ptr(i8t);
            let handle_ty = m.named_struct("dx.types.Handle", vec![p_i8]);
            let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
            let res_ret = m.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
            let b = m.new_block();
            let bar = m.declare("dx.op.barrier", void, &[i32t, i32t], Some(Attr::NoDuplicate));
            let k0 = m.i32(0);
            let k4 = m.i32(4);
            let k11 = m.i32(11);
            let kuav = m.i32(11 | 0x1000);
            let op80 = m.i32(80);
            let op139 = m.i32(139);
            let op180 = m.i32(180);
            let op216 = m.i32(216);
            let op218 = m.i32(218);
            let m1 = m.i8(1);
            let f = m.bool(false);
            match kind {
                "ambiguous_handle" => {
                    let create = m.declare(
                        "dx.op.createHandleFromHeap",
                        handle_ty,
                        &[i32t, i32t, i1t, i1t],
                        Some(Attr::ReadNone),
                    );
                    let load = m.declare(
                        "dx.op.rawBufferLoad.i32",
                        res_ret,
                        &[i32t, handle_ty, i32t, i32t, i8t, i32t],
                        Some(Attr::ReadOnly),
                    );
                    let h = m.call(b, create, vec![op218, k0, f, f]);
                    let _ = m.call(b, load, vec![op139, h, k0, k0, m1, k4]);
                }
                "uav_read" => {
                    let create = m.declare(
                        "dx.op.createHandleFromHeap",
                        handle_ty,
                        &[i32t, i32t, i1t, i1t],
                        Some(Attr::ReadNone),
                    );
                    let annot = m.declare(
                        "dx.op.annotateHandle",
                        handle_ty,
                        &[i32t, handle_ty, props_ty],
                        Some(Attr::ReadNone),
                    );
                    let load = m.declare(
                        "dx.op.rawBufferLoad.i32",
                        res_ret,
                        &[i32t, handle_ty, i32t, i32t, i8t, i32t],
                        Some(Attr::ReadOnly),
                    );
                    let raw_h = m.call(b, create, vec![op218, k0, f, f]);
                    let p_uav = m.aggregate(props_ty, &[kuav, k0]);
                    let uav_h = m.call(b, annot, vec![op216, raw_h, p_uav]);
                    let _ = m.call(b, load, vec![op139, uav_h, k0, k0, m1, k4]);
                }
                "rayquery_proceed" => {
                    let proceed = m.declare(
                        "dx.op.rayQuery_Proceed",
                        i1t,
                        &[i32t, i32t],
                        Some(Attr::NoUnwind),
                    );
                    let _ = m.call(b, proceed, vec![op180, k0]);
                }
                "uav_atomic_after" => {}
                _ => unreachable!(),
            }
            let _ = m.call(b, bar, vec![op80, k11]);
            if kind == "uav_atomic_after" {
                let atomic = m.declare(
                    "dx.op.atomicBinOp.i32",
                    i32t,
                    &[i32t, i32t],
                    Some(Attr::NoUnwind),
                );
                let op78 = m.i32(78);
                let _ = m.call(b, atomic, vec![op78, k0]);
            }
            m.terminate(b, Term::Ret);
            assert!(!m.clean_idle_fences(), "{kind} must refuse 11->9");
            assert_eq!(barrier_modes(&m), vec![11], "{kind}");
        }
    }

    #[test]
    fn trunc_i16_packed_folds() {
        // 1. Exhaustive 16-bit edge halves and contamination counterexample against u32 oracle.
        let edges: &[u16] = &[0x0000, 0x0001, 0x0002, 0x00FF, 0x7FFF, 0x8000, 0xFFFE, 0xFFFF];
        for &lo in edges {
            for &hi in edges {
                let a = u32::from(lo);
                let b = u32::from(hi);
                let packed = a | (b << 16);
                assert_eq!((packed & 0xFFFF) as u16, lo);
                assert_eq!(packed as u16, lo);
                assert_eq!((packed >> 16) as u16, hi);
                // Reversed Or order and arbitrary contaminated upper bits of b:
                let b_dirty = (u32::from(lo) << 16) | b;
                let packed_rev = (b_dirty << 16) | a;
                assert_eq!(packed_rev as u16, lo);
                assert_eq!((packed_rev >> 16) as u16, b_dirty as u16);
            }
        }
        // Counterexample: a = 65536 (high bit set), b = 0 => upper half is 1, NOT 0.
        assert_eq!(((65536u32 | (0u32 << 16)) >> 16) as u16, 1);

        // 2. `known_u32_max` bounds: ZExt widths, masks, shifts, overflowing add, cyclic PHI.
        {
            let mut k = kit();
            let (i1t, i8t, i16t, i24t, i32t) =
                (k.m.int(1), k.m.int(8), k.m.int(16), k.m.int(24), k.m.int(32));
            let k0 = k.m.i32(0);
            let k1 = k.m.i32(1);
            let k15 = k.m.i32(15);
            let k16 = k.m.i32(16);
            let k31 = k.m.i32(31);
            let k32 = k.m.i32(32);
            let m16 = k.m.i32(0xFFFF);
            let x = k.m.call(k.b, k.reads, vec![k0, k0]);
            let y = k.m.call(k.b, k.reads, vec![k1, k0]);

            let x1 = k.m.cast(k.b, Cast::Trunc, x, i1t);
            let x8 = k.m.cast(k.b, Cast::Trunc, x, i8t);
            let x16 = k.m.cast(k.b, Cast::Trunc, x, i16t);
            let x24 = k.m.cast(k.b, Cast::Trunc, x, i24t);
            let z1 = k.m.cast(k.b, Cast::ZExt, x1, i32t);
            let z8 = k.m.cast(k.b, Cast::ZExt, x8, i32t);
            let z16 = k.m.cast(k.b, Cast::ZExt, x16, i32t);
            let z24 = k.m.cast(k.b, Cast::ZExt, x24, i32t);
            let s16 = k.m.cast(k.b, Cast::SExt, x16, i32t);
            let undef16 = k.m.undef(i16t);
            let z_undef = k.m.cast(k.b, Cast::ZExt, undef16, i32t);

            assert_eq!(k.m.known_u32_max(z1, 4), Some(1));
            assert_eq!(k.m.known_u32_max(z8, 4), Some(0xFF));
            assert_eq!(k.m.known_u32_max(z16, 4), Some(0xFFFF));
            assert_eq!(k.m.known_u32_max(z24, 4), Some(0xFF_FFFF));
            assert_eq!(k.m.known_u32_max(s16, 4), None);
            assert_eq!(k.m.known_u32_max(z_undef, 4), None);

            let masked = k.m.bin(k.b, Bin::And, x, m16);
            let lshr16 = k.m.bin(k.b, Bin::LShr, x, k16);
            let lshr15 = k.m.bin(k.b, Bin::LShr, x, k15);
            let lshr31 = k.m.bin(k.b, Bin::LShr, x, k31);
            let lshr32 = k.m.bin(k.b, Bin::LShr, x, k32);
            let lshr_dyn = k.m.bin(k.b, Bin::LShr, x, y);
            let add_65536 = k.m.bin(k.b, Bin::Add, masked, k1);
            let big = k.m.i32(0x8000_0001);
            let half_max = k.m.bin(k.b, Bin::LShr, x, k1);
            let add_ovf = k.m.bin(k.b, Bin::Add, half_max, big);

            assert_eq!(k.m.known_u32_max(masked, 4), Some(0xFFFF));
            assert_eq!(k.m.known_u32_max(lshr16, 4), Some(0xFFFF));
            assert_eq!(k.m.known_u32_max(lshr15, 4), Some(0x1_FFFF));
            assert_eq!(k.m.known_u32_max(lshr31, 4), Some(1));
            assert_eq!(k.m.known_u32_max(lshr32, 4), None);
            assert_eq!(k.m.known_u32_max(lshr_dyn, 4), None);
            assert_eq!(k.m.known_u32_max(add_65536, 4), Some(65536));
            assert_eq!(k.m.known_u32_max(add_ovf, 4), None);

            // Cyclic PHI: unbounded alone, bounded when wrapped in an outer mask.
            let loop_b = k.m.new_block();
            let exit_b = k.m.new_block();
            k.m.terminate(k.b, Term::Br(loop_b));
            let phi = k.m.phi(loop_b, i32t);
            let phi_next = k.m.bin(loop_b, Bin::Add, phi, k1);
            let phi_masked = k.m.bin(loop_b, Bin::And, phi, m16);
            k.m.set_phi(phi, vec![(k0, k.b), (phi_next, loop_b)]);
            let cond = k.m.cmp(loop_b, pred::EQ, x, k0);
            k.m.terminate(loop_b, Term::CondBr(cond, loop_b, exit_b));
            k.m.terminate(exit_b, Term::Ret);
            assert_eq!(k.m.known_u32_max(phi, 4), None);
            assert_eq!(k.m.known_u32_max(phi_masked, 4), Some(0xFFFF));
        }

        // 3. Valid packed-16 low & upper folds across Wave32 (NVIDIA/Intel) and Wave64 (AMD).
        let verify_valid_on_host = |amd: bool, intel: bool, wave32: bool| {
            let prev_amd = crate::emit::lower::TEST_HOST_AMD.replace(Some(amd));
            let prev_intel = crate::emit::lower::TEST_HOST_INTEL_WINDOWS.replace(Some(intel));
            let prev_w32 = crate::emit::lower::TEST_HOST_WAVE32.replace(Some(wave32));

            // 3a. ZExt(u16) | (ZExt(v16) << 16): low -> u16, upper -> v16 (both Or orders).
            for rev in [false, true] {
                let mut k = kit();
                let (i16t, i32t) = (k.m.int(16), k.m.int(32));
                let (k0, k1, k16) = (k.m.i32(0), k.m.i32(1), k.m.i32(16));
                let raw_a = k.m.call(k.b, k.reads, vec![k0, k0]);
                let raw_b = k.m.call(k.b, k.reads, vec![k1, k0]);
                let u16v = k.m.cast(k.b, Cast::Trunc, raw_a, i16t);
                let v16v = k.m.cast(k.b, Cast::Trunc, raw_b, i16t);
                let za = k.m.cast(k.b, Cast::ZExt, u16v, i32t);
                let zb = k.m.cast(k.b, Cast::ZExt, v16v, i32t);
                let sh = k.m.bin(k.b, Bin::Shl, zb, k16);
                let packed = if rev {
                    k.m.bin(k.b, Bin::Or, sh, za)
                } else {
                    k.m.bin(k.b, Bin::Or, za, sh)
                };
                let lo_tr = k.m.cast(k.b, Cast::Trunc, packed, i16t);
                let hi_sh = k.m.bin(k.b, Bin::LShr, packed, k16);
                let hi_tr = k.m.cast(k.b, Cast::Trunc, hi_sh, i16t);
                let lo_out = k.m.cast(k.b, Cast::ZExt, lo_tr, i32t);
                let hi_out = k.m.cast(k.b, Cast::ZExt, hi_tr, i32t);
                k.m.call(k.b, k.writes, vec![k0, lo_out]);
                k.m.call(k.b, k.writes, vec![k1, hi_out]);
                k.m.terminate(k.b, Term::Ret);

                let V::Inst(lo_id) = lo_tr else { unreachable!() };
                let V::Inst(hi_id) = hi_tr else { unreachable!() };
                let mut ch = false;
                assert_eq!(k.m.simplify(lo_id, &mut ch), Some(u16v), "rev={rev}");
                assert_eq!(k.m.simplify(hi_id, &mut ch), Some(v16v), "rev={rev}");
                k.m.optimise(FOLD | DEAD);
                // Pack Or/Shl/LShr must be eliminated after folding directly to u16v/v16v.
                assert!(
                    !k.m.blocks[k.b].body.iter().any(|&id| matches!(
                        k.m.insts[id as usize].op,
                        Op::Bin(Bin::Or | Bin::Shl | Bin::LShr, _, _)
                    )),
                    "rev={rev}: packed ops should be dead"
                );
                assert!(!k.m.write().is_empty());
            }

            // 3b. And(a, 0xFFFF) | (b << 16): low -> Trunc(a), upper -> Trunc(b) (both orders).
            for rev in [false, true] {
                let mut k = kit();
                let (i16t, i32t) = (k.m.int(16), k.m.int(32));
                let (k0, k1, k16, m16) = (k.m.i32(0), k.m.i32(1), k.m.i32(16), k.m.i32(0xFFFF));
                let a = k.m.call(k.b, k.reads, vec![k0, k0]);
                let b = k.m.call(k.b, k.reads, vec![k1, k0]);
                let a_lo = if rev {
                    k.m.bin(k.b, Bin::And, m16, a)
                } else {
                    k.m.bin(k.b, Bin::And, a, m16)
                };
                let b_hi = k.m.bin(k.b, Bin::Shl, b, k16);
                let packed = if rev {
                    k.m.bin(k.b, Bin::Or, b_hi, a_lo)
                } else {
                    k.m.bin(k.b, Bin::Or, a_lo, b_hi)
                };
                let lo_tr = k.m.cast(k.b, Cast::Trunc, packed, i16t);
                let hi_sh = k.m.bin(k.b, Bin::LShr, packed, k16);
                let hi_tr = k.m.cast(k.b, Cast::Trunc, hi_sh, i16t);
                let lo_out = k.m.cast(k.b, Cast::ZExt, lo_tr, i32t);
                let hi_out = k.m.cast(k.b, Cast::ZExt, hi_tr, i32t);
                k.m.call(k.b, k.writes, vec![k0, lo_out]);
                k.m.call(k.b, k.writes, vec![k1, hi_out]);
                k.m.terminate(k.b, Term::Ret);

                let V::Inst(lo_id) = lo_tr else { unreachable!() };
                let V::Inst(hi_id) = hi_tr else { unreachable!() };
                let mut ch = false;
                assert_eq!(k.m.simplify(lo_id, &mut ch), None);
                assert!(ch);
                assert!(matches!(k.m.insts[lo_id as usize].op, Op::Cast(Cast::Trunc, v) if v == a));
                ch = false;
                assert_eq!(k.m.simplify(hi_id, &mut ch), None);
                assert!(ch);
                assert!(matches!(k.m.insts[hi_id as usize].op, Op::Cast(Cast::Trunc, v) if v == b));
                k.m.optimise(FOLD | DEAD);
                assert!(!k.m.write().is_empty());
            }

            // 3c. Trunc(LShr(Shl(b, 16), 16)) -> Trunc(b) (zero low-half case).
            {
                let mut k = kit();
                let (i16t, i32t) = (k.m.int(16), k.m.int(32));
                let (k0, k16) = (k.m.i32(0), k.m.i32(16));
                let b = k.m.call(k.b, k.reads, vec![k0, k0]);
                let sh = k.m.bin(k.b, Bin::Shl, b, k16);
                let hi = k.m.bin(k.b, Bin::LShr, sh, k16);
                let tr = k.m.cast(k.b, Cast::Trunc, hi, i16t);
                let out = k.m.cast(k.b, Cast::ZExt, tr, i32t);
                k.m.call(k.b, k.writes, vec![k0, out]);
                k.m.terminate(k.b, Term::Ret);
                let V::Inst(tr_id) = tr else { unreachable!() };
                let mut ch = false;
                assert_eq!(k.m.simplify(tr_id, &mut ch), None);
                assert!(ch);
                assert!(matches!(k.m.insts[tr_id as usize].op, Op::Cast(Cast::Trunc, v) if v == b));
            }

            // 3d. Cyclic PHI with outer mask proves clean low half and folds upper extraction.
            {
                let mut k = kit();
                let (i16t, i32t) = (k.m.int(16), k.m.int(32));
                let (k0, k1, k16, m16) = (k.m.i32(0), k.m.i32(1), k.m.i32(16), k.m.i32(0xFFFF));
                let b = k.m.call(k.b, k.reads, vec![k0, k0]);
                let loop_b = k.m.new_block();
                let exit_b = k.m.new_block();
                k.m.terminate(k.b, Term::Br(loop_b));
                let phi = k.m.phi(loop_b, i32t);
                let phi_next = k.m.bin(loop_b, Bin::Add, phi, k1);
                k.m.set_phi(phi, vec![(k0, k.b), (phi_next, loop_b)]);
                let lo_ok = k.m.bin(loop_b, Bin::And, phi, m16);
                let sh = k.m.bin(loop_b, Bin::Shl, b, k16);
                let packed_ok = k.m.bin(loop_b, Bin::Or, lo_ok, sh);
                let hi_ok = k.m.bin(loop_b, Bin::LShr, packed_ok, k16);
                let tr_ok = k.m.cast(loop_b, Cast::Trunc, hi_ok, i16t);
                let packed_bad = k.m.bin(loop_b, Bin::Or, phi, sh);
                let hi_bad = k.m.bin(loop_b, Bin::LShr, packed_bad, k16);
                let tr_bad = k.m.cast(loop_b, Cast::Trunc, hi_bad, i16t);
                let cond = k.m.cmp(loop_b, pred::EQ, b, k0);
                k.m.terminate(loop_b, Term::CondBr(cond, loop_b, exit_b));
                k.m.terminate(exit_b, Term::Ret);

                let V::Inst(ok_id) = tr_ok else { unreachable!() };
                let V::Inst(bad_id) = tr_bad else { unreachable!() };
                let mut ch = false;
                assert_eq!(k.m.simplify(ok_id, &mut ch), None);
                assert!(ch);
                assert!(matches!(k.m.insts[ok_id as usize].op, Op::Cast(Cast::Trunc, v) if v == b));
                ch = false;
                assert_eq!(k.m.simplify(bad_id, &mut ch), None);
                assert!(!ch, "unmasked cyclic PHI must not fold upper extraction");
                assert!(matches!(k.m.insts[bad_id as usize].op, Op::Cast(Cast::Trunc, v) if v == hi_bad));
            }

            crate::emit::lower::TEST_HOST_AMD.set(prev_amd);
            crate::emit::lower::TEST_HOST_INTEL_WINDOWS.set(prev_intel);
            crate::emit::lower::TEST_HOST_WAVE32.set(prev_w32);
        };
        verify_valid_on_host(false, false, true); // NVIDIA Wave32
        verify_valid_on_host(false, true, true); // Intel Wave32
        verify_valid_on_host(true, false, false); // AMD Wave64

        // 4. Counterexample `a = 65536, b = 0`: MUST NOT fold to `Trunc(0) = 0`; evaluates to 1.
        {
            let mut k = kit();
            let (i16t, i32t) = (k.m.int(16), k.m.int(32));
            let (k0, k16, k65536) = (k.m.i32(0), k.m.i32(16), k.m.i32(65536));
            let sh = k.m.bin(k.b, Bin::Shl, k0, k16);
            let packed = k.m.bin(k.b, Bin::Or, k65536, sh);
            let hi = k.m.bin(k.b, Bin::LShr, packed, k16);
            let tr = k.m.cast(k.b, Cast::Trunc, hi, i16t);
            let out = k.m.cast(k.b, Cast::ZExt, tr, i32t);
            let store = k.m.call(k.b, k.writes, vec![k0, out]);
            k.m.terminate(k.b, Term::Ret);

            // Direct simplify before inner constant folding must refuse to rewrite to Trunc(0).
            let V::Inst(tr_id) = tr else { unreachable!() };
            let mut ch = false;
            assert_eq!(k.m.simplify(tr_id, &mut ch), None);
            assert!(!ch, "a=65536 high-bit contamination must refuse upper fold");
            assert!(matches!(k.m.insts[tr_id as usize].op, Op::Cast(Cast::Trunc, v) if v == hi));

            // Full constant folding evaluates to 1 (never 0).
            k.m.optimise(FOLD | DEAD);
            let V::Inst(store_id) = store else { unreachable!() };
            let Op::Call(_, ref args) = k.m.insts[store_id as usize].op else {
                unreachable!()
            };
            assert_eq!(k.m.int_k(args[1]), Some((32, 1)), "a=65536, b=0 must evaluate to 1");
        }

        // 5. Negative cases: unknown a, a=Add(masked,1), overflowing add, SExt(i16),
        //    bad/dynamic shifts (15/17/31/32/dyn), undef/poison operands, non-i32->i16 truncs.
        {
            let mut k = kit();
            let (i8t, i16t, i32t, i64t) = (k.m.int(8), k.m.int(16), k.m.int(32), k.m.int(64));
            let (k0, k1, k15, k16, k17, k31, k32) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(15),
                k.m.i32(16),
                k.m.i32(17),
                k.m.i32(31),
                k.m.i32(32),
            );
            let m16 = k.m.i32(0xFFFF);
            let a = k.m.call(k.b, k.reads, vec![k0, k0]);
            let b = k.m.call(k.b, k.reads, vec![k1, k0]);
            let undef32 = k.m.undef(i32t);
            let poison_sh32 = k.m.bin(k.b, Bin::Shl, a, k32);
            let masked_a = k.m.bin(k.b, Bin::And, a, m16);
            let a_65536 = k.m.bin(k.b, Bin::Add, masked_a, k1);
            let a_half = k.m.bin(k.b, Bin::LShr, a, k1);
            let k_ovf = k.m.i32(0x8000_0001);
            let a_ovf = k.m.bin(k.b, Bin::Add, a_half, k_ovf);
            let a_i16 = k.m.cast(k.b, Cast::Trunc, a, i16t);
            let a_sext = k.m.cast(k.b, Cast::SExt, a_i16, i32t);
            let b_sh16 = k.m.bin(k.b, Bin::Shl, b, k16);

            let mut refused: Vec<V> = Vec::new();
            // Upper extraction with contaminated/unknown/overflowing/signed/undef/poison low half:
            for bad_a in [a, a_65536, a_ovf, a_sext, undef32, poison_sh32] {
                let p = k.m.bin(k.b, Bin::Or, bad_a, b_sh16);
                let hi = k.m.bin(k.b, Bin::LShr, p, k16);
                refused.push(k.m.cast(k.b, Cast::Trunc, hi, i16t));
            }
            // Non-16 and dynamic shifts on Shl or LShr:
            for bad_sh in [k15, k17, k31, k32, a] {
                let sh_bad = k.m.bin(k.b, Bin::Shl, b, bad_sh);
                let p1 = k.m.bin(k.b, Bin::Or, masked_a, sh_bad);
                refused.push(k.m.cast(k.b, Cast::Trunc, p1, i16t));
                let hi1 = k.m.bin(k.b, Bin::LShr, p1, k16);
                refused.push(k.m.cast(k.b, Cast::Trunc, hi1, i16t));

                let p2 = k.m.bin(k.b, Bin::Or, masked_a, b_sh16);
                let hi2 = k.m.bin(k.b, Bin::LShr, p2, bad_sh);
                refused.push(k.m.cast(k.b, Cast::Trunc, hi2, i16t));
            }
            // Undef / poison in low extraction or b:
            let p_undef_a = k.m.bin(k.b, Bin::Or, undef32, b_sh16);
            refused.push(k.m.cast(k.b, Cast::Trunc, p_undef_a, i16t));
            let undef_sh16 = k.m.bin(k.b, Bin::Shl, undef32, k16);
            let p_undef_b = k.m.bin(k.b, Bin::Or, masked_a, undef_sh16);
            refused.push(k.m.cast(k.b, Cast::Trunc, p_undef_b, i16t));
            let hi_undef_b = k.m.bin(k.b, Bin::LShr, p_undef_b, k16);
            refused.push(k.m.cast(k.b, Cast::Trunc, hi_undef_b, i16t));
            let poison_sh16 = k.m.bin(k.b, Bin::Shl, poison_sh32, k16);
            let p_poison_b = k.m.bin(k.b, Bin::Or, masked_a, poison_sh16);
            refused.push(k.m.cast(k.b, Cast::Trunc, p_poison_b, i16t));
            let and_undef = k.m.bin(k.b, Bin::And, undef32, m16);
            refused.push(k.m.cast(k.b, Cast::Trunc, and_undef, i16t));
            // Non-i32->i16 truncs:
            let p_good = k.m.bin(k.b, Bin::Or, masked_a, b_sh16);
            refused.push(k.m.cast(k.b, Cast::Trunc, p_good, i8t));
            let a64 = k.m.cast(k.b, Cast::ZExt, a, i64t);
            let b64 = k.m.cast(k.b, Cast::ZExt, b, i64t);
            let k16_64 = k.m.int_const(i64t, 16);
            let b64_sh16 = k.m.bin(k.b, Bin::Shl, b64, k16_64);
            let p64 = k.m.bin(k.b, Bin::Or, a64, b64_sh16);
            refused.push(k.m.cast(k.b, Cast::Trunc, p64, i16t));

            for (idx, tr) in refused.into_iter().enumerate() {
                let V::Inst(id) = tr else { unreachable!() };
                let Op::Cast(Cast::Trunc, before_src) = k.m.insts[id as usize].op else {
                    unreachable!()
                };
                let mut ch = false;
                assert_eq!(k.m.simplify(id, &mut ch), None, "negative case {idx} returned Some");
                assert!(!ch, "negative case {idx} mutated");
                assert!(
                    matches!(k.m.insts[id as usize].op, Op::Cast(Cast::Trunc, v) if v == before_src),
                    "negative case {idx} op changed"
                );
            }
        }
    }

    #[test]
    fn int_complement_and_absorption_identities() {
        // 1. Bitwise truth tables and randomized masks across i1/i8/i16/i32/i64.
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for bits in [1u32, 8, 16, 32, 64] {
            let all = mask(bits);
            for _ in 0..128 {
                let x = next_u64() & all;
                let y = next_u64() & all;
                let nx = x ^ all;
                assert_eq!(x & nx, 0);
                assert_eq!(x | nx, all);
                assert_eq!(x ^ nx, all);
                assert_eq!(x & (x | y), x);
                assert_eq!(x | (x & y), x);
                assert_eq!(x & (x & y), x & y);
                assert_eq!(x | (x | y), x | y);
            }
        }

        // 2. All integer widths (i1, i8, i16, i32, i64): complement (all 4 operand orders)
        //    and lattice/same-op AND/OR absorption (all 4 symmetric orders), plus partial NOT,
        //    XOR nonmatches, mixed-op nonmatches, distinct operands, and undef/poison rejection.
        for bits in [1u32, 8, 16, 32, 64] {
            let mut k = kit();
            let wt = k.m.int(bits);
            let all = mask(bits);
            let all_k = k.m.k(wt, bits, all);
            let zero_k = k.m.k(wt, bits, 0);
            let k0 = k.m.i32(0);
            let k1 = k.m.i32(1);
            let k2 = k.m.i32(2);
            let r0 = k.m.call(k.b, k.reads, vec![k0, k0]);
            let r1 = k.m.call(k.b, k.reads, vec![k1, k0]);
            let r2 = k.m.call(k.b, k.reads, vec![k2, k0]);
            let to_w = |m: &mut Module, b: usize, v: V| -> V {
                if bits < 32 {
                    m.cast(b, Cast::Trunc, v, wt)
                } else if bits == 32 {
                    v
                } else {
                    m.cast(b, Cast::ZExt, v, wt)
                }
            };
            let x = to_w(&mut k.m, k.b, r0);
            let y = to_w(&mut k.m, k.b, r1);
            let z = to_w(&mut k.m, k.b, r2);

            // Complement: both Xor operand orders × both outer operand orders.
            let not_xr = k.m.bin(k.b, Bin::Xor, x, all_k);
            let not_xl = k.m.bin(k.b, Bin::Xor, all_k, x);
            for (op, want) in [(Bin::And, zero_k), (Bin::Or, all_k), (Bin::Xor, all_k)] {
                for nx in [not_xr, not_xl] {
                    for (lhs, rhs) in [(x, nx), (nx, x)] {
                        let inst = k.m.bin(k.b, op, lhs, rhs);
                        let V::Inst(id) = inst else { unreachable!() };
                        let mut ch = false;
                        assert_eq!(
                            k.m.simplify(id, &mut ch),
                            Some(want),
                            "bits={bits} complement {op:?}"
                        );
                    }
                }
            }

            // Lattice absorption: `x & (x | y) -> x`, `x | (x & y) -> x` (all 4 orders).
            let x_or_y = k.m.bin(k.b, Bin::Or, x, y);
            let y_or_x = k.m.bin(k.b, Bin::Or, y, x);
            let x_and_y = k.m.bin(k.b, Bin::And, x, y);
            let y_and_x = k.m.bin(k.b, Bin::And, y, x);
            for inner in [x_or_y, y_or_x] {
                for (lhs, rhs) in [(x, inner), (inner, x)] {
                    let inst = k.m.bin(k.b, Bin::And, lhs, rhs);
                    let V::Inst(id) = inst else { unreachable!() };
                    let mut ch = false;
                    assert_eq!(k.m.simplify(id, &mut ch), Some(x), "bits={bits} and-or absorb");
                }
            }
            for inner in [x_and_y, y_and_x] {
                for (lhs, rhs) in [(x, inner), (inner, x)] {
                    let inst = k.m.bin(k.b, Bin::Or, lhs, rhs);
                    let V::Inst(id) = inst else { unreachable!() };
                    let mut ch = false;
                    assert_eq!(k.m.simplify(id, &mut ch), Some(x), "bits={bits} or-and absorb");
                }
            }

            // Same-op idempotent absorption: `x & (x & y) -> x & y`, `x | (x | y) -> x | y`.
            for inner in [x_and_y, y_and_x] {
                for (lhs, rhs) in [(x, inner), (inner, x)] {
                    let inst = k.m.bin(k.b, Bin::And, lhs, rhs);
                    let V::Inst(id) = inst else { unreachable!() };
                    let mut ch = false;
                    assert_eq!(
                        k.m.simplify(id, &mut ch),
                        Some(inner),
                        "bits={bits} same-op and absorb"
                    );
                }
            }
            for inner in [x_or_y, y_or_x] {
                for (lhs, rhs) in [(x, inner), (inner, x)] {
                    let inst = k.m.bin(k.b, Bin::Or, lhs, rhs);
                    let V::Inst(id) = inst else { unreachable!() };
                    let mut ch = false;
                    assert_eq!(
                        k.m.simplify(id, &mut ch),
                        Some(inner),
                        "bits={bits} same-op or absorb"
                    );
                }
            }

            // Negative cases: XOR absorption, partial NOT, distinct SSA operands, undef/poison.
            let x_xor_y = k.m.bin(k.b, Bin::Xor, x, y);
            let y_xor_x = k.m.bin(k.b, Bin::Xor, y, x);
            let x_add_y = k.m.bin(k.b, Bin::Add, x, y);
            let y_or_z = k.m.bin(k.b, Bin::Or, y, z);
            let y_and_z = k.m.bin(k.b, Bin::And, y, z);
            let not_y = k.m.bin(k.b, Bin::Xor, y, all_k);
            let undef_w = k.m.undef(wt);
            let not_undef = k.m.bin(k.b, Bin::Xor, undef_w, all_k);
            let x_or_undef = k.m.bin(k.b, Bin::Or, x, undef_w);
            let x_and_undef = k.m.bin(k.b, Bin::And, x, undef_w);
            let sh_oob_k = k.m.k(wt, bits, u64::from(bits));
            let poison_sh = k.m.bin(k.b, Bin::Shl, x, sh_oob_k);
            let not_poison = k.m.bin(k.b, Bin::Xor, poison_sh, all_k);
            let x_or_poison = k.m.bin(k.b, Bin::Or, x, poison_sh);

            let mut refused = vec![
                // NO XOR absorption (outer XOR or inner XOR):
                k.m.bin(k.b, Bin::Xor, x, x_xor_y),
                k.m.bin(k.b, Bin::Xor, x_xor_y, x),
                k.m.bin(k.b, Bin::Xor, x, y_xor_x),
                k.m.bin(k.b, Bin::Xor, x, x_and_y),
                k.m.bin(k.b, Bin::Xor, x, x_or_y),
                k.m.bin(k.b, Bin::And, x, x_xor_y),
                k.m.bin(k.b, Bin::And, x_xor_y, x),
                k.m.bin(k.b, Bin::Or, x, x_xor_y),
                k.m.bin(k.b, Bin::Or, x_xor_y, x),
                // Mixed non-bitwise inner op:
                k.m.bin(k.b, Bin::And, x, x_add_y),
                k.m.bin(k.b, Bin::Or, x, x_add_y),
                // Distinct operands:
                k.m.bin(k.b, Bin::And, x, not_y),
                k.m.bin(k.b, Bin::Or, x, not_y),
                k.m.bin(k.b, Bin::Xor, x, not_y),
                k.m.bin(k.b, Bin::And, x, y_or_z),
                k.m.bin(k.b, Bin::Or, x, y_and_z),
                // Undef / poison:
                k.m.bin(k.b, Bin::And, undef_w, not_undef),
                k.m.bin(k.b, Bin::Or, undef_w, not_undef),
                k.m.bin(k.b, Bin::Xor, undef_w, not_undef),
                k.m.bin(k.b, Bin::And, x, x_or_undef),
                k.m.bin(k.b, Bin::Or, x, x_and_undef),
                k.m.bin(k.b, Bin::And, poison_sh, not_poison),
                k.m.bin(k.b, Bin::And, x, x_or_poison),
            ];
            if bits > 1 {
                // Partial NOT mask (all ^ 1): must NOT trigger complement.
                let partial_k = k.m.k(wt, bits, all ^ 1);
                let partial_not = k.m.bin(k.b, Bin::Xor, x, partial_k);
                refused.push(k.m.bin(k.b, Bin::And, x, partial_not));
                refused.push(k.m.bin(k.b, Bin::Or, x, partial_not));
                refused.push(k.m.bin(k.b, Bin::Xor, x, partial_not));
            }
            for (idx, v) in refused.into_iter().enumerate() {
                let V::Inst(id) = v else { unreachable!() };
                let mut ch = false;
                assert_eq!(
                    k.m.simplify(id, &mut ch),
                    None,
                    "bits={bits} negative case {idx} must not fold"
                );
                assert!(!ch, "bits={bits} negative case {idx} mutated");
            }
        }

        // 3. Mismatched widths: inner i16 Xor(x16, -1) widened via ZExt/SExt must not match i32.
        {
            let mut k = kit();
            let (i16t, i32t) = (k.m.int(16), k.m.int(32));
            let k0 = k.m.i32(0);
            let x32 = k.m.call(k.b, k.reads, vec![k0, k0]);
            let x16 = k.m.cast(k.b, Cast::Trunc, x32, i16t);
            let all16 = k.m.k(i16t, 16, 0xFFFF);
            let not16 = k.m.bin(k.b, Bin::Xor, x16, all16);
            let zext_not16 = k.m.cast(k.b, Cast::ZExt, not16, i32t);
            let sext_not16 = k.m.cast(k.b, Cast::SExt, not16, i32t);
            let and_z = k.m.bin(k.b, Bin::And, x32, zext_not16);
            let and_s = k.m.bin(k.b, Bin::And, x32, sext_not16);
            for v in [and_z, and_s] {
                let V::Inst(id) = v else { unreachable!() };
                let mut ch = false;
                assert_eq!(k.m.simplify(id, &mut ch), None);
                assert!(!ch);
            }
        }

        // 4. Floating-point fixtures: NaN payloads and ±0.0 remain completely untouched.
        {
            let mut k = kit();
            let f32t = k.m.float();
            let k0 = k.m.i32(0);
            let r = k.m.call(k.b, k.reads, vec![k0, k0]);
            let x = k.m.cast(k.b, Cast::Bitcast, r, f32t);
            let pos0 = k.m.f32(0x0000_0000);
            let neg0 = k.m.f32(0x8000_0000);
            let qnan = k.m.f32(0x7FC0_1234);
            let snan = k.m.f32(0x7F80_0001);
            let one = k.m.f32(1.0f32.to_bits());
            let fp_ops = [
                k.m.bin(k.b, Bin::Add, x, pos0),
                k.m.bin(k.b, Bin::Add, neg0, pos0),
                k.m.bin(k.b, Bin::Sub, x, pos0),
                k.m.bin(k.b, Bin::Mul, x, one),
                k.m.bin(k.b, Bin::Add, qnan, pos0),
                k.m.bin(k.b, Bin::Add, snan, neg0),
            ];
            for (idx, v) in fp_ops.into_iter().enumerate() {
                let V::Inst(id) = v else { unreachable!() };
                let mut ch = false;
                assert_eq!(
                    k.m.simplify(id, &mut ch),
                    None,
                    "FP fixture {idx} must never simplify in integer Op::Bin"
                );
                assert!(!ch);
            }
        }
    }
}
