//! Monotone forward-dataflow DXIL CFG lint for ray-query committed-hit reads.
//!
//! Committed ray-query state that depends on hit instance/geometry data
//! (`NEED_A_HIT`) is undefined after a miss and triggers device removal
//! (`0x887A0006`) on Intel Arc GPUs when read without a guarding
//! `CommittedStatus` check on the same ray-query handle generation.
//!
//! This module is pure `std` so it compiles inside `apps/larp/build.rs` with
//! zero `[build-dependencies]` and is directly unit-tested from
//! `apps/larp/tests/hit_lint.rs`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;

/// DXIL `RayQuery_State*` opcodes that require a committed hit:
/// - `188`: `CommittedObjectToWorld3x4`
/// - `189`: `CommittedWorldToObject3x4`
/// - `207`: `CommittedInstanceIndex`
/// - `208`: `CommittedInstanceID`
/// - `209`: `CommittedGeometryIndex`
/// - `210`: `CommittedPrimitiveIndex`
/// - `211`: `CommittedObjectRayOrigin`
/// - `212`: `CommittedObjectRayDirection`
/// - `215`: `CommittedInstanceContributionToHitGroupIndex`
///
/// `200` (`CommittedRayT`) is intentionally excluded because it is defined as
/// `tMax` on miss and legitimately read unguarded in replacement shaders.
pub(crate) const NEED_A_HIT: [u32; 9] = [188, 189, 207, 208, 209, 210, 211, 212, 215];

/// DXIL `RayQuery_CommittedStatus` opcode (`0` = nothing, `1` = triangle hit,
/// `2` = procedural primitive hit).
pub(crate) const COMMITTED_STATUS: u32 = 184;

const OP_ALLOCATE_RAY_QUERY: u32 = 178;
const OP_TRACE_RAY_INLINE: u32 = 179;
const OP_PROCEED: u32 = 180;
const OP_ABORT: u32 = 181;

/// Build-gate classification for a compiled replacement `.dxil`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VariantClass {
    /// `out/intel/` and `out/intel-hpg/` (including `heap-2097152/` subdirs):
    /// any open committed-hit read fails the build.
    Intel,
    /// Base and non-Intel variants (`out/`, `out/heap-2097152/`, `out/nvidia-od/`):
    /// reported in a single summary warning without breaking the build.
    Base,
}

/// Classifies `dxil_path` strictly by path components under `out_root`, never
/// by substring matching (so a workspace path containing `"intel"` cannot
/// misclassify a Base shader as Intel).
pub(crate) fn classify_variant(out_root: &Path, dxil_path: &Path) -> VariantClass {
    if dxil_path.starts_with(out_root.join("intel"))
        || dxil_path.starts_with(out_root.join("intel-hpg"))
    {
        VariantClass::Intel
    } else {
        VariantClass::Base
    }
}

/// A committed-hit state read reachable without a current-generation hit proof
/// on its ray-query handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenRead {
    pub function: String,
    pub block: String,
    pub opcode: u32,
    pub query: String,
    pub instruction: String,
}

impl fmt::Display for OpenRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "@{} block {} op {} query {}: {}",
            self.function, self.block, self.opcode, self.query, self.instruction
        )
    }
}

/// Fail-closed parse or CFG validation error on `dxc -dumpbin` disassembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LintError {
    EmptyDisassembly,
    NoFunctionsFound,
    MalformedFunctionHeader(String),
    UnterminatedFunction(String),
    UnterminatedSwitch {
        function: String,
        block: String,
    },
    DuplicateLabel {
        function: String,
        label: String,
    },
    MalformedInstruction {
        function: String,
        block: String,
        line: String,
    },
    MalformedTerminator {
        function: String,
        block: String,
        line: String,
    },
    MissingTerminator {
        function: String,
        block: String,
    },
    UnresolvedLabel {
        function: String,
        from_block: String,
        target: String,
    },
}

impl fmt::Display for LintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyDisassembly => write!(f, "empty dxc -dumpbin disassembly"),
            Self::NoFunctionsFound => write!(f, "no `define` function found in disassembly"),
            Self::MalformedFunctionHeader(line) => {
                write!(f, "malformed function header: {line}")
            }
            Self::UnterminatedFunction(func) => {
                write!(f, "unterminated function `@{func}` (missing closing `}}`)")
            }
            Self::UnterminatedSwitch { function, block } => {
                write!(f, "unterminated `switch` in @{function} block {block}")
            }
            Self::DuplicateLabel { function, label } => {
                write!(f, "duplicate block label `{label}` in @{function}")
            }
            Self::MalformedInstruction { function, block, line } => {
                write!(f, "malformed instruction in @{function} block {block}: {line}")
            }
            Self::MalformedTerminator { function, block, line } => {
                write!(f, "malformed terminator in @{function} block {block}: {line}")
            }
            Self::MissingTerminator { function, block } => {
                write!(f, "block `{block}` in @{function} has no terminator")
            }
            Self::UnresolvedLabel { function, from_block, target } => {
                write!(
                    f,
                    "unresolved label `%{target}` referenced from @{function} block {from_block}"
                )
            }
        }
    }
}

/// Analyzes `dxc -dumpbin` disassembly across all `define` functions and
/// returns all committed-hit reads reachable without a current-generation hit
/// proof on their ray-query handle.
pub(crate) fn lint_disassembly(text: &str) -> Result<Vec<OpenRead>, LintError> {
    if text.trim().is_empty() {
        return Err(LintError::EmptyDisassembly);
    }
    let functions = parse_module(text)?;
    if functions.is_empty() {
        return Err(LintError::NoFunctionsFound);
    }
    let mut findings = Vec::new();
    for func in &functions {
        analyze_function(func, &mut findings);
    }
    Ok(findings)
}

// ============================================================================
// IR representation
// ============================================================================

type BlockId = usize;
type HandleId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IcmpPred {
    Eq,
    Ne,
    Ugt,
    Uge,
    Ult,
    Ule,
    Sgt,
    Sge,
    Slt,
    Sle,
}

impl IcmpPred {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "eq" => Some(Self::Eq),
            "ne" => Some(Self::Ne),
            "ugt" => Some(Self::Ugt),
            "uge" => Some(Self::Uge),
            "ult" => Some(Self::Ult),
            "ule" => Some(Self::Ule),
            "sgt" => Some(Self::Sgt),
            "sge" => Some(Self::Sge),
            "slt" => Some(Self::Slt),
            "sle" => Some(Self::Sle),
            _ => None,
        }
    }

    fn swapped(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
            Self::Ugt => Self::Ult,
            Self::Uge => Self::Ule,
            Self::Ult => Self::Ugt,
            Self::Ule => Self::Uge,
            Self::Sgt => Self::Slt,
            Self::Sge => Self::Sle,
            Self::Slt => Self::Sgt,
            Self::Sle => Self::Sge,
        }
    }

    fn eval_i32(self, lhs: u32, rhs: u32) -> bool {
        match self {
            Self::Eq => lhs == rhs,
            Self::Ne => lhs != rhs,
            Self::Ugt => lhs > rhs,
            Self::Uge => lhs >= rhs,
            Self::Ult => lhs < rhs,
            Self::Ule => lhs <= rhs,
            Self::Sgt => (lhs as i32) > (rhs as i32),
            Self::Sge => (lhs as i32) >= (rhs as i32),
            Self::Slt => (lhs as i32) < (rhs as i32),
            Self::Sle => (lhs as i32) <= (rhs as i32),
        }
    }
}

