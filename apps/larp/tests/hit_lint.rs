#[path = "../build_support/hit_lint.rs"]
mod hit_lint;

use std::path::Path;

use hit_lint::{COMMITTED_STATUS, LintError, NEED_A_HIT, VariantClass, classify_variant, lint_disassembly};

const READ_Q1: &str =
    "  %8 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 215, i32 %1)  ; RayQuery_StateScalar(rayQueryHandle)";

/// Builds a minimal DXIL disassembly with `%1 = allocateRayQuery` and `%2 = CommittedStatus(%1)`.
fn program(body: &str) -> String {
    format!(
        "; header: with colon\n\ndefine void @main() {{\n\
         \x20 %1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)\n\
         \x20 %2 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 {COMMITTED_STATUS}, i32 %1)\n\
         {body}\n\
         }}\n\n\
         declare i32 @dx.op.allocateRayQuery(i32, i32)\n"
    )
}

#[test]
fn icmp_polarity_both_operand_orders_and_relational_ops() {
    // (icmp instruction, true_branch_proves_hit)
    let cases = [
        // Direct operand order: %status, const
        ("  %3 = icmp eq i32 %2, 1", true),
        ("  %3 = icmp eq i32 %2, 2", true),
        ("  %3 = icmp ne i32 %2, 0", true),
        ("  %3 = icmp ugt i32 %2, 0", true),
        ("  %3 = icmp sgt i32 %2, 0", true),
        ("  %3 = icmp uge i32 %2, 1", true),
        ("  %3 = icmp sge i32 %2, 1", true),
        ("  %3 = icmp eq i32 %2, 0", false),
        ("  %3 = icmp ne i32 %2, 1", false),
        ("  %3 = icmp ule i32 %2, 0", false),
        ("  %3 = icmp sle i32 %2, 0", false),
        ("  %3 = icmp ult i32 %2, 1", false),
        ("  %3 = icmp slt i32 %2, 1", false),
        // Swapped operand order: const, %status
        ("  %3 = icmp eq i32 1, %2", true),
        ("  %3 = icmp eq i32 2, %2", true),
        ("  %3 = icmp ne i32 0, %2", true),
        ("  %3 = icmp ult i32 0, %2", true),
        ("  %3 = icmp slt i32 0, %2", true),
        ("  %3 = icmp ule i32 1, %2", true),
        ("  %3 = icmp sle i32 1, %2", true),
        ("  %3 = icmp eq i32 0, %2", false),
        ("  %3 = icmp uge i32 0, %2", false),
        ("  %3 = icmp sge i32 0, %2", false),
        ("  %3 = icmp ugt i32 1, %2", false),
        ("  %3 = icmp sgt i32 1, %2", false),
    ];

    for (cmp, true_proves) in cases {
        // Guarded side must pass with 0 open reads.
        let (t_lbl, f_lbl) = if true_proves { (5, 6) } else { (6, 5) };
        let good = program(&format!(
            "{cmp}\n\
             \x20 br i1 %3, label %{t_lbl}, label %{f_lbl}, !dx.controlflow.hints !22\n\n\
             ; <label>:5                                     ; preds = %0\n\
             {READ_Q1}\n\
             \x20 br label %6\n\n\
             ; <label>:6                                     ; preds = %5, %0\n\
             \x20 ret void"
        ));
        assert_eq!(lint_disassembly(&good).expect("parse ok"), Vec::new(), "expected clean: {cmp}");

        // Opposite (miss-reachable) side MUST be flagged.
        let (bad_t, bad_f) = if true_proves { (6, 5) } else { (5, 6) };
        let bad = program(&format!(
            "{cmp}\n\
             \x20 br i1 %3, label %{bad_t}, label %{bad_f}\n\n\
             ; <label>:5                                     ; preds = %0\n\
             {READ_Q1}\n\
             \x20 br label %6\n\n\
             ; <label>:6                                     ; preds = %5, %0\n\
             \x20 ret void"
        ));
        let opens = lint_disassembly(&bad).expect("parse ok");
        assert_eq!(opens.len(), 1, "expected 1 open read on opposite branch: {cmp}");
        assert_eq!(opens[0].opcode, 215);
    }

    // Nonsense constant comparison must not falsely prove a hit.
    let nonsense = program(&format!(
        "  %3 = icmp eq i32 %2, 99\n\
         \x20 br i1 %3, label %5, label %6\n\
         ; <label>:5\n\
         {READ_Q1}\n\
         \x20 br label %6\n\
         ; <label>:6\n\
         \x20 ret void"
    ));
    assert_eq!(lint_disassembly(&nonsense).expect("parse ok").len(), 1);
}

