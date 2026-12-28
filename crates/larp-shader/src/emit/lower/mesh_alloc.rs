//! Lift a single RDNA2 allocation out of the thread-zero arm.
use super::*;
use crate::emit::container::{MESH_OUTPUT_LIMIT, mesh_output_bytes};

#[derive(Clone, Copy)]
pub(super) struct Plan {
    pub block: usize,
    vertices: Value,
    primitives: Value,
}

// Match the Wave64 prologue by its SSA chain, not just the register name at
// the compare. v0 = ((s3 >> 24) & 15) * 64 + mbcnt(-1), i.e. SV_GroupIndex.
// Exact encodings here also exclude modifiers, DPP and partial destinations.
fn group_index(p: &Program, st: &Structured, id: Value) -> Option<()> {
    let entry = &p.blocks[0];
    let def = |value| {
        entry.insts.iter().enumerate().find_map(|(i, inst)| {
            (inst.writes.iter().any(|w| w.1 == value) && st.guards[0][i].is_none()).then_some(inst)
        })
    };
    let add = def(id)?;
    let &[0xd746_0000, args] = add.machine.words.as_slice() else {
        return None;
    };
    let sgpr = (args & 0xff) as u8;
    if args != (0x0401_0c00 | u32::from(sgpr)) || sgpr > 105 {
        return None;
    }
    let wave = def(add.read(Reg::S(sgpr))?)?;
    let hi = def(add.read(Reg::V(0))?)?;
    let lo = def(hi.read(Reg::V(0))?)?;
    (wave.machine.words == [0x9380_ff03 | (u32::from(sgpr) << 16), 0x0004_0018]
        && p.inputs.contains(&(Reg::S(3), wave.read(Reg::S(3))?))
        && lo.machine.words == [0xd765_0000, 0x0001_00c1]
        && hi.machine.words == [0xd766_0000, 0x0002_00c1])
    .then_some(())
}

pub(super) fn plan(x: &Parts) -> Option<Plan> {
    let StageIo::Ms(ms) = &x.native.io else {
        return None;
    };
    let (p, st) = (x.p, x.st);
    if !p.wave64
        || ms.topology != 2
        || ms.threads != 128
        || ms.lds_bytes != 0
        || !(1..=ms.threads).contains(&ms.max_vertices)
        || !(1..=256).contains(&ms.max_primitives)
        || mesh_output_bytes(&x.outputs, &x.prims, ms.max_vertices, ms.max_primitives)
            > MESH_OUTPUT_LIMIT
    {
        return None;
    }

    // The SDK can reject OSG1 when packed columns arrive out of order
    // (the container sorts them, signature metadata retains input order).
    // Leave such programs on the original path.
    if x.outputs
        .windows(2)
        .any(|w| w[0].row == w[1].row && w[0].col > w[1].col)
    {
        return None;
    }

    let mut sends = p.blocks.iter().enumerate().flat_map(|(b, block)| {
        block
            .insts
            .iter()
            .filter(|i| i.name().starts_with("s_sendmsg"))
            .map(move |_| b)
    });
    let send = sends.next()?;
    if sends.next().is_some() {
        return None;
    }
    let [g] = *p.blocks[send].preds.as_slice() else {
        return None;
    };
    let guard = &p.blocks[g].insts;
    let [.., prev, first, cmp, br] = guard.as_slice() else {
        return None;
    };
    if cmp.machine.words != [0x7da4_0080] // v_cmpx_eq_u32 exec, 0, v0
        || st.guards[g][guard.len() - 2].is_some()
        || br.name() != "s_cbranch_execz"
        || !matches!(st.exits[g], LaneExit::Branch { not_taken, .. } if not_taken == send)
    {
        return None;
    }
    group_index(p, st, cmp.read(Reg::V(0))?)?;

    // s7 = p << 12; vcc = exec & !invalid; s6 = s7 | v; m0 = s6.
    // Some programs use the same readfirstlane for both counts.
    let [shift, valid, pack, mov, msg, branch] = p.blocks[send].insts.as_slice() else {
        return None;
    };
    let Fields::Sop { src, .. } = &shift.fields else {
        return None;
    };
    // Inline integer 12 has operand code 128 + 12.
    let &[
        Operand::Scalar {
            code: reg @ (6 | 7),
            ..
        },
        Operand::Const(140),
    ] = src.as_slice()
    else {
        return None;
    };
    if shift.name() != "s_lshl_b32"
        || valid.name() != "s_andn2_b64"
        || valid.write(Reg::S(crate::ir::VCC)).is_none()
        || pack.name() != "s_or_b32"
        || mov.name() != "s_mov_b32"
        || !matches!(msg.fields, Fields::Sopp { imm: GS_ALLOC_REQ })
        || msg.name() != "s_sendmsg"
        || branch.name() != "s_cbranch_vccnz"
    {
        return None;
    }
    let vertices = pack.read(Reg::S(6))?;
    let primitives = shift.read(Reg::S(reg))?;
    let vertex = if vertices == primitives { first } else { prev };
    let m0 = Reg::S(crate::ir::M0);
    if first.name() != "v_readfirstlane_b32"
        || vertex.name() != "v_readfirstlane_b32"
        || first.writes.first()?.1 != primitives
        || vertex.writes.first()?.1 != vertices
        || shift.write(Reg::S(7))? != pack.read(Reg::S(7))?
        || pack.write(Reg::S(6))? != mov.read(Reg::S(6))?
        || mov.write(m0)? != msg.read(m0)?
    {
        return None;
    }

    // Every path advances in code order. Before g, no exit or edge past g
    // (including a loop-limit return), and no output. Thus every thread
    // reaches g exactly once. Only ALU, branches and exports follow it:
    // a zero-count group may return without losing a memory effect.
    for (b, block) in p.blocks.iter().enumerate() {
        let forward = |t| t > b && (b >= g || t <= g);
        let safe = match st.exits[b] {
            LaneExit::Jump(t) => forward(t),
            LaneExit::Branch {
                taken, not_taken, ..
            } => forward(taken) && forward(not_taken),
            LaneExit::End => b > g,
            LaneExit::Indirect => false,
        };
        if !safe
            || block.insts.iter().any(|i| {
                matches!(
                    i.fields,
                    Fields::Ds { .. } | Fields::Buffer { lds: true, .. }
                ) || b <= g && matches!(i.fields, Fields::Exp { .. })
                    || b > g && super::super::sites::Synthetic::of(&i.machine).is_some()
                    || b > g
                        && !matches!(
                            i.fields,
                            Fields::Sop { .. }
                                | Fields::Sopp { .. }
                                | Fields::Valu(_)
                                | Fields::Exp { .. }
                        )
            })
        {
            return None;
        }
    }
    Some(Plan {
        block: g,
        vertices,
        primitives,
    })
}