#[derive(Debug, Clone)]
enum I32Operand {
    Ssa(String),
    Const(u32),
    Unknown,
}

#[derive(Debug, Clone)]
enum BoolOperand {
    Ssa(String),
    Const(bool),
    Unknown,
}

#[derive(Debug, Clone)]
struct PhiI1 {
    dst: String,
    incoming: Vec<(BoolOperand, BlockId)>,
}

#[derive(Debug, Clone)]
enum Instr {
    AllocRayQuery {
        handle: String,
    },
    KillRayQuery {
        lhs: Option<String>,
        handle: Option<String>,
    },
    CommittedStatus {
        dst: String,
        handle: Option<String>,
    },
    NeedHitRead {
        lhs: Option<String>,
        opcode: u32,
        handle: Option<String>,
        handle_display: String,
        raw_line: String,
    },
    IcmpI32 {
        dst: String,
        pred: IcmpPred,
        a: I32Operand,
        b: I32Operand,
    },
    IcmpI1 {
        dst: String,
        pred: IcmpPred,
        a: BoolOperand,
        b: BoolOperand,
    },
    AndI1 {
        dst: String,
        a: BoolOperand,
        b: BoolOperand,
    },
    OrI1 {
        dst: String,
        a: BoolOperand,
        b: BoolOperand,
    },
    XorI1 {
        dst: String,
        a: BoolOperand,
        b: BoolOperand,
    },
    SelectI1 {
        dst: String,
        cond: BoolOperand,
        if_true: BoolOperand,
        if_false: BoolOperand,
    },
    OtherDef {
        dst: String,
    },
}

#[derive(Debug, Clone)]
enum Terminator {
    Ret,
    Unreachable,
    Br(BlockId),
    CondBr {
        cond: BoolOperand,
        true_target: BlockId,
        false_target: BlockId,
    },
    Switch {
        val: I32Operand,
        default_target: BlockId,
        cases: Vec<(i128, BlockId)>,
    },
}

#[derive(Debug)]
struct BasicBlock {
    label: String,
    phi_i1s: Vec<PhiI1>,
    other_phi_defs: Vec<String>,
    instrs: Vec<Instr>,
    terminator: Terminator,
}

#[derive(Debug)]
struct Function {
    name: String,
    blocks: Vec<BasicBlock>,
    has_need_hit_reads: bool,
}

// ============================================================================
// Parser (fail-closed)
// ============================================================================

struct RawBlock {
    label: String,
    raw_phi_i1s: Vec<(String, Vec<(BoolOperand, String)>)>,
    raw_other_phi_preds: Vec<String>,
    other_phi_defs: Vec<String>,
    instrs: Vec<Instr>,
    raw_terminator: Option<RawTerminator>,
}

enum RawTerminator {
    Ret,
    Unreachable,
    Br(String),
    CondBr {
        cond: BoolOperand,
        true_target: String,
        false_target: String,
    },
    Switch {
        val: I32Operand,
        default_target: String,
        cases: Vec<(i128, String)>,
    },
}

fn parse_module(text: &str) -> Result<Vec<Function>, LintError> {
    let mut functions = Vec::new();
    let mut lines = text.lines();

    while let Some(raw_line) = lines.next() {
        let no_comment = strip_comment(raw_line).trim();
        if !no_comment.starts_with("define ") {
            continue;
        }
        let (func_name, implicit_entry) = parse_define_header(no_comment)?;
        let func = parse_function_body(&func_name, implicit_entry, &mut lines)?;
        functions.push(func);
    }

    Ok(functions)
}

fn parse_define_header(header: &str) -> Result<(String, String), LintError> {
    if !header.ends_with('{') {
        return Err(LintError::MalformedFunctionHeader(header.to_owned()));
    }
    let at_idx = header
        .find('@')
        .ok_or_else(|| LintError::MalformedFunctionHeader(header.to_owned()))?;
    let after_at = &header[at_idx + 1..];
    let (name_raw, rest) = if let Some(after_q) = after_at.strip_prefix('"') {
        let end_q = after_q
            .find('"')
            .ok_or_else(|| LintError::MalformedFunctionHeader(header.to_owned()))?;
        (&after_at[..end_q + 2], &after_q[end_q + 1..])
    } else {
        let end = after_at
            .find('(')
            .ok_or_else(|| LintError::MalformedFunctionHeader(header.to_owned()))?;
        (after_at[..end].trim(), &after_at[end..])
    };
    if name_raw.is_empty() {
        return Err(LintError::MalformedFunctionHeader(header.to_owned()));
    }
    let rest = rest.trim_start();
    if !rest.starts_with('(') {
        return Err(LintError::MalformedFunctionHeader(header.to_owned()));
    }
    let close_paren = find_matching_delim(rest, b'(', b')')
        .ok_or_else(|| LintError::MalformedFunctionHeader(header.to_owned()))?;
    let params_str = rest[1..close_paren].trim();
    let unnamed_params = count_unnamed_params(params_str);
    Ok((normalize_ident(name_raw).to_owned(), unnamed_params.to_string()))
}

fn count_unnamed_params(params_str: &str) -> usize {
    if params_str.is_empty() {
        return 0;
    }
    let mut unnamed = 0;
    for param in split_top_level(params_str, b',') {
        let p = param.trim();
        if p.is_empty() || p == "..." {
            continue;
        }
        let last_tok = p.split_whitespace().last().unwrap_or("");
        if !last_tok.starts_with('%') {
            unnamed += 1;
        }
    }
    unnamed
}