#[test]
fn boolean_combinators_and_or_xor_select_and_phi() {
    // 1. `and i1`: true edge proves union; false edge does NOT prove.
    let and_good = program(&format!(
        "  %4 = icmp eq i32 %2, 1\n\
         \x20 %3 = and i1 %4, %99\n\
         \x20 br i1 %3, label %5, label %6\n\
         ; <label>:5\n\
         {READ_Q1}\n\
         \x20 br label %6\n\
         ; <label>:6\n\
         \x20 ret void"
    ));
    assert!(lint_disassembly(&and_good).expect("parse ok").is_empty());

    // 2. `or i1`: false edge early-return (`if (status == 0 || cond) return; read_hit();`).
    let or_false_early_return = program(&format!(
        "  %4 = icmp eq i32 %2, 0\n\
         \x20 %3 = or i1 %4, %99\n\
         \x20 br i1 %3, label %ret_early, label %read_blk\n\
         ret_early:\n\
         \x20 ret void\n\
         read_blk:\n\
         {READ_Q1}\n\
         \x20 ret void"
    ));
    assert!(lint_disassembly(&or_false_early_return).expect("parse ok").is_empty());

    // `or i1`: true edge with unrelated `%99` MUST be flagged (miss can enter via `%99 == true`).
    let or_true_unsafe = program(&format!(
        "  %4 = icmp eq i32 %2, 1\n\
         \x20 %3 = or i1 %4, %99\n\
         \x20 br i1 %3, label %5, label %6\n\
         ; <label>:5\n\
         {READ_Q1}\n\
         \x20 br label %6\n\
         ; <label>:6\n\
         \x20 ret void"
    ));
    assert_eq!(lint_disassembly(&or_true_unsafe).expect("parse ok").len(), 1);

    // 3. `xor i1` in both operand orders (`%p, true` and `true, %p`).
    for xor_line in ["  %3 = xor i1 %4, true", "  %3 = xor i1 true, %4"] {
        let xor_good = program(&format!(
            "  %4 = icmp eq i32 %2, 1\n\
             {xor_line}\n\
             \x20 br i1 %3, label %6, label %5\n\
             ; <label>:5\n\
             {READ_Q1}\n\
             \x20 br label %6\n\
             ; <label>:6\n\
             \x20 ret void"
        ));
        assert!(lint_disassembly(&xor_good).expect("parse ok").is_empty(), "{xor_line}");
    }

    // 4. `select i1`:
    //    - `select i1 %cond, i1 %hit, i1 false` proves on true (false branch is impossible).
    let select_and = program(&format!(
        "  %4 = icmp eq i32 %2, 1\n\
         \x20 %3 = select i1 %99, i1 %4, i1 false\n\
         \x20 br i1 %3, label %5, label %6\n\
         ; <label>:5\n\
         {READ_Q1}\n\
         \x20 br label %6\n\
         ; <label>:6\n\
         \x20 ret void"
    ));
    assert!(lint_disassembly(&select_and).expect("parse ok").is_empty());

    //    - `select i1 %cond, i1 true, i1 %is_miss` proves on false (true branch is impossible for false).
    let select_or = program(&format!(
        "  %4 = icmp eq i32 %2, 0\n\
         \x20 %3 = select i1 %99, i1 true, i1 %4\n\
         \x20 br i1 %3, label %6, label %5\n\
         ; <label>:5\n\
         {READ_Q1}\n\
         \x20 br label %6\n\
         ; <label>:6\n\
         \x20 ret void"
    ));
    assert!(lint_disassembly(&select_or).expect("parse ok").is_empty());

    //    - `select i1 %cond, i1 %hit, i1 %unknown` MUST be flagged on true.
    let select_bad = program(&format!(
        "  %4 = icmp eq i32 %2, 1\n\
         \x20 %3 = select i1 %99, i1 %4, i1 %100\n\
         \x20 br i1 %3, label %5, label %6\n\
         ; <label>:5\n\
         {READ_Q1}\n\
         \x20 br label %6\n\
         ; <label>:6\n\
         \x20 ret void"
    ));
    assert_eq!(lint_disassembly(&select_bad).expect("parse ok").len(), 1);

    // 5. `phi i1`:
    //    - `[ false, %0 ], [ %h, %traced ]` proves on true!
    let phi_good = format!(
        "define void @main() {{\n\
         \x20 %1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)\n\
         \x20 br i1 %99, label %traced, label %join\n\
         traced:\n\
         \x20 call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %1, i32 0)\n\
         \x20 %p = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %1)\n\
         \x20 %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %1)\n\
         \x20 %h = icmp ne i32 %s, 0\n\
         \x20 br label %join\n\
         join:\n\
         \x20 %did_hit = phi i1 [ false, %0 ], [ %h, %traced ]\n\
         \x20 br i1 %did_hit, label %read, label %done\n\
         read:\n\
         {READ_Q1}\n\
         \x20 br label %done\n\
         done:\n\
         \x20 ret void\n\
         }}\n"
    );
    assert!(lint_disassembly(&phi_good).expect("parse ok").is_empty());

    //    - `[ true, %hit_blk ], [ false, %0 ]` proves on true when `%hit_blk` has Q1 proven.
    let phi_const_from_hit = program(&format!(
        "  %h = icmp eq i32 %2, 1\n\
         \x20 br i1 %h, label %hit_blk, label %join\n\
         hit_blk:\n\
         \x20 br label %join\n\
         join:\n\
         \x20 %flag = phi i1 [ true, %hit_blk ], [ false, %0 ]\n\
         \x20 br i1 %flag, label %read, label %done\n\
         read:\n\
         {READ_Q1}\n\
         \x20 br label %done\n\
         done:\n\
         \x20 ret void"
    ));
    assert!(lint_disassembly(&phi_const_from_hit).expect("parse ok").is_empty());

    //    - `[ true, %0 ], [ %h, %traced ]` MUST be flagged (`%0` enters true without proving Q1).
    let phi_bad = format!(
        "define void @main() {{\n\
         \x20 %1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)\n\
         \x20 br i1 %99, label %traced, label %join\n\
         traced:\n\
         \x20 %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %1)\n\
         \x20 %h = icmp ne i32 %s, 0\n\
         \x20 br label %join\n\
         join:\n\
         \x20 %did_hit = phi i1 [ true, %0 ], [ %h, %traced ]\n\
         \x20 br i1 %did_hit, label %read, label %done\n\
         read:\n\
         {READ_Q1}\n\
         \x20 br label %done\n\
         done:\n\
         \x20 ret void\n\
         }}\n"
    );
    assert_eq!(lint_disassembly(&phi_bad).expect("parse ok").len(), 1);
}