impl Lower<'_> {
    pub(super) fn allocate_mesh(&mut self, plan: Plan) -> Result<(), Stop> {
        let mesh = self.s.mesh.expect("mesh");
        let v = self.i32_of(plan.vertices).map_err(|_| Stop::StaticMesh)?;
        let p = self.i32_of(plan.primitives).map_err(|_| Stop::StaticMesh)?;
        // No guest LDS (or guest barriers emitted). The entire TGSM is
        // these eight bytes. Only flattened thread zero writes, and the
        // meeting is *after* its branch rejoins and before the guest fork.
        self.s.lds_dwords = 2;
        let lds = self.s.lds();
        let zero = self.s.m.i32(0);
        let one = self.s.m.i32(1);
        let vp = self.s.m.element(self.cur, lds, zero);
        let pp = self.s.m.element(self.cur, lds, one);
        let flat = self.mesh_thread();
        let sender = self.s.m.cmp(self.cur, pred::EQ, flat, zero);
        let at = self.begin_guarded(Some(sender));
        self.s.m.store(self.cur, vp, v);
        self.s.m.store(self.cur, pp, p);
        self.end_guarded(at, &[]);
        self.group_sync(self.cur);

        let c = self.cur;
        let threads = self.s.threads.expect("mesh")[0];
        let max_p = super::mesh_primitives(mesh, threads);
        let mut count = |ptr, limit| {
            let raw = self.s.m.load(c, ptr);
            let max = self.s.m.i32(limit);
            self.s.op(
                c,
                "binary.i32",
                Attr::ReadNone,
                self.s.t.i32,
                40,
                &[raw, max],
            )
        };
        let v = count(vp, mesh.max_vertices);
        let p = count(pp, max_p);
        let empty = self.s.m.cmp(c, pred::EQ, v, zero);
        let p = self.s.m.select(c, empty, zero, p);
        self.s.op(
            c,
            "setMeshOutputCounts",
            Attr::NoUnwind,
            self.s.t.void,
            168,
            &[v, p],
        );
        self.mesh_counts = Some((v, p));
        let none = self.s.m.cmp(c, pred::EQ, p, zero);
        let done = self.abort_block();
        self.cur = self.s.m.new_block();
        self.s.m.terminate(c, Term::CondBr(none, done, self.cur));
        self.init_primitives(max_p, p);
        #[cfg(test)]
        self.s.m.check_mesh_allocation(
            c,
            mesh.max_vertices,
            mesh.max_primitives,
            mesh.max_primitives.div_ceil(128),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{MeshIo, RootParam};
    use crate::{io, ir, resource, structure};

    // Two root constants drive the counts. Each live primitive names
    // (0,1,2), the same half-screen triangle, so additive blending counts
    // the exported primitives in a render test.
    fn program() -> Vec<u32> {
        vec![
            0xbefe04c1, // exec = -1
            0xd7650000, 0x000100c1, 0xd7660000, 0x000200c1, // mbcnt lo, hi
            0x9381ff03, 0x00040018, 0xd7460000, 0x04010c01, // wave * 64 + lane
            0x7d840081, 0xd5010001, 0x01a9e4f3, // x = id == 1 ? 1 : -1
            0x7d840082, 0xd5010002, 0x01a9e4f3, // y = id == 2 ? 1 : -1
            0x7e060280, 0x7e0802f2, 0x7e0c02ff, 0x00200400, // z, w, indices
            0xbe820480, 0x7e0e0208, 0x7e100209, // invalid = 0, v7:v8 = counts
            0x7e0c0507, 0x7e0e0508, // readfirstlane s6, s7
            0x7da40080, 0xbf880006, // thread zero
            0x8f078c07, 0x8aea027e, 0x88060607, 0xbefc0306, // m0 = s7 << 12 | s6
            0xbf900009, 0xbf870001, 0xbf8a0000, // allocation and single-lane barrier
            0xbefe04c1, 0xbf8a0000, 0x7da80009, 0xbf880002, 0xf8000941, 6, // id < p: exp prim
            0xbefe04c1, 0x7da80008, 0xbf880002, 0xf80008cf, 0x04030201, // id < v: exp pos
            0xbf810000,
        ]
    }

    fn translate(words: &[u32], forms: u32, wave32: bool) -> Vec<u8> {
        translate_max(words, forms, wave32, 128)
    }

    fn translate_max(words: &[u32], forms: u32, wave32: bool, max_primitives: u32) -> Vec<u8> {
        let native = NativeProgram {
            stage: HwStage::Ms,
            wave64: true,
            vgprs: 12,
            layout: vec![RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 2,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![],
            io: StageIo::Ms(MeshIo {
                outputs: vec![],
                clip_cntl: 0,
                threads: 128,
                max_vertices: 128,
                max_primitives,
                topology: 2,
                lds_bytes: 0,
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.code, true, 12).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let prev = TEST_INTEL_FORMS.replace(Some(forms));
        let wave = TEST_HOST_WAVE32.replace(Some(wave32));
        let result = lower(&Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: vec![],
            prims: vec![],
            mesh_stride: 128,
            outputs: vec![SigElement {
                name: "SV_Position".into(),
                index: 0,
                kind: 3,
                comp: 9,
                interp: 4,
                row: Some(0),
                col: 0,
                cols: 4,
                usage: 0,
                half: false,
            }],
        });
        TEST_HOST_WAVE32.set(wave);
        TEST_INTEL_FORMS.set(prev);
        result.unwrap().dxil
    }

    #[test]
    fn allocation_and_isolation() {
        let words = program();
        let old = translate(&words, 0, true);
        let new = translate(&words, INTEL_MESH_ALLOC_COUNTS, true);
        // The test-only IR check verifies both UMin calls, the empty
        // return and every guarded degenerate. DXIL validation checks
        // single-call dominance over the real exports.
        use super::super::int_image_load_tests::dxil_call_tail;
        assert_ne!(old, new);
        let two_passes = translate_max(&words, INTEL_MESH_ALLOC_COUNTS, true, 256);
        assert_eq!(dxil_call_tail(&two_passes, b"dx.op.barrier", 6), [(80, 9)]);
        assert_eq!(
            dxil_call_tail(&old, b"dx.op.setMeshOutputCounts", 7),
            [(128, 128)]
        );
        assert!(dxil_call_tail(&new, b"dx.op.setMeshOutputCounts", 7).is_empty());
        assert_eq!(dxil_call_tail(&new, b"dx.op.barrier", 6), [(80, 9)]);
        for (intel, wine, wave32) in [
            (false, false, true),
            (false, false, false),
            (true, true, true),
        ] {
            assert_eq!(translate(&words, xe2_forms(intel, wine, false, 16), wave32), old);
        }
        #[cfg(windows)]
        {
            use crate::emit::validator::Validator;
            if let Some(path) = Validator::default_path() {
                let mut validator = Validator::load(Some(&path)).unwrap();
                for mut dxil in [old, new, two_passes] {
                    validator.validate(&mut dxil).unwrap();
                }
            }
        }
    }

    #[test]
    fn export_before_request_keeps_static_counts() {
        let mut words = program();
        let guard = words.iter().position(|&w| w == 0x7e0c0507).unwrap();
        words.splice(guard..guard, [0xf8000141, 6]); // exp prim
        assert_eq!(
            translate(&words, INTEL_MESH_ALLOC_COUNTS, true),
            translate(&words, 0, true)
        );
    }

    #[test]
    fn unsupported_requests_keep_static_counts() {
        for (original, replacement) in [
            (0xbf900009, 0xbf800000), // missing
            (0xbf8a0000, 0xbf900009), // duplicate
            (0x8f078c07, 0x8f078b07), // different shift
            (0x7da40080, 0x7da40081), // not thread zero
            (0x04010c01, 0x04010a01), // wave stride aliases lanes
        ] {
            let mut words = program();
            *words.iter_mut().find(|w| **w == original).unwrap() = replacement;
            assert_eq!(
                translate(&words, INTEL_MESH_ALLOC_COUNTS, true),
                translate(&words, 0, true)
            );
        }
    }
}