fn parse_function_body<'a>(
    func_name: &str,
    implicit_entry: String,
    lines: &mut impl Iterator<Item = &'a str>,
) -> Result<Function, LintError> {
    let mut blocks: Vec<RawBlock> = Vec::new();
    let mut seen_labels: HashSet<String> = HashSet::new();
    let mut current: Option<RawBlock> = None;
    let mut switch_buf: Option<String> = None;
    let mut closed = false;
    let mut has_need_hit_reads = false;

    for raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Check LLVM 3.7 numeric block label comment `; <label>:12` BEFORE stripping comments.
        if let Some(after) = trimmed.strip_prefix("; <label>:") {
            if switch_buf.is_some() {
                return Err(LintError::UnterminatedSwitch {
                    function: func_name.to_owned(),
                    block: current.as_ref().map_or_else(|| implicit_entry.clone(), |b| b.label.clone()),
                });
            }
            let raw_lbl = after
                .split(|c: char| c.is_whitespace() || c == ':' || c == ';')
                .next()
                .unwrap_or("");
            if raw_lbl.is_empty() {
                return Err(LintError::MalformedInstruction {
                    function: func_name.to_owned(),
                    block: current.as_ref().map_or_else(|| implicit_entry.clone(), |b| b.label.clone()),
                    line: trimmed.to_owned(),
                });
            }
            start_explicit_block(
                func_name,
                normalize_ident(raw_lbl).to_owned(),
                &mut current,
                &mut blocks,
                &mut seen_labels,
            )?;
            continue;
        }

        let no_comment = strip_comment(raw_line).trim();
        if no_comment.is_empty() {
            continue;
        }

        if no_comment == "}" {
            if switch_buf.is_some() {
                return Err(LintError::UnterminatedSwitch {
                    function: func_name.to_owned(),
                    block: current.as_ref().map_or_else(|| implicit_entry.clone(), |b| b.label.clone()),
                });
            }
            if let Some(block) = current.take() {
                if block.raw_terminator.is_none() {
                    return Err(LintError::MissingTerminator {
                        function: func_name.to_owned(),
                        block: block.label,
                    });
                }
                blocks.push(block);
            }
            closed = true;
            break;
        }

        // If we are inside a multi-line `switch`, keep accumulating until `]`.
        if let Some(mut buf) = switch_buf.take() {
            let clean_part = strip_trailing_metadata(no_comment).trim();
            buf.push(' ');
            buf.push_str(clean_part);
            if clean_part.ends_with(']') {
                let block = current.as_mut().expect("switch inside active block");
                let term = parse_switch(func_name, &block.label, &buf)?;
                block.raw_terminator = Some(term);
            } else {
                switch_buf = Some(buf);
            }
            continue;
        }

        // Explicit named or numeric label line (`for.body:`, `12:`, `"lbl":`).
        if let Some(label) = parse_explicit_label(no_comment) {
            start_explicit_block(func_name, label, &mut current, &mut blocks, &mut seen_labels)?;
            continue;
        }

        // Ensure an active block exists (implicit unlabeled entry block).
        if current.is_none() {
            if !seen_labels.insert(implicit_entry.clone()) {
                return Err(LintError::DuplicateLabel {
                    function: func_name.to_owned(),
                    label: implicit_entry,
                });
            }
            current = Some(RawBlock {
                label: implicit_entry.clone(),
                raw_phi_i1s: Vec::new(),
                raw_other_phi_preds: Vec::new(),
                other_phi_defs: Vec::new(),
                instrs: Vec::new(),
                raw_terminator: None,
            });
        }
        let block = current.as_mut().unwrap();
        if block.raw_terminator.is_some() {
            return Err(LintError::MalformedTerminator {
                function: func_name.to_owned(),
                block: block.label.clone(),
                line: no_comment.to_owned(),
            });
        }

        let clean = strip_trailing_metadata(no_comment).trim();

        // Multi-line or single-line `switch`.
        if clean.starts_with("switch ") {
            if clean.ends_with(']') {
                block.raw_terminator = Some(parse_switch(func_name, &block.label, clean)?);
            } else {
                switch_buf = Some(clean.to_owned());
            }
            continue;
        }

        // Other terminators.
        if let Some(term) = try_parse_terminator(func_name, &block.label, clean)? {
            block.raw_terminator = Some(term);
            continue;
        }

        // Non-terminator instruction.
        parse_instruction(func_name, block, clean, trimmed, &mut has_need_hit_reads)?;
    }

    if !closed {
        return Err(LintError::UnterminatedFunction(func_name.to_owned()));
    }
    if blocks.is_empty() {
        return Err(LintError::MissingTerminator {
            function: func_name.to_owned(),
            block: implicit_entry,
        });
    }

    // Resolve all label references strictly (fail closed on unresolved labels).
    let label_to_id: HashMap<&str, BlockId> = blocks
        .iter()
        .enumerate()
        .map(|(id, b)| (b.label.as_str(), id))
        .collect();

    let resolve = |from: &str, target: &str| -> Result<BlockId, LintError> {
        label_to_id.get(target).copied().ok_or_else(|| LintError::UnresolvedLabel {
            function: func_name.to_owned(),
            from_block: from.to_owned(),
            target: target.to_owned(),
        })
    };

    let mut resolved_blocks = Vec::with_capacity(blocks.len());
    for raw in &blocks {
        let mut phi_i1s = Vec::with_capacity(raw.raw_phi_i1s.len());
        for (dst, incoming_raw) in &raw.raw_phi_i1s {
            let mut incoming = Vec::with_capacity(incoming_raw.len());
            for (val, pred_lbl) in incoming_raw {
                let pred_id = resolve(&raw.label, pred_lbl)?;
                incoming.push((val.clone(), pred_id));
            }
            phi_i1s.push(PhiI1 { dst: dst.clone(), incoming });
        }
        for pred_lbl in &raw.raw_other_phi_preds {
            let _ = resolve(&raw.label, pred_lbl)?;
        }

        let terminator = match raw.raw_terminator.as_ref().expect("checked non-None") {
            RawTerminator::Ret => Terminator::Ret,
            RawTerminator::Unreachable => Terminator::Unreachable,
            RawTerminator::Br(t) => Terminator::Br(resolve(&raw.label, t)?),
            RawTerminator::CondBr { cond, true_target, false_target } => Terminator::CondBr {
                cond: cond.clone(),
                true_target: resolve(&raw.label, true_target)?,
                false_target: resolve(&raw.label, false_target)?,
            },
            RawTerminator::Switch { val, default_target, cases } => {
                let default_id = resolve(&raw.label, default_target)?;
                let mut resolved_cases = Vec::with_capacity(cases.len());
                for (case_val, target_lbl) in cases {
                    resolved_cases.push((*case_val, resolve(&raw.label, target_lbl)?));
                }
                Terminator::Switch {
                    val: val.clone(),
                    default_target: default_id,
                    cases: resolved_cases,
                }
            }
        };

        resolved_blocks.push(BasicBlock {
            label: raw.label.clone(),
            phi_i1s,
            other_phi_defs: raw.other_phi_defs.clone(),
            instrs: raw.instrs.clone(),
            terminator,
        });
    }

    Ok(Function {
        name: func_name.to_owned(),
        blocks: resolved_blocks,
        has_need_hit_reads,
    })
}

fn start_explicit_block(
    func_name: &str,
    label: String,
    current: &mut Option<RawBlock>,
    blocks: &mut Vec<RawBlock>,
    seen_labels: &mut HashSet<String>,
) -> Result<(), LintError> {
    if let Some(prev) = current.take() {
        if prev.raw_terminator.is_none() {
            return Err(LintError::MissingTerminator {
                function: func_name.to_owned(),
                block: prev.label,
            });
        }
        blocks.push(prev);
    }
    if !seen_labels.insert(label.clone()) {
        return Err(LintError::DuplicateLabel {
            function: func_name.to_owned(),
            label,
        });
    }
    *current = Some(RawBlock {
        label,
        raw_phi_i1s: Vec::new(),
        raw_other_phi_preds: Vec::new(),
        other_phi_defs: Vec::new(),
        instrs: Vec::new(),
        raw_terminator: None,
    });
    Ok(())
}

fn parse_explicit_label(no_comment: &str) -> Option<String> {
    let before_colon = no_comment.strip_suffix(':')?;
    if before_colon.is_empty() {
        return None;
    }
    if let Some(inner) = before_colon.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if !inner.contains('"') {
            return Some(normalize_ident(before_colon).to_owned());
        }
        return None;
    }
    if before_colon.chars().any(|c| {
        c.is_whitespace() || matches!(c, '=' | '(' | ')' | '%' | '@' | ',' | ';' | '"' | '[' | ']')
    }) {
        return None;
    }
    Some(normalize_ident(before_colon).to_owned())
}