#[test]
fn wrong_query_handle_and_independent_handle_kills() {
    // Checking Q1 must NEVER prove a read of Q2.
    let wrong_handle = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %q2 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %s1 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)
  %h1 = icmp eq i32 %s1, 1
  br i1 %h1, label %hit, label %done
hit:
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q2)
  br label %done
done:
  ret void
}
";
    let opens = lint_disassembly(wrong_handle).expect("parse ok");
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].query, "%q2");
    assert_eq!(opens[0].opcode, 207);

    // Killing Q1 must invalidate Q1 while leaving Q2's proven hit & live status intact.
    let independent_kill = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %q2 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %s1 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)
  %s2 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q2)
  %h1 = icmp eq i32 %s1, 1
  %h2 = icmp eq i32 %s2, 1
  %both = and i1 %h1, %h2
  br i1 %both, label %body, label %done
body:
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q1, i32 0)
  %p1 = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q1)
  %ok_q2 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q2)
  %bad_q1 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 209, i32 %q1)
  br label %done
done:
  ret void
}
";
    let opens = lint_disassembly(independent_kill).expect("parse ok");
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].query, "%q1");
    assert_eq!(opens[0].opcode, 209);
}

#[test]
fn retrace_after_hit_and_stale_status_reuse_are_flagged() {
    // Direct Astra counterexample: Hit A -> TraceRayInline B -> Proceed B -> read B on miss.
    let retrace_direct = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)
  %hit = icmp eq i32 %s, 1
  br i1 %hit, label %after_hit_a, label %done
