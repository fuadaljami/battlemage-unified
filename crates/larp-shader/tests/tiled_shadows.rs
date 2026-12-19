//! The rules by hash of the tiled shadow programs, read from their data files as
//! `emit::by_hash` reads them (`include!`).
//!
//! Here, not in `src/emit/by_hash.rs`: that file is among the translator's sources
//! (`larp_shader::sources`), and a test added to it would change the key of every kept
//! translation. The data files are not.

/// The names the entries of `WHOLE` give their rule by (`by_hash::Rule`, which is the
/// crate's own).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    WaveWide,
    LanePairs,
    ConsoleBranches,
    WaveWideMade,
    LocalWaves,
}

const WHOLE: &[(u64, Rule)] = include!("../src/emit/by_hash/whole.rs");
const STRIPPED_GONE: &[u64] = include!("../src/emit/by_hash/stripped_gone.rs");

/// The tiled shadow variants with no code that moves values between lanes: on a host of
/// 32-lane waves, in lane pairs before any other form (`by_hash::rule_of` is `WHOLE`'s
/// first entry for the hash). Each also stays in `STRIPPED_GONE`: `emit_forms` goes on to
/// the stripped forms when lane pairs refuse a program, and those keep their marks only
/// for the programs that list names.
///
/// Only these: the form of the other tiled shadow programs is not this test's to decide.
#[test]
fn tiled_shadows_without_cross_lane_code_are_lane_pairs() {
    let programs: [(u64, &str); 11] = [
        (0x804b342cb4b9d1e9, "CS_ShadowRenderTiledMiscCB"),
        (0x65de113e23fa4fdd, "CS_ShadowRenderTiledMisc"),
        (0x466ec41d3f9d24c0, "CS_ShadowRenderTiledMiscPPPC"),
        (0x56f3bf2d9388e5a7, "CS_ShadowRenderTiledMiscCBPPPC"),
        (0x31d703207b51549a, "CS_ShadowRenderTiledMiscAlpha"),
        (0x240cb516c1af0bc3, "CS_ShadowRenderTiledMiscHair"),
        (0x1d44a723bdebbf27, "CS_ShadowRenderTiledMiscHairAlpha"),
        (0xb4b0427232707598, "CS_ShadowRenderTiledMiscHairPPPC"),
        (0xabd7a22106898c66, "CS_ShadowRenderTiledMiscHairAlphaPPPC"),
        (0xab5455fc6abb804f, "CS_ShadowRenderTiledCascadesAlpha"),
        (0xd7db57731ada919b, "CS_ShadowRenderTiledCascadesAlphaPPPC"),
    ];
    for (hash, name) in programs {
        let rule = WHOLE.iter().find(|e| e.0 == hash).map(|e| e.1);
        assert_eq!(rule, Some(Rule::LanePairs), "{name} ({hash:016x})");
        assert!(
            STRIPPED_GONE.contains(&hash),
            "{name} ({hash:016x}): its stripped form would lose its marks"
        );
    }
}

#[test]
fn screen_space_fullres_uses_both_halves_for_the_tile_variance() {
    const FULL: u64 = 0xeb9a_057a_81d1_8c42;
    let rules: Vec<_> = WHOLE.iter().filter(|e| e.0 == FULL).map(|e| e.1).collect();
    assert_eq!(rules, [Rule::LanePairs], "the tile leader needs both visibility sums over all 64 pixels");
}

/// Set LARP_TEST_CHECKERBOARD to the original 559d9f0184e15fe3 compute program.
#[test]
#[ignore = "needs the title's checkerboard shader and dxc on PATH"]
fn checkerboard_depth_border_precedes_the_first_branch() {
    let path = std::env::var_os("LARP_TEST_CHECKERBOARD").expect("set LARP_TEST_CHECKERBOARD to the .cdxil file");
    let bytes = std::fs::read(path).expect("read checkerboard program");
    let shader = larp_shader::emit::translate(&bytes).expect("translate checkerboard with native ray queries");
    let tmp = std::env::temp_dir().join(format!("larp_checkerboard_{}.dxil", std::process::id()));
    std::fs::write(&tmp, &shader.dxil).expect("write temp dxil");
    let out = std::process::Command::new("dxc").args(["-dumpbin"]).arg(&tmp).output().expect("run dxc -dumpbin");
    let _ = std::fs::remove_file(&tmp);
    assert!(out.status.success(), "dxc failed: {}", String::from_utf8_lossy(&out.stderr));
    let code = String::from_utf8_lossy(&out.stdout);
    assert!(code.contains("call void @dx.op.rayQuery_TraceRayInline("));
    for offset in [2036, 2050] {
        assert!(code.lines().any(|l| l.contains("add i32") && l.ends_with(&format!(", {offset}"))));
    }
    let (_, body) = code.split_once("define void ").expect("entry function");
    let (entry, _) = body.split_once("  br ").expect("first branch");
    let (before, after) = entry.split_once("atomicrmw xchg i32 addrspace(3)").expect("shared depth initialization");
    assert!(before.lines().any(|l| l.contains("and i32") && (l.ends_with(", 3") || l.contains("and i32 3,"))));
    assert!(before.lines().any(|l| l.contains("add i32") && (l.ends_with(", 509") || l.contains("add i32 509,"))));
    assert!(after.lines().next().unwrap().contains(&format!("i32 {}", 0x7c00_7c00u32)));
    assert!(after.contains("call void @dx.op.barrier(i32 80, i32 9)"), "fence the depths before divergence");
}