fn try_parse_terminator(
    func_name: &str,
    block_label: &str,
    clean: &str,
) -> Result<Option<RawTerminator>, LintError> {
    let err = || LintError::MalformedTerminator {
        function: func_name.to_owned(),
        block: block_label.to_owned(),
        line: clean.to_owned(),
    };

    if clean == "ret" || clean.starts_with("ret ") {
        return Ok(Some(RawTerminator::Ret));
    }
    if clean == "unreachable" {
        return Ok(Some(RawTerminator::Unreachable));
    }
    if let Some(rest) = clean.strip_prefix("br ") {
        let rest = rest.trim();
        if let Some(target_raw) = rest.strip_prefix("label ") {
            let (lbl, tail) = parse_label_ref(target_raw.trim()).ok_or_else(err)?;
            if !tail.trim().is_empty() {
                return Err(err());
            }
            return Ok(Some(RawTerminator::Br(lbl)));
        }
        if let Some(after_i1) = rest.strip_prefix("i1 ") {
            let parts = split_top_level(after_i1, b',');
            if parts.len() != 3 {
                return Err(err());
            }
            let cond = parse_bool_operand(parts[0].trim()).ok_or_else(err)?;
            let true_lbl = parse_exact_label_arg(parts[1].trim()).ok_or_else(err)?;
            let false_lbl = parse_exact_label_arg(parts[2].trim()).ok_or_else(err)?;
            return Ok(Some(RawTerminator::CondBr {
                cond,
                true_target: true_lbl,
                false_target: false_lbl,
            }));
        }
        return Err(err());
    }

    // Fail closed on any unrecognized LLVM terminator opcode.
    let first_word = clean.split_whitespace().next().unwrap_or("");
    if matches!(
        first_word,
        "indirectbr" | "invoke" | "resume" | "catchswitch" | "catchret" | "cleanupret"
    ) {
        return Err(err());
    }

    Ok(None)
}

fn parse_switch(func_name: &str, block_label: &str, text: &str) -> Result<RawTerminator, LintError> {
    let err = || LintError::MalformedTerminator {
        function: func_name.to_owned(),
        block: block_label.to_owned(),
        line: text.to_owned(),
    };

    let after_kw = text.strip_prefix("switch ").ok_or_else(err)?.trim();
    let open_bracket = find_top_level_byte(after_kw, b'[').ok_or_else(err)?;
    let close_bracket = find_matching_delim(&after_kw[open_bracket..], b'[', b']')
        .map(|off| open_bracket + off)
        .ok_or_else(err)?;
    if !after_kw[close_bracket + 1..].trim().is_empty() {
        return Err(err());
    }

    let header = after_kw[..open_bracket].trim();
    let header_parts = split_top_level(header, b',');
    if header_parts.len() != 2 {
        return Err(err());
    }
    let ty_and_val = header_parts[0].trim();
    let (ty, val_str) = ty_and_val.split_once(char::is_whitespace).ok_or_else(err)?;
    let val = if ty == "i32" {
        parse_i32_operand(val_str.trim())
    } else {
        I32Operand::Unknown
    };
    let default_target = parse_exact_label_arg(header_parts[1].trim()).ok_or_else(err)?;

    let body = after_kw[open_bracket + 1..close_bracket].trim();
    let mut cases = Vec::new();
    let mut cursor = body;
    while !cursor.is_empty() {
        let comma = find_top_level_byte(cursor, b',').ok_or_else(err)?;
        let lhs_case = cursor[..comma].trim();
        let (_case_ty, case_int_str) =
            lhs_case.split_once(char::is_whitespace).ok_or_else(err)?;
        let case_val = case_int_str.trim().parse::<i128>().map_err(|_| err())?;
        let after_comma = cursor[comma + 1..].trim_start();
        let after_label_kw = after_comma.strip_prefix("label ").ok_or_else(err)?.trim_start();
        let (target_lbl, rest) = parse_label_ref(after_label_kw).ok_or_else(err)?;
        cases.push((case_val, target_lbl));
        cursor = rest.trim_start();
    }

    Ok(RawTerminator::Switch { val, default_target, cases })
}

fn parse_instruction(
    func_name: &str,
    block: &mut RawBlock,
    clean: &str,
    orig_trimmed: &str,
    has_need_hit_reads: &mut bool,
) -> Result<(), LintError> {
    let err = || LintError::MalformedInstruction {
        function: func_name.to_owned(),
        block: block.label.clone(),
        line: clean.to_owned(),
    };

    let (lhs, rhs) = split_assignment(clean);

    // Handle `phi` instructions (must come before general non-phi tracking).
    if let Some(after_phi) = rhs.strip_prefix("phi ") {
        let dst = lhs.ok_or_else(err)?;
        if let Some(after_i1) = after_phi.trim_start().strip_prefix("i1 ") {
            let incoming = parse_phi_i1_entries(after_i1).ok_or_else(err)?;
            block.raw_phi_i1s.push((dst, incoming));
        } else {
            let preds = parse_phi_pred_labels(after_phi).ok_or_else(err)?;
            block.raw_other_phi_preds.extend(preds);
            block.other_phi_defs.push(dst);
        }
        return Ok(());
    }

    // Check for any DXIL ray-query intrinsic call (fail closed on malformed syntax).
    if rhs.contains("@dx.op.allocateRayQuery") || rhs.contains("@dx.op.rayQuery_") {
        let (callee, args) = parse_dxil_call(rhs).ok_or_else(err)?;
        if args.is_empty() {
            return Err(err());
        }
        let op_arg = args[0].trim();
        let opcode = op_arg
            .strip_prefix("i32 ")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .ok_or_else(err)?;

        if callee == "allocateRayQuery" {
            if opcode != OP_ALLOCATE_RAY_QUERY {
                return Err(err());
            }
            let handle = lhs.ok_or_else(err)?;
            block.instrs.push(Instr::AllocRayQuery { handle });
            return Ok(());
        }

        if args.len() < 2 {
            return Err(err());
        }
        let handle_arg = args[1].trim().strip_prefix("i32 ").ok_or_else(err)?.trim();
        let handle = parse_ssa_ref(handle_arg);

        match opcode {
            OP_TRACE_RAY_INLINE | OP_PROCEED | OP_ABORT => {
                block.instrs.push(Instr::KillRayQuery { lhs, handle });
            }
            COMMITTED_STATUS => {
                if let Some(dst) = lhs {
                    block.instrs.push(Instr::CommittedStatus { dst, handle });
                }
            }
            op if NEED_A_HIT.contains(&op) => {
                *has_need_hit_reads = true;
                block.instrs.push(Instr::NeedHitRead {
                    lhs,
                    opcode: op,
                    handle,
                    handle_display: handle_arg.to_owned(),
                    raw_line: orig_trimmed.to_owned(),
                });
            }
            _ => {
                // Other ray-query ops (including 182/183 Commit*, 200 CommittedRayT,
                // candidate state reads) do NOT prove committed status.
                if let Some(dst) = lhs {
                    block.instrs.push(Instr::OtherDef { dst });
                }
            }
        }
        return Ok(());
    }

    let Some(dst) = lhs else {
        return Ok(());
    };

    // Boolean & integer comparison instructions used by DXC -O3 guards.
    if let Some(after_icmp) = rhs.strip_prefix("icmp ") {
        let mut parts = after_icmp.trim_start().splitn(3, char::is_whitespace);
        let pred_str = parts.next().unwrap_or("");
        let ty_str = parts.next().unwrap_or("");
        let operands_str = parts.next().unwrap_or("").trim();
        if let Some(pred) = IcmpPred::parse(pred_str) {
            if ty_str == "i32" {
                let ops = split_top_level(operands_str, b',');
                if ops.len() == 2 {
                    block.instrs.push(Instr::IcmpI32 {
                        dst,
                        pred,
                        a: parse_i32_operand(ops[0].trim()),
                        b: parse_i32_operand(ops[1].trim()),
                    });
                    return Ok(());
                }
            } else if ty_str == "i1" {
                let ops = split_top_level(operands_str, b',');
                if ops.len() == 2
                    && let (Some(a), Some(b)) =
                        (parse_bool_operand(ops[0].trim()), parse_bool_operand(ops[1].trim()))
                {
                    block.instrs.push(Instr::IcmpI1 { dst, pred, a, b });
                    return Ok(());
                }
            }
        }
    } else if let Some(after_and) = rhs.strip_prefix("and i1 ") {
        let ops = split_top_level(after_and, b',');
        if ops.len() == 2
            && let (Some(a), Some(b)) =
                (parse_bool_operand(ops[0].trim()), parse_bool_operand(ops[1].trim()))
        {
            block.instrs.push(Instr::AndI1 { dst, a, b });
            return Ok(());
        }
    } else if let Some(after_or) = rhs.strip_prefix("or i1 ") {
        let ops = split_top_level(after_or, b',');
        if ops.len() == 2
            && let (Some(a), Some(b)) =
                (parse_bool_operand(ops[0].trim()), parse_bool_operand(ops[1].trim()))
        {
            block.instrs.push(Instr::OrI1 { dst, a, b });
            return Ok(());
        }
    } else if let Some(after_xor) = rhs.strip_prefix("xor i1 ") {
        let ops = split_top_level(after_xor, b',');
        if ops.len() == 2
            && let (Some(a), Some(b)) =
                (parse_bool_operand(ops[0].trim()), parse_bool_operand(ops[1].trim()))
        {
            block.instrs.push(Instr::XorI1 { dst, a, b });
            return Ok(());
        }
    } else if let Some(after_sel) = rhs.strip_prefix("select i1 ") {
        let ops = split_top_level(after_sel, b',');
        if ops.len() == 3
            && let Some(t_str) = ops[1].trim().strip_prefix("i1 ")
            && let Some(f_str) = ops[2].trim().strip_prefix("i1 ")
            && let (Some(cond), Some(if_true), Some(if_false)) = (
                parse_bool_operand(ops[0].trim()),
                parse_bool_operand(t_str.trim()),
                parse_bool_operand(f_str.trim()),
            )
        {
            block.instrs.push(Instr::SelectI1 { dst, cond, if_true, if_false });
            return Ok(());
        }
    }

    block.instrs.push(Instr::OtherDef { dst });
    Ok(())
}