after_hit_a:
  %ok_a = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q1, i32 0)
  %p = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q1)
  %bad_b = call i32 @dx.op.rayQuery_StateScalar.i32(i32 215, i32 %q1)
  br label %done
done:
  ret void
}
";
    let opens = lint_disassembly(retrace_direct).expect("parse ok");
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].opcode, 215);
    assert_eq!(opens[0].block, "after_hit_a");

    // Stale `%s` AND stale derived `%hit` reused after `TraceRayInline` / `Proceed` / `Abort` MUST fail!
    for kill_instr in [
        "  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q1, i32 0)",
        "  %p = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q1)",
        "  call void @dx.op.rayQuery_Abort(i32 181, i32 %q1)",
    ] {
        // Case A: re-check stale `%s` via a fresh `icmp`.
        let stale_status_reuse = format!(
            "define void @main() {{\n\
             \x20 %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)\n\
             \x20 %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)\n\
             {kill_instr}\n\
             \x20 %stale_cmp = icmp eq i32 %s, 1\n\
             \x20 br i1 %stale_cmp, label %bad, label %done\n\
             bad:\n\
             \x20 %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)\n\
             \x20 br label %done\n\
             done:\n\
             \x20 ret void\n\
             }}\n"
        );
        assert_eq!(
            lint_disassembly(&stale_status_reuse).expect("parse ok").len(),
            1,
            "stale %s reuse should be flagged after: {kill_instr}"
        );

        // Case B: branch directly on stale derived `%hit` predicate.
        let stale_pred_reuse = format!(
            "define void @main() {{\n\
             \x20 %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)\n\
             \x20 %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)\n\
             \x20 %hit = icmp eq i32 %s, 1\n\
             {kill_instr}\n\
             \x20 br i1 %hit, label %bad, label %done\n\
             bad:\n\
             \x20 %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)\n\
             \x20 br label %done\n\
             done:\n\
             \x20 ret void\n\
             }}\n"
        );
        assert_eq!(
            lint_disassembly(&stale_pred_reuse).expect("parse ok").len(),
            1,
            "stale %hit predicate reuse should be flagged after: {kill_instr}"
        );
    }

    // Kill on only one arm of a diamond join invalidates `%hit` after the merge.
    let diamond_partial_kill = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)
  %hit = icmp eq i32 %s, 1
  br i1 %cond, label %kill_arm, label %keep_arm
kill_arm:
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q1, i32 0)
  br label %merge
keep_arm:
  br label %merge
merge:
  br i1 %hit, label %bad, label %done
bad:
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)
  br label %done
done:
  ret void
}
";
    assert_eq!(lint_disassembly(diamond_partial_kill).expect("parse ok").len(), 1);

    // CommitNonOpaqueTriangleHit (182) and CommitProceduralPrimitiveHit (183) do NOT prove status.
    let commit_not_proof = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  call void @dx.op.rayQuery_CommitNonOpaqueTriangleHit(i32 182, i32 %q1)
  call void @dx.op.rayQuery_CommitProceduralPrimitiveHit(i32 183, i32 %q1, float 1.0)
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)
  ret void
}
";
    assert_eq!(lint_disassembly(commit_not_proof).expect("parse ok").len(), 1);
}

#[test]
fn non_allocated_handles_remain_unproven_and_kill_conservatively() {
    // Handle from `select` cannot be proven even behind CommittedStatus == 1.
    let select_handle = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %q2 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %qs = select i1 %cond, i32 %q1, i32 %q2
  %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %qs)
  %h = icmp eq i32 %s, 1
  br i1 %h, label %read, label %done
read:
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %qs)
  br label %done
done:
  ret void
}
";
    assert_eq!(lint_disassembly(select_handle).expect("parse ok").len(), 1);

    // Killing an aliased `select` handle conservatively kills all allocated handles.
    let kill_aliased = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %q2 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %s1 = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)
  %h1 = icmp eq i32 %s1, 1
  br i1 %h1, label %hit, label %done
hit:
  %qs = select i1 %cond, i32 %q1, i32 %q2
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %qs, i32 0)
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)
  br label %done
done:
  ret void
}
";
    assert_eq!(lint_disassembly(kill_aliased).expect("parse ok").len(), 1);
}

#[test]
fn loop_back_edge_clean_vs_retrace_bug() {
    // Clean loop: every iteration checks CommittedStatus before reading.
    let loop_clean = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  br label %loop.hdr
loop.hdr:
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q1, i32 0)
  %p = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q1)
  %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)
  %h = icmp ne i32 %s, 0
  br i1 %h, label %loop.hit, label %loop.latch
loop.hit:
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)
  br label %loop.latch
loop.latch:
  br i1 %more, label %loop.hdr, label %exit
exit:
  ret void
}
";
    assert!(lint_disassembly(loop_clean).expect("parse ok").is_empty());

    // Adversarial loop: hit proven BEFORE loop, read in header, retraced in latch -> iter 2 is unproven!
    let loop_bug = "\
define void @main() {
  %q1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 2)
  %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q1)
  %h = icmp eq i32 %s, 1
  br i1 %h, label %loop.hdr, label %exit
loop.hdr:
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 207, i32 %q1)
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q1, i32 0)
  %p = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q1)
  br i1 %more, label %loop.hdr, label %exit
exit:
  ret void
}
";
    let opens = lint_disassembly(loop_bug).expect("parse ok");
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].block, "loop.hdr");
}

#[test]
fn multiline_switch_with_and_without_case_zero() {
    // Cases 1 and 2 prove hit; default WITHOUT case 0 does NOT prove hit.
    let switch_cases_1_2 = program(&format!(
        "  switch i32 %2, label %miss [\n\
         \x20   i32 1, label %hit\n\
         \x20   i32 2, label %hit\n\
         \x20 ], !dx.controlflow.hints !7\n\
         hit:\n\
         {READ_Q1}\n\
         \x20 br label %miss\n\
         miss:\n\
         \x20 ret void"
    ));
    assert!(lint_disassembly(&switch_cases_1_2).expect("parse ok").is_empty());

    // Default WITHOUT explicit case 0 reaching a read MUST be flagged.
    let switch_default_no_zero = program(&format!(
        "  switch i32 %2, label %def [\n\
         \x20   i32 1, label %tri\n\
         \x20 ]\n\
         tri:\n\
         \x20 ret void\n\
         def:\n\
         {READ_Q1}\n\
         \x20 ret void"
    ));
    assert_eq!(lint_disassembly(&switch_default_no_zero).expect("parse ok").len(), 1);

    // Default WITH explicit case 0 proves hit (only 1 or 2 can reach default).
    let switch_default_with_zero = program(&format!(
        "  switch i32 %2, label %def [\n\
         \x20   i32 0, label %miss\n\
         \x20 ]\n\
         miss:\n\
         \x20 ret void\n\
         def:\n\
         {READ_Q1}\n\
         \x20 ret void"
    ));
    assert!(lint_disassembly(&switch_default_with_zero).expect("parse ok").is_empty());

    // Case 0 and case 1 sharing the same target MUST be flagged.
    let switch_mixed_target = program(&format!(
        "  switch i32 %2, label %done [\n\
         \x20   i32 0, label %shared\n\
         \x20   i32 1, label %shared\n\
         \x20 ]\n\
         shared:\n\
         {READ_Q1}\n\
         \x20 br label %done\n\
         done:\n\
         \x20 ret void"
    ));
    assert_eq!(lint_disassembly(&switch_mixed_target).expect("parse ok").len(), 1);
}