fn parse_dxil_call(rhs: &str) -> Option<(&str, Vec<&str>)> {
    let trimmed = rhs.trim_start();
    if !(trimmed.starts_with("call ")
        || trimmed.starts_with("tail call ")
        || trimmed.starts_with("musttail call ")
        || trimmed.starts_with("notail call "))
    {
        return None;
    }
    let idx = trimmed.find("@dx.op.")?;
    let after_prefix = &trimmed[idx + "@dx.op.".len()..];
    let open = after_prefix.find('(')?;
    let callee = &after_prefix[..open];
    if callee.is_empty() {
        return None;
    }
    let close = find_matching_delim(&after_prefix[open..], b'(', b')')?;
    // Allow optional trailing call attributes (e.g. `#0`), but no stray args.
    let inner = &after_prefix[open + 1..open + close];
    Some((callee, split_top_level(inner, b',')))
}

fn parse_phi_i1_entries(text: &str) -> Option<Vec<(BoolOperand, String)>> {
    let mut out = Vec::new();
    let mut cursor = text.trim();
    while !cursor.is_empty() {
        if !cursor.starts_with('[') {
            return None;
        }
        let close = find_matching_delim(cursor, b'[', b']')?;
        let inner = cursor[1..close].trim();
        let parts = split_top_level(inner, b',');
        if parts.len() != 2 {
            return None;
        }
        let val = parse_bool_operand(parts[0].trim())?;
        let (pred, tail) = parse_label_ref(parts[1].trim())?;
        if !tail.trim().is_empty() {
            return None;
        }
        out.push((val, pred));
        cursor = cursor[close + 1..].trim_start();
        if cursor.is_empty() {
            break;
        }
        cursor = cursor.strip_prefix(',')?.trim_start();
    }
    (!out.is_empty()).then_some(out)
}

fn parse_phi_pred_labels(after_phi: &str) -> Option<Vec<String>> {
    // Skip past the phi value type (which may itself contain `[N x ty]`) to the
    // first top-level `[ val, %pred ]` incoming entry (identified by a top-level `,`).
    let mut scan = after_phi;
    let first_entry = loop {
        let open = find_top_level_byte(scan, b'[')?;
        let close = find_matching_delim(&scan[open..], b'[', b']')?;
        let inner = &scan[open + 1..open + close];
        if find_top_level_byte(inner, b',').is_some() {
            break &scan[open..];
        }
        scan = &scan[open + close + 1..];
    };
    let mut cursor = first_entry.trim();
    let mut preds = Vec::new();
    while !cursor.is_empty() {
        if !cursor.starts_with('[') {
            return None;
        }
        let close = find_matching_delim(cursor, b'[', b']')?;
        let inner = cursor[1..close].trim();
        let parts = split_top_level(inner, b',');
        if parts.len() < 2 {
            return None;
        }
        let last = parts.last()?.trim();
        let (pred, tail) = parse_label_ref(last)?;
        if !tail.trim().is_empty() {
            return None;
        }
        preds.push(pred);
        cursor = cursor[close + 1..].trim_start();
        if cursor.is_empty() {
            break;
        }
        cursor = cursor.strip_prefix(',')?.trim_start();
    }
    (!preds.is_empty()).then_some(preds)
}

// ============================================================================
// Low-level lexical helpers
// ============================================================================

/// Strips `; comment` outside double-quoted strings.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b';' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Strips trailing LLVM instruction metadata attachments (e.g. `, !dx.precise !21`,
/// `, !dx.controlflow.hints !22`) at top-level nesting depth.
fn strip_trailing_metadata(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_quotes = false;
    let mut depth: usize = 0;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b'(' | b'[' | b'{' if !in_quotes => depth += 1,
            b')' | b']' | b'}' if !in_quotes => depth = depth.saturating_sub(1),
            b',' if !in_quotes && depth == 0 => {
                if s[i + 1..].trim_start().starts_with('!') {
                    return &s[..i];
                }
            }
            _ => {}
        }
    }
    s
}

/// Normalizes an LLVM identifier (without leading `%` or `@`): unquotes simple
/// named identifiers like `"lbl"` so `"lbl":` matches `%lbl` and `%"lbl"`, while
/// preserving quoted digit-only names (`"0"` distinct from unnamed `%0`) and
/// names with spaces/punctuation.
fn normalize_ident(raw: &str) -> &str {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        && !inner.is_empty()
        && !inner.bytes().all(|b| b.is_ascii_digit())
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'$' | b'.' | b'_'))
    {
        inner
    } else {
        raw
    }
}

fn split_assignment(clean: &str) -> (Option<String>, &str) {
    if !clean.starts_with('%') {
        return (None, clean);
    }
    let Some((lhs_raw, rhs)) = clean.split_once(" = ") else {
        return (None, clean);
    };
    let Some(name) = parse_ssa_ref(lhs_raw.trim()) else {
        return (None, clean);
    };
    (Some(name), rhs.trim_start())
}

fn parse_ssa_ref(tok: &str) -> Option<String> {
    let rest = tok.strip_prefix('%')?;
    if rest.is_empty() {
        return None;
    }
    if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if !inner.contains('"') {
            return Some(normalize_ident(rest).to_owned());
        }
        return None;
    }
    if rest.chars().any(|c| c.is_whitespace() || matches!(c, ',' | ')' | ']' | ';')) {
        return None;
    }
    Some(normalize_ident(rest).to_owned())
}