#[test]
fn opcode_coverage_and_excluded_committed_ray_t() {
    // Every opcode in NEED_A_HIT must be caught when unguarded.
    for op in NEED_A_HIT {
        let ir = format!(
            "define void @main() {{\n\
             \x20 %1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 0)\n\
             \x20 %r = call i32 @dx.op.rayQuery_StateScalar.i32(i32 {op}, i32 %1), !dx.precise !20\n\
             \x20 ret void\n\
             }}\n"
        );
        let opens = lint_disassembly(&ir).expect("parse ok");
        assert_eq!(opens.len(), 1, "expected op {op} to be flagged");
        assert_eq!(opens[0].opcode, op);
    }

    // 200 (CommittedRayT), 192 (FrontFace), 194 (Barycentrics) remain allowed unguarded.
    let allowed = "\
define void @main() {
  %1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 0)
  %t = call float @dx.op.rayQuery_StateScalar.f32(i32 200, i32 %1), !dx.precise !21
  %ff = call i1 @dx.op.rayQuery_StateScalar.i1(i32 192, i32 %1)
  %b0 = call float @dx.op.rayQuery_StateVector.f32(i32 194, i32 %1, i8 0), !dx.precise !21
  ret void
}
";
    assert!(lint_disassembly(allowed).expect("parse ok").is_empty());
}

#[test]
fn multi_function_crlf_quoted_labels_and_metadata_tails() {
    // First function is clean; second function has an unguarded read with trailing `!dx.precise !20`
    // and quoted/numeric labels, separated by CRLF line endings.
    let ir = concat!(
        "; header\r\n",
        "declare i32 @dx.op.allocateRayQuery(i32, i32)\r\n",
        "\r\n",
        "define internal void @helper_clean() {\r\n",
        "  %rq = call i32 @dx.op.allocateRayQuery(i32 178, i32 0)\r\n",
        "  %status = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %rq)\r\n",
        "  %ok = icmp eq i32 %status, 1\r\n",
        "  br i1 %ok, label %\"hit lbl\", label %12\r\n",
        "\"hit lbl\": ; preds = %0\r\n",
        "  %m = call float @dx.op.rayQuery_StateMatrix.f32(i32 188, i32 %rq, i32 0, i8 0), !dx.precise !20 ; mat\r\n",
        "  br label %12\r\n",
        "12: ; preds = %\"hit lbl\", %0\r\n",
        "  ret void\r\n",
        "}\r\n",
        "\r\n",
        "define void @main() #0 {\r\n",
        "\"entry\":\r\n",
        "  %rq2 = call i32 @dx.op.allocateRayQuery(i32 178, i32 0)\r\n",
        "  %bad = call float @dx.op.rayQuery_StateVector.f32(i32 211, i32 %rq2, i8 0), !dx.precise !20\r\n",
        "  ret void\r\n",
        "}\r\n",
    );
    let opens = lint_disassembly(ir).expect("parse ok");
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].function, "main");
    assert_eq!(opens[0].block, "entry");
    assert_eq!(opens[0].opcode, 211);
    assert_eq!(opens[0].query, "%rq2");
}