fn parse_label_ref(text: &str) -> Option<(String, &str)> {
    let after_pct = text.strip_prefix('%')?;
    if let Some(after_q) = after_pct.strip_prefix('"') {
        let end_q = after_q.find('"')?;
        let raw = &after_pct[..end_q + 2];
        let rest = &after_q[end_q + 1..];
        Some((normalize_ident(raw).to_owned(), rest))
    } else {
        let end = after_pct
            .find(|c: char| c.is_whitespace() || matches!(c, ',' | ']' | ')' | ';'))
            .unwrap_or(after_pct.len());
        if end == 0 {
            return None;
        }
        let raw = &after_pct[..end];
        Some((normalize_ident(raw).to_owned(), &after_pct[end..]))
    }
}

fn parse_exact_label_arg(arg: &str) -> Option<String> {
    let after = arg.strip_prefix("label ")?.trim_start();
    let (lbl, tail) = parse_label_ref(after)?;
    tail.trim().is_empty().then_some(lbl)
}

fn parse_i32_operand(tok: &str) -> I32Operand {
    if let Some(ssa) = parse_ssa_ref(tok) {
        return I32Operand::Ssa(ssa);
    }
    if let Ok(v) = tok.parse::<i64>()
        && v >= i64::from(i32::MIN)
        && v <= i64::from(u32::MAX)
    {
        return I32Operand::Const(v as u32);
    }
    I32Operand::Unknown
}

fn parse_bool_operand(tok: &str) -> Option<BoolOperand> {
    if tok.is_empty() {
        return None;
    }
    match tok {
        "true" | "1" => Some(BoolOperand::Const(true)),
        "false" | "0" => Some(BoolOperand::Const(false)),
        "undef" | "poison" => Some(BoolOperand::Unknown),
        _ => parse_ssa_ref(tok).map(BoolOperand::Ssa),
    }
}

fn find_matching_delim(s: &str, open: u8, close: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first().copied() != Some(open) {
        return None;
    }
    let mut in_quotes = false;
    let mut depth: usize = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes {
            if b == open {
                depth += 1;
            } else if b == close {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
    }
    None
}

fn find_top_level_byte(s: &str, needle: u8) -> Option<usize> {
    let mut in_quotes = false;
    let mut depth: usize = 0;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes {
            if depth == 0 && b == needle {
                return Some(i);
            }
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    None
}

fn split_top_level(s: &str, sep: u8) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut depth: usize = 0;
    let mut start = 0;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                x if x == sep && depth == 0 => {
                    out.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
    }
    out.push(&s[start..]);
    out
}

// ============================================================================
// Monotone forward worklist dataflow
// ============================================================================

/// Bitset over the function's `allocateRayQuery` handles (arbitrary count).
#[derive(Clone, PartialEq, Eq, Debug)]
struct HandleSet {
    words: Vec<u64>,
}

impl HandleSet {
    fn empty(num_handles: usize) -> Self {
        Self { words: vec![0; num_handles.div_ceil(64)] }
    }

    fn singleton(num_handles: usize, id: HandleId) -> Self {
        let mut s = Self::empty(num_handles);
        s.insert(id);
        s
    }

    fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }

    fn contains(&self, id: HandleId) -> bool {
        (self.words[id / 64] & (1u64 << (id % 64))) != 0
    }

    fn insert(&mut self, id: HandleId) {
        self.words[id / 64] |= 1u64 << (id % 64);
    }

    fn remove(&mut self, id: HandleId) {
        self.words[id / 64] &= !(1u64 << (id % 64));
    }

    fn clear(&mut self) {
        self.words.fill(0);
    }

    fn intersect(&self, other: &Self) -> Self {
        Self {
            words: self.words.iter().zip(&other.words).map(|(&a, &b)| a & b).collect(),
        }
    }

    fn union(&self, other: &Self) -> Self {
        Self {
            words: self.words.iter().zip(&other.words).map(|(&a, &b)| a | b).collect(),
        }
    }
}

/// Must-analysis fact over handles.
/// `Impossible` is Top (identity of `meet` / intersection, absorber of `and_combine` / union).
#[derive(Clone, PartialEq, Eq, Debug)]
enum FactSet {
    Impossible,
    Handles(HandleSet),
}

impl FactSet {
    fn empty(num_handles: usize) -> Self {
        Self::Handles(HandleSet::empty(num_handles))
    }

    fn singleton(num_handles: usize, id: HandleId) -> Self {
        Self::Handles(HandleSet::singleton(num_handles, id))
    }

    fn is_empty_handles(&self) -> bool {
        matches!(self, Self::Handles(h) if h.is_empty())
    }

    /// Path join (meet): intersection, with `Impossible` as Top/identity.
    fn meet(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Impossible, x) | (x, Self::Impossible) => x.clone(),
            (Self::Handles(a), Self::Handles(b)) => Self::Handles(a.intersect(b)),
        }
    }

    /// Conjunction (both facts hold simultaneously): union, with `Impossible` absorbing.
    fn and_combine(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Impossible, _) | (_, Self::Impossible) => Self::Impossible,
            (Self::Handles(a), Self::Handles(b)) => Self::Handles(a.union(b)),
        }
    }

    fn kill(&mut self, id: HandleId) {
        if let Self::Handles(h) = self {
            h.remove(id);
        }
    }

    fn kill_all(&mut self) {
        if let Self::Handles(h) = self {
            h.clear();
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct BoolFact {
    on_true: FactSet,
    on_false: FactSet,
}

impl BoolFact {
    fn unknown(num_handles: usize) -> Self {
        Self {
            on_true: FactSet::empty(num_handles),
            on_false: FactSet::empty(num_handles),
        }
    }

    fn const_bool(num_handles: usize, val: bool) -> Self {
        if val {
            Self {
                on_true: FactSet::empty(num_handles),
                on_false: FactSet::Impossible,
            }
        } else {
            Self {
                on_true: FactSet::Impossible,
                on_false: FactSet::empty(num_handles),
            }
        }
    }

    fn is_trivial(&self) -> bool {
        self.on_true.is_empty_handles() && self.on_false.is_empty_handles()
    }

    fn negated(&self) -> Self {
        Self {
            on_true: self.on_false.clone(),
            on_false: self.on_true.clone(),
        }
    }

    fn meet(&self, other: &Self) -> Self {
        Self {
            on_true: self.on_true.meet(&other.on_true),
            on_false: self.on_false.meet(&other.on_false),
        }
    }

    fn kill(&mut self, id: HandleId) {
        self.on_true.kill(id);
        self.on_false.kill(id);
    }

    fn kill_all(&mut self) {
        self.on_true.kill_all();
        self.on_false.kill_all();
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct DataflowState {
    proven: HandleSet,
    /// SSA values still holding the current-generation `CommittedStatus(handle)`.
    status_live: HashMap<String, HandleId>,
    /// Non-trivial boolean predicate facts still valid for current handle generations.
    bool_facts: HashMap<String, BoolFact>,
}

impl DataflowState {
    fn empty(num_handles: usize) -> Self {
        Self {
            proven: HandleSet::empty(num_handles),
            status_live: HashMap::new(),
            bool_facts: HashMap::new(),
        }
    }

    fn meet(&self, other: &Self, num_handles: usize) -> Self {
        let proven = self.proven.intersect(&other.proven);
        let mut status_live = HashMap::new();
        for (k, &h1) in &self.status_live {
            if other.status_live.get(k) == Some(&h1) {
                status_live.insert(k.clone(), h1);
            }
        }
        let mut bool_facts = HashMap::new();
        for (k, f1) in &self.bool_facts {
            if let Some(f2) = other.bool_facts.get(k) {
                let merged = f1.meet(f2);
                if !merged.is_trivial() {
                    bool_facts.insert(k.clone(), merged);
                }
            }
        }
        // Any key only present in one side meets with trivial `(Handles(∅), Handles(∅))`:
        // `Impossible ⊓ Handles(∅) = Handles(∅)` and `Handles(A) ⊓ Handles(∅) = Handles(∅)`,
        // so the result is always trivial and omitted.
        let _ = num_handles;
        Self { proven, status_live, bool_facts }
    }

    fn kill_handle(&mut self, id: HandleId) {
        self.proven.remove(id);
        self.status_live.retain(|_, &mut h| h != id);
        self.bool_facts.retain(|_, fact| {
            fact.kill(id);
            !fact.is_trivial()
        });
    }

    fn kill_all_handles(&mut self) {
        self.proven.clear();
        self.status_live.clear();
        self.bool_facts.retain(|_, fact| {
            fact.kill_all();
            !fact.is_trivial()
        });
    }

    fn clear_ssa(&mut self, ssa: &str) {
        self.status_live.remove(ssa);
        self.bool_facts.remove(ssa);
    }

    fn set_bool_fact(&mut self, dst: &str, fact: BoolFact) {
        self.status_live.remove(dst);
        if fact.is_trivial() {
            self.bool_facts.remove(dst);
        } else {
            self.bool_facts.insert(dst.to_owned(), fact);
        }
    }

    fn eval_bool(&self, op: &BoolOperand, num_handles: usize) -> BoolFact {
        match op {
            BoolOperand::Const(v) => BoolFact::const_bool(num_handles, *v),
            BoolOperand::Ssa(name) => self
                .bool_facts
                .get(name)
                .cloned()
                .unwrap_or_else(|| BoolFact::unknown(num_handles)),
            BoolOperand::Unknown => BoolFact::unknown(num_handles),
        }
    }
}

fn analyze_function(func: &Function, findings: &mut Vec<OpenRead>) {
    if !func.has_need_hit_reads {
        return;
    }

    // Collect distinct handles directly created by `allocateRayQuery` (178).
    // Any handle produced by `phi`, `select`, parameter, or unknown remains
    // unallocated and therefore permanently unproven (and killing one kills all).
    let mut handle_ids: HashMap<&str, HandleId> = HashMap::new();
    for block in &func.blocks {
        for instr in &block.instrs {
            if let Instr::AllocRayQuery { handle } = instr {
                let next_id = handle_ids.len();
                handle_ids.entry(handle.as_str()).or_insert(next_id);
            }
        }
    }
    let num_handles = handle_ids.len();
    let num_blocks = func.blocks.len();

    // Incoming edge states per block: `incoming[target][pred] = EdgeState`.
    let mut incoming: Vec<HashMap<BlockId, DataflowState>> = vec![HashMap::new(); num_blocks];
    let mut block_in: Vec<Option<DataflowState>> = vec![None; num_blocks];
    let mut in_queue = vec![false; num_blocks];
    let mut worklist = VecDeque::new();

    // Entry block (BlockId 0) starts reachable with empty proven set.
    block_in[0] = Some(DataflowState::empty(num_handles));
    worklist.push_back(0);
    in_queue[0] = true;

    while let Some(bid) = worklist.pop_front() {
        in_queue[bid] = false;

        let state_after_phis = if bid == 0 {
            // Entry block has no predecessors in valid LLVM IR; if synthetic IR
            // branches back to entry, meet empty entry state with incoming edges.
            let mut merged = DataflowState::empty(num_handles);
            for edge in incoming[0].values() {
                merged = merged.meet(edge, num_handles);
            }
            apply_phis(&func.blocks[0], &incoming[0], merged, num_handles)
        } else {
            let Some(merged) = compute_block_entry(&func.blocks[bid], &incoming[bid], num_handles)
            else {
                continue;
            };
            merged
        };

        block_in[bid] = Some(state_after_phis.clone());

        let mut state = state_after_phis;
        for instr in &func.blocks[bid].instrs {
            transfer_instr(instr, &mut state, &handle_ids, num_handles);
        }

        // Compute outgoing edge states (merging multiple switch/branch edges to
        // the same successor via `meet`).
        let mut out_edges: HashMap<BlockId, DataflowState> = HashMap::new();
        emit_terminator_edges(
            &func.blocks[bid].terminator,
            &state,
            num_handles,
            &mut out_edges,
        );

        for (target, edge_state) in out_edges {
            let changed = match incoming[target].get(&bid) {
                Some(prev) => prev != &edge_state,
                None => true,
            };
            if changed {
                incoming[target].insert(bid, edge_state);
                if !in_queue[target] {
                    in_queue[target] = true;
                    worklist.push_back(target);
                }
            }
        }
    }

    // Final single verification pass using the converged fixed-point states.
    for (bid, block) in func.blocks.iter().enumerate() {
        let Some(mut state) = block_in[bid].clone() else {
            // Unreachable block from entry.
            continue;
        };
        for instr in &block.instrs {
            if let Instr::NeedHitRead { opcode, handle, handle_display, raw_line, .. } = instr {
                let proven = handle
                    .as_deref()
                    .and_then(|name| handle_ids.get(name).copied())
                    .is_some_and(|id| state.proven.contains(id));
                if !proven {
                    findings.push(OpenRead {
                        function: func.name.clone(),
                        block: block.label.clone(),
                        opcode: *opcode,
                        query: handle_display.clone(),
                        instruction: raw_line.clone(),
                    });
                }
            }
            transfer_instr(instr, &mut state, &handle_ids, num_handles);
        }
    }
}

fn compute_block_entry(
    block: &BasicBlock,
    edges: &HashMap<BlockId, DataflowState>,
    num_handles: usize,
) -> Option<DataflowState> {
    let mut iter = edges.values();
    let first = iter.next()?.clone();
    let merged = iter.fold(first, |acc, s| acc.meet(s, num_handles));
    Some(apply_phis(block, edges, merged, num_handles))
}

fn apply_phis(
    block: &BasicBlock,
    edges: &HashMap<BlockId, DataflowState>,
    mut state: DataflowState,
    num_handles: usize,
) -> DataflowState {
    // Evaluate all `phi` nodes simultaneously against the incoming edge states.
    let mut phi_updates: Vec<(String, BoolFact)> = Vec::with_capacity(block.phi_i1s.len());
    for phi in &block.phi_i1s {
        let mut combined_true = FactSet::Impossible;
        let mut combined_false = FactSet::Impossible;
        let mut any_reachable = false;
        for (val, pred_id) in &phi.incoming {
            let Some(edge_state) = edges.get(pred_id) else {
                continue;
            };
            any_reachable = true;
            let val_fact = edge_state.eval_bool(val, num_handles);
            let edge_proven = FactSet::Handles(edge_state.proven.clone());
            combined_true = combined_true.meet(&edge_proven.and_combine(&val_fact.on_true));
            combined_false = combined_false.meet(&edge_proven.and_combine(&val_fact.on_false));
        }
        let fact = if any_reachable {
            BoolFact { on_true: combined_true, on_false: combined_false }
        } else {
            BoolFact::unknown(num_handles)
        };
        phi_updates.push((phi.dst.clone(), fact));
    }

    for dst in &block.other_phi_defs {
        state.clear_ssa(dst);
    }
    for (dst, fact) in phi_updates {
        state.set_bool_fact(&dst, fact);
    }
    state
}

fn transfer_instr(
    instr: &Instr,
    state: &mut DataflowState,
    handle_ids: &HashMap<&str, HandleId>,
    num_handles: usize,
) {
    match instr {
        Instr::AllocRayQuery { handle } => {
            state.clear_ssa(handle);
            if let Some(&id) = handle_ids.get(handle.as_str()) {
                state.kill_handle(id);
            }
        }
        Instr::KillRayQuery { lhs, handle } => {
            if let Some(dst) = lhs {
                state.clear_ssa(dst);
            }
            match handle.as_deref().and_then(|h| handle_ids.get(h).copied()) {
                Some(id) => state.kill_handle(id),
                // Conservative: killing a handle from phi/select/unknown may alias any query.
                None => state.kill_all_handles(),
            }
        }
        Instr::CommittedStatus { dst, handle } => {
            state.clear_ssa(dst);
            if let Some(id) = handle.as_deref().and_then(|h| handle_ids.get(h).copied()) {
                state.status_live.insert(dst.clone(), id);
            }
        }
        Instr::NeedHitRead { lhs, .. } => {
            if let Some(dst) = lhs {
                state.clear_ssa(dst);
            }
        }
        Instr::IcmpI32 { dst, pred, a, b } => {
            let fact = eval_icmp_i32(*pred, a, b, state, num_handles);
            state.set_bool_fact(dst, fact);
        }
        Instr::IcmpI1 { dst, pred, a, b } => {
            let fact = eval_icmp_i1(*pred, a, b, state, num_handles);
            state.set_bool_fact(dst, fact);
        }
        Instr::AndI1 { dst, a, b } => {
            let fa = state.eval_bool(a, num_handles);
            let fb = state.eval_bool(b, num_handles);
            let fact = BoolFact {
                on_true: fa.on_true.and_combine(&fb.on_true),
                on_false: fa.on_false.meet(&fb.on_false),
            };
            state.set_bool_fact(dst, fact);
        }
        Instr::OrI1 { dst, a, b } => {
            let fa = state.eval_bool(a, num_handles);
            let fb = state.eval_bool(b, num_handles);
            let fact = BoolFact {
                on_true: fa.on_true.meet(&fb.on_true),
                on_false: fa.on_false.and_combine(&fb.on_false),
            };
            state.set_bool_fact(dst, fact);
        }
        Instr::XorI1 { dst, a, b } => {
            let fact = match (a, b) {
                (other, BoolOperand::Const(true)) | (BoolOperand::Const(true), other) => {
                    state.eval_bool(other, num_handles).negated()
                }
                (other, BoolOperand::Const(false)) | (BoolOperand::Const(false), other) => {
                    state.eval_bool(other, num_handles)
                }
                _ => BoolFact::unknown(num_handles),
            };
            state.set_bool_fact(dst, fact);
        }
        Instr::SelectI1 { dst, cond, if_true, if_false } => {
            let fc = state.eval_bool(cond, num_handles);
            let ft = state.eval_bool(if_true, num_handles);
            let ff = state.eval_bool(if_false, num_handles);
            let fact = BoolFact {
                on_true: fc
                    .on_true
                    .and_combine(&ft.on_true)
                    .meet(&fc.on_false.and_combine(&ff.on_true)),
                on_false: fc
                    .on_true
                    .and_combine(&ft.on_false)
                    .meet(&fc.on_false.and_combine(&ff.on_false)),
            };
            state.set_bool_fact(dst, fact);
        }
        Instr::OtherDef { dst } => {
            state.clear_ssa(dst);
        }
    }
}

fn eval_icmp_i32(
    pred: IcmpPred,
    a: &I32Operand,
    b: &I32Operand,
    state: &DataflowState,
    num_handles: usize,
) -> BoolFact {
    let (status_ssa, constant, norm_pred) = match (a, b) {
        (I32Operand::Ssa(ssa), I32Operand::Const(c)) => (ssa, *c, pred),
        (I32Operand::Const(c), I32Operand::Ssa(ssa)) => (ssa, *c, pred.swapped()),
        _ => return BoolFact::unknown(num_handles),
    };
    let Some(&handle_id) = state.status_live.get(status_ssa) else {
        return BoolFact::unknown(num_handles);
    };

    // CommittedStatus domain: 0 = miss, 1 = triangle hit, 2 = procedural hit.
    let miss = norm_pred.eval_i32(0, constant);
    let tri = norm_pred.eval_i32(1, constant);
    let proc_hit = norm_pred.eval_i32(2, constant);

    let on_true = if !miss && (tri || proc_hit) {
        FactSet::singleton(num_handles, handle_id)
    } else {
        FactSet::empty(num_handles)
    };
    let on_false = if miss && (!tri || !proc_hit) {
        FactSet::singleton(num_handles, handle_id)
    } else {
        FactSet::empty(num_handles)
    };
    BoolFact { on_true, on_false }
}

fn eval_icmp_i1(
    pred: IcmpPred,
    a: &BoolOperand,
    b: &BoolOperand,
    state: &DataflowState,
    num_handles: usize,
) -> BoolFact {
    let (other, c) = match (a, b) {
        (other, BoolOperand::Const(c)) | (BoolOperand::Const(c), other) => (other, *c),
        _ => return BoolFact::unknown(num_handles),
    };
    match (pred, c) {
        (IcmpPred::Eq, true) | (IcmpPred::Ne, false) => state.eval_bool(other, num_handles),
        (IcmpPred::Eq, false) | (IcmpPred::Ne, true) => {
            state.eval_bool(other, num_handles).negated()
        }
        _ => BoolFact::unknown(num_handles),
    }
}

fn emit_terminator_edges(
    term: &Terminator,
    state: &DataflowState,
    num_handles: usize,
    out_edges: &mut HashMap<BlockId, DataflowState>,
) {
    let mut push_edge = |target: BlockId, edge_proven: FactSet| {
        let FactSet::Handles(proven) = edge_proven else {
            // Statically impossible edge.
            return;
        };
        let edge_state = DataflowState {
            proven,
            status_live: state.status_live.clone(),
            bool_facts: state.bool_facts.clone(),
        };
        out_edges
            .entry(target)
            .and_modify(|existing| *existing = existing.meet(&edge_state, num_handles))
            .or_insert(edge_state);
    };

    let base_proven = FactSet::Handles(state.proven.clone());
    match term {
        Terminator::Ret | Terminator::Unreachable => {}
        Terminator::Br(target) => {
            push_edge(*target, base_proven);
        }
        Terminator::CondBr { cond, true_target, false_target } => {
            let cond_fact = state.eval_bool(cond, num_handles);
            push_edge(*true_target, base_proven.and_combine(&cond_fact.on_true));
            push_edge(*false_target, base_proven.and_combine(&cond_fact.on_false));
        }
        Terminator::Switch { val, default_target, cases } => {
            let status_handle = match val {
                I32Operand::Ssa(ssa) => state.status_live.get(ssa).copied(),
                _ => None,
            };
            let has_case_zero = cases.iter().any(|&(v, _)| v == 0);
            for &(case_val, target) in cases {
                let proven = if let Some(hid) = status_handle
                    && (case_val == 1 || case_val == 2)
                {
                    base_proven.and_combine(&FactSet::singleton(num_handles, hid))
                } else {
                    base_proven.clone()
                };
                push_edge(target, proven);
            }
            let default_proven = if let Some(hid) = status_handle
                && has_case_zero
            {
                base_proven.and_combine(&FactSet::singleton(num_handles, hid))
            } else {
                base_proven
            };
            push_edge(*default_target, default_proven);
        }
    }
}