#[test]
fn fail_closed_on_missing_text_unresolved_labels_and_malformed_cfg() {
    assert_eq!(lint_disassembly(""), Err(LintError::EmptyDisassembly));
    assert_eq!(lint_disassembly("   \r\n\t  "), Err(LintError::EmptyDisassembly));
    assert_eq!(
        lint_disassembly("; comments only\ndeclare void @foo()\n"),
        Err(LintError::NoFunctionsFound)
    );

    // Unresolved branch target label.
    let unresolved_br = "\
define void @main() {
  %1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 0)
  br label %ghost
}
";
    assert!(matches!(
        lint_disassembly(unresolved_br),
        Err(LintError::UnresolvedLabel { ref target, .. }) if target == "ghost"
    ));

    // Unresolved phi predecessor label.
    let unresolved_phi = "\
define void @main() {
  br label %join
join:
  %p = phi i1 [ false, %0 ], [ true, %missing_pred ]
  ret void
}
";
    assert!(matches!(
        lint_disassembly(unresolved_phi),
        Err(LintError::UnresolvedLabel { ref target, .. }) if target == "missing_pred"
    ));

    // Unrecognized terminator (`indirectbr`).
    let bad_term = "\
define void @main() {
  %1 = call i32 @dx.op.allocateRayQuery(i32 178, i32 0)
  indirectbr i8* %addr, [label %0]
}
";
    assert!(matches!(lint_disassembly(bad_term), Err(LintError::MalformedTerminator { .. })));

    // Unterminated multi-line switch.
    let bad_switch = "\
define void @main() {
  switch i32 %x, label %0 [
    i32 1, label %0
}
";
    assert!(matches!(lint_disassembly(bad_switch), Err(LintError::UnterminatedSwitch { .. })));

    // Unterminated function body.
    let unclosed_fn = "define void @main() {\n  ret void\n";
    assert!(matches!(lint_disassembly(unclosed_fn), Err(LintError::UnterminatedFunction(_))));

    // Malformed rayQuery call syntax.
    let bad_rq_call = "\
define void @main() {
  %x = call i32 @dx.op.rayQuery_StateScalar.i32(i32 bad_op, i32 %1)
  ret void
}
";
    assert!(matches!(lint_disassembly(bad_rq_call), Err(LintError::MalformedInstruction { .. })));
}

#[test]
fn variant_classification_uses_path_components_not_substrings() {
    // Workspace parent path intentionally contains `"intel"` — Base variants MUST stay Base!
    let out_root = Path::new("D:/intel-workspace/battlemage-intel/target/shader-replace");

    assert_eq!(
        classify_variant(out_root, &out_root.join("3592426e3e9142d8.compute.dxil")),
        VariantClass::Base
    );
    assert_eq!(
        classify_variant(
            out_root,
            &out_root.join("heap-2097152").join("3592426e3e9142d8.compute.dxil")
        ),
        VariantClass::Base
    );
    assert_eq!(
        classify_variant(
            out_root,
            &out_root.join("nvidia-od").join("191ecaed66eea3b1.compute.dxil")
        ),
        VariantClass::Base
    );
    // Sibling folder starting with `"intel-"` that is NOT `intel` or `intel-hpg` stays Base.
    assert_eq!(
        classify_variant(
            out_root,
            &out_root.join("intel-experimental").join("3592426e3e9142d8.compute.dxil")
        ),
        VariantClass::Base
    );

    // True Intel & Intel-HPG variants (both 1M and 2M heaps) classify as Intel.
    assert_eq!(
        classify_variant(out_root, &out_root.join("intel").join("3592426e3e9142d8.compute.dxil")),
        VariantClass::Intel
    );
    assert_eq!(
        classify_variant(
            out_root,
            &out_root.join("intel").join("heap-2097152").join("3592426e3e9142d8.compute.dxil")
        ),
        VariantClass::Intel
    );
    assert_eq!(
        classify_variant(
            out_root,
            &out_root.join("intel-hpg").join("3592426e3e9142d8.compute.dxil")
        ),
        VariantClass::Intel
    );
    assert_eq!(
        classify_variant(
            out_root,
            &out_root
                .join("intel-hpg")
                .join("heap-2097152")
                .join("3592426e3e9142d8.compute.dxil")
        ),
        VariantClass::Intel
    );
}
