use super::bitcode::{Bin, pred};
use super::lower::{self, Lowered, Parts};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{ShaderError, io, ir, resource, structure};

/// A compute group with the thread index in v0, root constants in s0..s3, and a raw UAV
/// descriptor loaded into s[8:11] before `body`.
pub(super) fn native_of(body: &[u32], wave64: bool, threads: u32) -> NativeProgram {
    let mut words = vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        0x3D << 26 | 0x02 << 18 | 8 << 6 | 2,
        125 << 25, // s_load_dwordx4 s[8:11], s[4:5], 0
    ];
    words.extend_from_slice(body);
    words.push(0xBF81_0000); // s_endpgm
    NativeProgram {
        stage: HwStage::Cs,
        wave64,
        vgprs: 16,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1, // 5 user SGPRs: s0..s4
            threads: [threads, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

fn lower(body: &[u32], threads: u32) -> Lowered {
    lower_native(&native_of(body, true, threads))
}

fn lower_native(native: &NativeProgram) -> Lowered {
    let lowered = try_lower_native(native).unwrap();
    assert_eq!(lowered.wave_size, Some(32));
    lowered
}

fn try_lower_native(native: &NativeProgram) -> Result<Lowered, ShaderError> {
    try_lower(native, false)
}

fn try_lower(native: &NativeProgram, counted: bool) -> Result<Lowered, ShaderError> {
    let p = ir::build(&native.code, native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, native).unwrap();
    let old = lower::TEST_HOST_WAVE.replace(Some(32));
    let parts = Parts {
        native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: vec![],
        outputs: vec![],
        prims: vec![],
        mesh_stride: 0,
    };
    let result = if counted {
        lower::lower_counted(&parts, true)
    } else {
        lower::lower(&parts)
    };
    lower::TEST_HOST_WAVE.set(old);
    result
}

/// The unabbreviated records written by victory-dxil, with their containing block IDs.
fn records(dxil: &[u8]) -> Vec<(u64, u64, Vec<u64>)> {
    struct Bits<'a> {
        bytes: &'a [u8],
        pos: usize,
    }
    impl Bits<'_> {
        fn fixed(&mut self, width: usize) -> u64 {
            let start = self.pos;
            self.pos += width;
            (0..width).fold(0, |value, n| {
                let at = start + n;
                value | (u64::from(self.bytes[at / 8] >> (at % 8) & 1) << n)
            })
        }

        fn vbr(&mut self, width: usize) -> u64 {
            let top = 1 << (width - 1);
            let mut value = 0;
            for shift in (0..64).step_by(width - 1) {
                let part = self.fixed(width);
                value |= (part & (top - 1)) << shift;
                if part < top {
                    return value;
                }
            }
            panic!("invalid VBR operand");
        }
    }

    let start = dxil.windows(4).position(|w| w == b"BC\xC0\xDE").unwrap();
    let mut bits = Bits {
        bytes: &dxil[start..],
        pos: 32,
    };
    let mut stack = vec![(0, 2, usize::MAX)];
    let mut records = Vec::new();
    while let Some(&(block, width, end)) = stack.last() {
        match bits.fixed(width) {
            0 => {
                bits.pos = end;
                stack.pop();
                if stack.len() == 1 {
                    break;
                }
            }
            1 => {
                let block = bits.vbr(8);
                let width = bits.vbr(4) as usize;
                bits.pos = bits.pos.next_multiple_of(32);
                let words = bits.fixed(32) as usize;
                stack.push((block, width, bits.pos + words * 32));
            }
            3 => {
                let code = bits.vbr(6);
                let len = bits.vbr(6);
                records.push((block, code, (0..len).map(|_| bits.vbr(6)).collect()));
            }
            abbrev => panic!("unexpected abbreviation {abbrev}"),
        }
    }
    records
}

struct Ir {
    /// Current absolute value ID at the record, its opcode, and operands.
    insts: Vec<(u64, u64, Vec<u64>)>,
    ints: Vec<Option<u32>>,
}

impl Ir {
    fn new(dxil: &[u8]) -> Self {
        let mut ints = Vec::new();
        let mut insts = Vec::new();
        let mut id = 0;
        for (block, code, args) in records(dxil) {
            match (block, code) {
                (8, 7 | 8) | (11, 3 | 6 | 7) => {
                    ints.push(None);
                    id += 1;
                }
                (11, 4) => {
                    let n = (args[0] >> 1) as u32;
                    ints.push(Some(if args[0] & 1 == 0 {
                        n
                    } else {
                        n.wrapping_neg()
                    }));
                    id += 1;
                }
                (12, _) => {
                    let void = matches!(code, 1 | 10 | 11 | 44)
                        || code == 34
                            && matches!(ints[(id - args[4]) as usize], Some(80 | 140 | 168 | 169));
                    insts.push((id, code, args));
                    if !void {
                        id += 1;
                    }
                }
                _ => {}
            }
        }
        Self { insts, ints }
    }

    fn constant(&self, id: u64) -> Option<u32> {
        self.ints.get(id as usize).copied().flatten()
    }

    fn bin(&self, op: Bin) -> impl Iterator<Item = (u64, u64, u64)> {
        self.insts
            .iter()
            .filter(move |(_, code, args)| *code == 2 && args[2] == op as u64)
            .map(|(id, _, args)| (*id, id - args[0], id - args[1]))
    }

    fn call(&self, opcode: u32) -> impl Iterator<Item = (u64, &[u64])> {
        self.insts
            .iter()
            .filter(move |(id, code, args)| {
                *code == 34 && self.constant(id - args[4]) == Some(opcode)
            })
            .map(|(id, _, args)| (*id, &args[5..]))
    }

    fn mask(&self, mask: u32) -> impl Iterator<Item = (u64, u64)> {
        self.bin(Bin::And).filter_map(move |(id, a, b)| {
            if self.constant(a) == Some(mask) {
                Some((id, b))
            } else if self.constant(b) == Some(mask) {
                Some((id, a))
            } else {
                None
            }
        })
    }

    fn is_console_thread(&self, value: u64) -> bool {
        self.bin(Bin::Add).any(|(id, a, b)| {
            id == value
                && [(a, b), (b, a)].into_iter().any(|(lane, base)| {
                    self.call(111).any(|(v, _)| v == lane) && self.call(118).any(|(v, _)| v == base)
                })
        })
    }

    fn partial_wave(&self, start: u32) -> u64 {
        self.insts
            .iter()
            .find(|&&(id, code, ref args)| {
                code == 28
                    && args[2] == u64::from(pred::IUGE)
                    && self.constant(id - args[1]) == Some(start)
                    && self.call(118).any(|(base, _)| base == id - args[0])
            })
            .expect("compare the wave ticket against the start of the partial wave")
            .0
    }

    fn has_call(&self, opcode: u32) -> bool {
        self.call(opcode).next().is_some()
    }
}

pub(super) fn assert_cndmask_lane_bits(dxil: &[u8]) {
    let ir = Ir::new(dxil);
    let (lane, thread) = ir
        .mask(63)
        .find(|&(_, input)| ir.is_console_thread(input))
        .expect("the relabelled thread index is masked to a console lane");
    let &(low, _, _) = ir
        .insts
        .iter()
        .find(|&&(id, code, ref args)| {
            code == 28
                && args[2] == u64::from(pred::IULT)
                && id - args[0] == lane
                && ir.constant(id - args[1]) == Some(32)
        })
        .expect("the lower mask word is selected using the console lane");
    let from_user_word = |value, word| {
        ir.insts.iter().any(|&(id, code, ref args)| {
            id == value
                && code == 26
                && args[1] == word
                && ir.call(59).any(|(call, args59)| {
                    call == id - args[0] && ir.constant(call - args59[1]) == Some(0)
                })
        })
    };
    let &(word, _, _) = ir
        .insts
        .iter()
        .find(|&&(id, code, ref args)| {
            code == 29
                && id - args[2] == low
                && from_user_word(id - args[0], 0)
                && from_user_word(id - args[1], 1)
        })
        .expect("select between distinct lower and upper mask words");
    let bit_index = ir
        .mask(31)
        .find_map(|(result, input)| {
            // The optimizer can drop the redundant mask to 63.
            (input == lane || input == thread).then_some(result)
        })
        .expect("the console lane index is reduced to a bit within the word");
    assert!(
        ir.bin(Bin::LShr)
            .any(|(_, a, b)| (a, b) == (word, bit_index)),
        "read the lane bit of the selected mask word"
    );
}

const STORE_V1_PER_THREAD: [u32; 3] = [
    0x3404_0082, // v_lshlrev_b32 v2, 2, v0
    0xE070_1000,
    0x8002_0102, // buffer_store_dword v1, v2, s[8:11], 0 offen
];

#[test]
fn a_direct_cap_aborts_before_the_exit_with_a_stripped_exec_guard() {
    let body = [
        0xBF82_0000, // s_branch -> header
        0xBF07_8000, // header: s_cmp_lg_u32 s0, 0
        0x857E_80C1, // s_cselect_b32 exec_lo, -1, 0
        0xBF84_FFFD, // s_cbranch_scc0 -> header
        0xE070_0000,
        0x8002_0000, // buffer_store_dword v0, off, s[8:11], 0
    ];
    let native = native_of(&body, false, 1);
    let p = ir::build(&native.code, native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    assert!(st.path_specialized[2]);
    assert_eq!(st.guards[2][0], None);

    let lowered = try_lower_native(&native).unwrap();
    assert!(lowered.loop_abort);
    let dxil = Ir::new(&lowered.dxil);
    let [(check, _, abort)] = counter_edges(&dxil)[..] else {
        panic!("expected one capped backedge");
    };
    let blocks: Vec<_> = dxil
        .insts
        .split_inclusive(|&(_, code, _)| matches!(code, 10 | 11))
        .collect();
    let (store, _) = dxil.call(140).next().expect("UAV store");
    let store_block = blocks
        .iter()
        .position(|block| block.iter().any(|&(id, code, _)| id == store && code == 34))
        .unwrap();
    assert!(blocks.iter().any(|b| matches!(b.last(), Some((_, 11, args))
        if args.len() == 3 && args[..2].contains(&check) && args[..2].contains(&(store_block as u64)))));
    assert_ne!(abort, store_block as u64);
}

#[test]
fn a_direct_or_folded_cap_aborts_before_a_path_resolved_descriptor() {
    struct RestoreLoopExit(Option<bool>);
    impl Drop for RestoreLoopExit {
        fn drop(&mut self) {
            super::TEST_LOOP_EXIT.set(self.0);
        }
    }

    for folded in [false, true] {
        let _restore = RestoreLoopExit(super::TEST_LOOP_EXIT.replace(Some(folded)));
        assert_eq!(super::loop_exit(), folded);
        let mut native = native_of(&[], false, 1);
        let mut words: Vec<u32> = vec![
            0xBE85_0380, // s_mov_b32 s5, 0
            0xBF07_8000, // s_cmp_lg_u32 s0, 0
            0xBF84_0002, // s_cbranch_scc0 -> preheader
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0
            0xBF82_0000, // preheader: s_branch -> header
            if folded { 0xBF84_0004 } else { 0xBF84_FFFF }, // s_cbranch_scc0 -> latch or header
            0xBF82_0000, // exit: s_branch -> store
            0xE070_0000,
            0x8002_0000, // buffer_store_dword v0, off, s[8:11], 0
            0xBF81_0000,
        ];
        if folded {
            words.push(0xBF82_FFFA); // latch: s_branch -> header
        }
        native.code = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let p = ir::build(&native.code, native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let [descriptor] = res.descriptors.as_slice() else {
            panic!("expected one descriptor");
        };
        assert!(matches!(descriptor.source, resource::Source::Loaded { .. }));
        assert!(!st.path_specialized.iter().any(|&specialized| specialized));

        let lowered = try_lower_native(&native).unwrap();
        assert!(lowered.loop_abort, "folded latch candidate: {folded}");
        let dxil = Ir::new(&lowered.dxil);
        let [(_, _, abort)] = counter_edges(&dxil)[..] else {
            panic!("expected one capped backedge, folded latch candidate: {folded}");
        };
        let (store, _) = dxil.call(140).next().expect("UAV store");
        let abort = dxil
            .insts
            .split_inclusive(|&(_, code, _)| matches!(code, 10 | 11))
            .nth(abort as usize)
            .unwrap();
        assert!(!abort.iter().any(|&(id, code, _)| id == store && code == 34));
    }
}

#[test]
fn a_branch_with_two_backedges_checks_both_header_counters() {
    let native = native_of(
        &[
            0xBF82_0003, // entry -> outer header
            0xBF82_0000, // inner header -> latch
            0xBF07_8000, // latch: s_cmp_lg_u32 s0, 0
            0xBF85_FFFD, // s_cbranch_scc1 -> inner header, else outer header
            0xBF07_8001, // outer header: s_cmp_lg_u32 s1, 0
            0xBF85_FFFB, // s_cbranch_scc1 -> inner header, else end
        ],
        false,
        1,
    );
    let dxil = Ir::new(&try_lower_native(&native).unwrap().dxil);
    let [
        (inner_check, inner, abort),
        (outer_check, outer, also_abort),
    ] = counter_edges(&dxil)[..]
    else {
        panic!("expected two capped backedges");
    };
    assert_ne!(inner, outer);
    assert_eq!(abort, also_abort);
    assert!(dxil.insts.iter().any(|&(_, code, ref args)| {
        code == 11
            && args.len() == 3
            && args[..2].contains(&inner_check)
            && args[..2].contains(&outer_check)
    }));
}

/// Check that each cap either advances its own header phi or returns.
fn counter_edges(dxil: &Ir) -> Vec<(u64, u64, u64)> {
    let blocks: Vec<_> = dxil
        .insts
        .split_inclusive(|&(_, code, _)| matches!(code, 10 | 11))
        .collect();
    blocks
        .iter()
        .enumerate()
        .filter_map(|(check, block)| {
            let &(id, 11, ref args) = block.last()? else {
                return None;
            };
            let &[header, abort, cond] = args.as_slice() else {
                return None;
            };
            let (cmp, _, operands) = block.iter().find(|&&(v, code, ref args)| {
                v == id - cond && code == 28 && args[2] == u64::from(pred::IULT)
            })?;
            let next = cmp - operands[0];
            let (_, phi, one) = dxil.bin(Bin::Add).find(|&(v, _, _)| v == next)?;
            assert_eq!(dxil.constant(one), Some(1));
            assert_eq!(blocks[abort as usize].last().unwrap().1, 10);
            let (_, _, incoming) = blocks[header as usize]
                .iter()
                .find(|&&(v, code, _)| v == phi && code == 16)
                .expect("the checked target must contain the counter phi");
            assert!(
                incoming[1..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|&[value, pred]| {
                        pred == check as u64 && (value & 1) == 1 && phi + (value >> 1) == next
                    })
            );
            Some((check as u64, header, abort))
        })
        .collect()
}

#[test]
fn wave32_cndmask_dxil_selects_the_console_mask_bit() {
    let body = [
        [
            0xD501_0001,
            0x0001_0481, // v_cndmask_b32_e64 v1, 1, 2, s[0:1]
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let lowered = lower(&body, 64);
    assert_cndmask_lane_bits(&lowered.dxil);
}

#[test]
fn wave32_dpp_uses_console_rows_but_shuffles_within_each_half() {
    let body = [
        [
            0x7E02_0285, // v_mov_b32 v1, 5
            0x7E02_02FA,
            0xCF01_4000, // v_mov_b32_dpp v1, v0 row_mirror row_mask:12 bank_mask:15
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let lowered = lower(&body, 64);
    let dxil = Ir::new(&lowered.dxil);
    let rows = dxil.bin(Bin::LShr).filter_map(|(id, lane, shift)| {
        if dxil.constant(shift) != Some(4) {
            return None;
        }
        let masked = dxil
            .mask(63)
            .any(|(v, input)| v == lane && dxil.is_console_thread(input));
        if !masked && !dxil.is_console_thread(lane) {
            return None;
        }
        dxil.mask(3)
            .find_map(|(row, input)| (input == id).then_some(row))
            .or_else(|| masked.then_some(id))
    });
    assert!(
        rows.into_iter().any(|row| dxil
            .bin(Bin::LShr)
            .any(|(_, mask, shift)| dxil.constant(mask) == Some(0b1100) && shift == row)),
        "row mask 0b1100 must select upper-half rows 2 and 3 from the console lane"
    );
    assert!(
        dxil.call(117)
            .any(|(id, args)| dxil.bin(Bin::Xor).any(|(shuffle, a, b)| {
                shuffle == id - args[1]
                    && [(a, b), (b, a)].into_iter().any(|(lane, mask)| {
                        dxil.constant(mask) == Some(15) && dxil.call(111).any(|(v, _)| v == lane)
                    })
            })),
        "row_mirror must shuffle using the host lane xor 15"
    );
}

#[test]
fn wave32_first_lane_shares_live_nonuniform_values_between_halves() {
    for (source, exchanges) in [(0x7E06_0200, false), (0x7E06_0300, true)] {
        let body = [
            [
                source,      // v_mov_b32 v3, s0 (uniform) or v0 (nonuniform)
                0x7E18_0503, // v_readfirstlane_b32 s12, v3
                0x7E06_020C, // v_mov_b32 v3, s12
                0x7E02_02FA,
                0xFF00_E403, // v_mov_b32_dpp v1, v3 quad_perm:[0,1,2,3]
            ]
            .as_slice(),
            &STORE_V1_PER_THREAD,
        ]
        .concat();
        let lowered = lower(&body, 64);
        let dxil = Ir::new(&lowered.dxil);
        assert_eq!(dxil.insts.iter().any(|&(_, code, _)| code == 20), exchanges);
        assert!(
            dxil.has_call(140),
            "the read result must be stored in the UAV"
        );
    }
}

#[test]
fn wave32_first_lane_of_a_wave_uniform_vector_phi_needs_no_exchange() {
    let body = [
        [
            0x7E06_0200, // v_mov_b32 v3, s0
            0x7D84_0680, // v_cmp_eq_u32 vcc, 0, v3
            0xBF87_0002, // s_cbranch_vccnz -> taken
            0x7E06_0281, // v_mov_b32 v3, 1
            0xBF82_0001, // s_branch -> join
            0x7E06_0282, // taken: v_mov_b32 v3, 2
            0x7E18_0503, // join: v_readfirstlane_b32 s12, v3
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let lowered = try_lower_native(&native_of(&body, true, 64)).unwrap();
    let dxil = Ir::new(&lowered.dxil);
    assert!(dxil.has_call(140), "the first-lane result must stay live");
    assert!(!dxil.has_call(80), "the wave-uniform phi needs no exchange");
}

#[test]
fn wave32_local_fallback_refuses_a_nonuniform_first_lane_read() {
    let body = [
        [
            0x7E18_0500, // v_readfirstlane_b32 s12, v0
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let native = native_of(&body, true, 64);
    let dxil = Ir::new(&lower_native(&native).dxil);
    assert!(dxil.insts.iter().any(|&(_, code, _)| code == 20));
    assert!(matches!(
        lower::with_local_waves(|| try_lower_native(&native)),
        Err(ShaderError::Unsupported {
            what: "a nonuniform first-lane read in a half-wave",
            ..
        })
    ));
}

#[test]
fn a_wave_dependent_scalar_branch_cannot_guard_a_group_exchange() {
    for (src, group_size, allowed) in [
        (0xBF06_800C, 64, true), // s_cmp_eq_u32 s12, 0
        (0xBF06_800C, 96, false),
        (0xBF06_800C, 128, false),
        (0xBF06_8000, 128, true), // s_cmp_eq_u32 s0, 0 (root constant)
    ] {
        let body = [
            [
                0x7E18_0500, // v_readfirstlane_b32 s12, v0
                src,
                0xBF84_0006, // s_cbranch_scc0 -> end
                0x7E1A_0500, // v_readfirstlane_b32 s13, v0
                0x800D_0C0D, // s_add_u32 s13, s13, s12
                0x7E02_020D, // v_mov_b32 v1, s13
            ]
            .as_slice(),
            &STORE_V1_PER_THREAD,
        ]
        .concat();
        let result = try_lower_native(&native_of(&body, true, group_size));
        if allowed {
            assert!(Ir::new(&result.unwrap().dxil).has_call(80));
        } else {
            assert!(matches!(
                result,
                Err(ShaderError::Unsupported {
                    what: "a first-lane read where not every lane runs",
                    ..
                })
            ));
        }
    }
}

#[test]
fn a_wave_dependent_backedge_cannot_repeat_a_group_exchange() {
    for tail in [
        [
            0xBF06_800C, // s_cmp_eq_u32 s12, 0
            0xBF85_FFFD, // s_cbranch_scc1 -> header
        ]
        .as_slice(),
        &[
            0xBF82_0000, // s_branch -> body
            0xBF06_800C, // body: s_cmp_eq_u32 s12, 0
            0xBF84_0001, // s_cbranch_scc0 -> exit
            0xBF82_FFFB, // latch: s_branch -> header
        ],
    ] {
        let body = [
            [
                0xBF82_0000, // s_branch -> header
                0x7E18_0500, // header: v_readfirstlane_b32 s12, v0
            ]
            .as_slice(),
            tail,
            &[0x7E02_020C], // v_mov_b32 v1, s12
            &STORE_V1_PER_THREAD,
        ]
        .concat();
        assert!(matches!(
            try_lower_native(&native_of(&body, true, 128)),
            Err(ShaderError::Unsupported {
                what: "a first-lane read where not every lane runs",
                ..
            })
        ));
    }
}

#[test]
fn a_lane_dependent_self_loop_cannot_repeat_a_split_wave_exchange() {
    let body = [
        [
            0xBF82_0000, // s_branch -> header
            0x7E18_0500, // header: v_readfirstlane_b32 s12, v0
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
        &[
            0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
            0xBF87_FFF9, // s_cbranch_vccnz -> header
        ],
    ]
    .concat();
    let result = try_lower_native(&native_of(&body, true, 64));
    assert!(matches!(
        result,
        Err(ShaderError::Unsupported {
            what: "a first-lane read where not every lane runs",
            ..
        })
    ));
}

#[test]
fn a_wave_dependent_cap_prevents_a_post_loop_group_exchange() {
    for group_uniform in [false, true] {
        let compare = if group_uniform {
            0xBF06_8000 // s_cmp_eq_u32 s0, 0
        } else {
            0xBF06_800C // s_cmp_eq_u32 s12, 0
        };
        let body = [
            [
                0x7E18_0500, // v_readfirstlane_b32 s12, v0
                0xBF82_0000, // s_branch -> header
                compare,     // header
                0xBF85_0002, // s_cbranch_scc1 -> exit
                0x7E08_0280, // latch: v_mov_b32 v4, 0
                0xBF82_FFFC, // s_branch -> header
                0x7E1A_0500, // exit: v_readfirstlane_b32 s13, v0
                0x7E02_020D, // v_mov_b32 v1, s13
            ]
            .as_slice(),
            &STORE_V1_PER_THREAD,
        ]
        .concat();
        let result = try_lower_native(&native_of(&body, true, 128));
        if group_uniform {
            let lowered = result.unwrap();
            assert!(lowered.loop_abort);
            let dxil = Ir::new(&lowered.dxil);
            let (store, args) = dxil.call(140).next().expect("post-loop UAV store");
            assert!(
                dxil.insts
                    .iter()
                    .any(|&(id, code, _)| id == store - args[3] && code == 20)
            );
        } else {
            assert!(matches!(
                result,
                Err(ShaderError::Unsupported {
                    what: "a first-lane read where not every lane runs",
                    ..
                })
            ));
        }
    }
}

#[test]
fn a_wave_dependent_direct_cap_cannot_strand_a_title_barrier() {
    let body = [
        [
            0x7E18_0500, // v_readfirstlane_b32 s12, v0
            0xBF82_0000, // s_branch -> header
            0xBF07_800C, // header: s_cmp_lg_u32 s12, 0
            0x85FE_80C1, // s_cselect_b64 exec, -1, 0
            0xBF84_FFFD, // s_cbranch_scc0 -> header
            0xBF8A_0000, // s_barrier
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let lowered = lower(&body, 128);
    assert!(lowered.loop_abort);
    let dxil = Ir::new(&lowered.dxil);
    let (store, _) = dxil.call(140).next().expect("post-loop UAV store");
    let block = dxil
        .insts
        .split_inclusive(|&(_, code, _)| matches!(code, 10 | 11))
        .find(|block| block.iter().any(|&(id, code, _)| id == store && code == 34))
        .unwrap();
    let [(barrier, args)] = dxil
        .call(80)
        .filter(|&(id, args)| {
            dxil.constant(id - args[0])
                .is_some_and(|mode| mode & 2 != 0)
        })
        .collect::<Vec<_>>()[..]
    else {
        panic!("expected the title barrier with a UAV fence");
    };
    assert!(
        block
            .iter()
            .any(|&(id, code, _)| id == barrier && code == 34)
    );
    let wait = u32::from(super::group_sync() == 2);
    assert_eq!(dxil.constant(barrier - args[0]), Some(wait | 2 | 8));
}

#[test]
fn a_mesh_wave_index_cap_cannot_strand_a_title_barrier() {
    let words = [
        0xBF06_8003u32, // s_cmp_eq_u32 s3, 0
        0xBF85_0002,    // s_cbranch_scc1 -> loop
        0xBF8A_0000,    // s_barrier
        0xBF81_0000,    // s_endpgm
        0xBF82_FFFF,    // loop: s_branch -> loop
    ];
    let native = NativeProgram {
        stage: HwStage::Ms,
        wave64: true,
        vgprs: 16,
        layout: vec![],
        used: vec![],
        io: StageIo::Ms(crate::native::MeshIo {
            outputs: vec![],
            clip_cntl: 0,
            threads: 128,
            max_vertices: 128,
            max_primitives: 128,
            topology: 2,
            lds_bytes: 512,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let lowered = try_lower_native(&native).unwrap();
    assert!(lowered.loop_abort);
    let dxil = Ir::new(&lowered.dxil);
    let barriers: Vec<_> = dxil
        .call(80)
        .map(|(id, args)| dxil.constant(id - args[0]))
        .collect();
    let wait = u32::from(super::group_sync() == 2);
    assert_eq!(barriers, [Some(wait | 8)]);
}

#[test]
fn a_short_producer_consumer_lds_loop_keeps_the_default_group_wait() {
    let body = [
        [
            0x7E18_0500, // v_readfirstlane_b32 s12, v0 (0 or 32)
            0x800C_810C, // loop: s_add_u32 s12, s12, 1
            0xBF06_A10C, // s_cmp_eq_u32 s12, 33 (33 or 1 iterations)
            0x857E_80C1, // s_cselect_b32 exec_lo, -1, 0
            0xBF84_FFFC, // s_cbranch_scc0 -> loop
            0x3404_0082, // v_lshlrev_b32 v2, 2, v0
            0xD834_0000,
            0x0000_0002, // ds_write_b32 v2, v0
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
            0xBF8A_0000, // s_barrier
            0x3A04_04FF,
            128, // v_xor_b32 v2, 128, v2 (read the other wave's data)
            0xD8D8_0000,
            0x0100_0002, // ds_read_b32 v1, v2
            0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let mut native = native_of(&body, false, 64);
    let StageIo::Cs(cs) = &mut native.io else {
        unreachable!();
    };
    cs.rsrc2 |= 1 << 15; // 512 bytes of LDS.
    let lowered = try_lower_native(&native).unwrap();
    assert!(lowered.loop_abort);
    let dxil = Ir::new(&lowered.dxil);
    assert!(dxil.has_call(140), "the consumer must store the LDS value");
    let barriers: Vec<_> = dxil
        .call(80)
        .map(|(id, args)| dxil.constant(id - args[0]))
        .collect();
    let wait = u32::from(super::group_sync() == 2);
    assert_eq!(barriers, [Some(wait | 2 | 8)]);
}

#[test]
fn a_divergent_scalar_phi_cannot_select_a_split_wave_readlane_source() {
    let body = [
        [
            0x7D88_00A0, // v_cmp_gt_u32 vcc, 32, v0
            0xBF87_0002, // s_cbranch_vccnz -> lower half
            0xBE8C_03A0, // s_mov_b32 s12, 32
            0xBF82_0001, // s_branch -> join
            0xBE8C_0380, // lower half: s_mov_b32 s12, 0
            0xD760_000D,
            0x0000_1900, // join: v_readlane_b32 s13, v0, s12
            0x7E02_020D, // v_mov_b32 v1, s13
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let error = try_lower_native(&native_of(&body, true, 64)).err();
    assert!(
        matches!(
            error,
            Some(ShaderError::Unsupported {
                what: "readlane with divergent selector",
                ..
            })
        ),
        "{error:?}"
    );
}

#[test]
fn a_divergent_scalar_phi_cannot_strand_a_split_wave_exchange() {
    let body = [
        [
            0x7D88_00A0, // v_cmp_gt_u32 vcc, 32, v0
            0xBF87_0002, // s_cbranch_vccnz -> taken
            0xBE8C_0380, // s_mov_b32 s12, 0
            0xBF82_0001, // s_branch -> join
            0xBE8C_0381, // taken: s_mov_b32 s12, 1
            0xBF06_800C, // join: s_cmp_eq_u32 s12, 0
            0xBF85_0001, // s_cbranch_scc1 -> exchange
            0xBF82_FFFF, // loop: s_branch -> loop
            0xD760_000D,
            0x0001_7F00, // exchange: v_readlane_b32 s13, v0, 63
            0x7E02_020D, // v_mov_b32 v1, s13
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let error = try_lower_native(&native_of(&body, true, 64)).err();
    assert!(
        matches!(
            error,
            Some(ShaderError::Unsupported {
                what: "a lane read where not every lane runs",
                ..
            })
        ),
        "{error:?}"
    );
}

#[test]
fn a_predicate_independent_direct_cap_reaches_a_post_loop_group_exchange() {
    let body = [
        [
            0x7E18_0500, // v_readfirstlane_b32 s12, v0
            0xBF82_0000, // s_branch -> header
            0xBF06_800C, // header: s_cmp_eq_u32 s12, 0
            0xBF85_FFFE, // s_cbranch_scc1 -> header
            0xD760_000D,
            0x0001_7F00, // v_readlane_b32 s13, v0, 63
            0x7E02_020D, // v_mov_b32 v1, s13
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let lowered = lower(&body, 128);
    assert!(!lowered.loop_abort);
    let dxil = Ir::new(&lowered.dxil);
    let (store, args) = dxil.call(140).next().expect("post-loop UAV store");
    assert!(
        dxil.insts
            .iter()
            .any(|&(id, code, _)| id == store - args[3] && code == 20)
    );
}

#[test]
fn split_wave_exchange_refuses_lds_over_the_group_limit() {
    let body = [
        [
            0x7E18_0500, // v_readfirstlane_b32 s12, v0
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let mut native = native_of(&body, true, 128);
    let StageIo::Cs(cs) = &mut native.io else {
        unreachable!();
    };
    cs.rsrc2 |= 64 << 15; // 8192 title LDS dwords
    assert!(matches!(
        try_lower_native(&native),
        Err(ShaderError::Unsupported {
            what: "split-wave LDS exceeds 32 KiB",
            ..
        })
    ));
}

#[test]
fn counted_dispatch_first_lane_excludes_padding_from_exec() {
    let body = [
        [
            0x7DA4_008A, // v_cmpx_eq_u32 exec, 10, v0
            0x7E18_0500, // v_readfirstlane_b32 s12, v0
            0xBEFE_04C1, // s_mov_b64 exec, -1
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let lowered = try_lower(&native_of(&body, true, 64), true).unwrap();
    assert!(
        lowered
            .user_data
            .iter()
            .any(|u| { u.root == RootType::Other(super::USER_DISPATCH_THREADS_X) })
    );
    let dxil = Ir::new(&lowered.dxil);
    let (read, args) = dxil.call(117).next().expect("read the first active lane");
    let source = read - args[0];
    let (ballot, args) = dxil.call(116).next().expect("first-lane ballot");
    let (_, a, b) = dxil
        .bin(Bin::And)
        .find(|&(v, _, _)| v == ballot - args[0])
        .expect("ballot must intersect EXEC with the dispatch limit");
    let eq_ten = |value| {
        dxil.insts.iter().any(|&(id, code, ref args)| {
            id == value
                && code == 28
                && args[2] == u64::from(pred::EQ)
                && [(id - args[0], id - args[1]), (id - args[1], id - args[0])]
                    .into_iter()
                    .any(|(a, b)| a == source && dxil.constant(b) == Some(10))
        })
    };
    let runs = if eq_ten(a) {
        b
    } else {
        assert!(eq_ten(b));
        a
    };
    assert!(dxil.bin(Bin::Or).any(|(id, inside, all)| {
        id == runs
            && [inside, all].into_iter().any(|v| {
                dxil.insts.iter().any(|&(id, code, ref args)| {
                    id == v && code == 28 && args[2] == u64::from(pred::IULT)
                })
            })
    }));
    let first = dxil
        .call(118)
        .find(|&(id, args)| id - args[0] == source)
        .expect("unmasked first lane provides the fallback")
        .0;
    // With a dispatch of five threads, no lane can satisfy both conditions.
    assert!(dxil.insts.iter().any(|&(id, code, ref args)| {
        code == 29 && id - args[0] == read && id - args[1] == first
    }));
}

#[test]
fn wave32_exchange_initialises_the_absent_upper_half_of_the_last_wave() {
    // Move the numeric high word of a wave64 lane mask to a UAV. The final
    // wave of a 96-thread group has no upper half to produce its ballot.
    let body = [
        [
            0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
            0x7E02_026B, // v_mov_b32 v1, vcc_hi
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    for (dims, zero_slot) in [
        ([64, 1, 1], None),
        ([65, 1, 1], Some(3)),
        ([16, 6, 1], Some(3)), // 96 threads arranged in 2-D
        ([97, 1, 1], None),
        ([10, 10, 1], None), // 100 threads with 4 lanes in the final upper half
        ([127, 1, 1], None),
        ([128, 1, 1], None),
        ([20, 4, 2], Some(5)), // 160 threads arranged in 3-D
    ] {
        let mut native = native_of(&body, true, 1);
        let StageIo::Cs(cs) = &mut native.io else {
            unreachable!()
        };
        cs.threads = dims;
        let lowered = lower_native(&native);
        let dxil = Ir::new(&lowered.dxil);
        assert!(dxil.has_call(116), "the lane mask must come from a ballot");
        assert!(dxil.insts.iter().any(|&(_, code, _)| code == 20));
        // The counter occupies slot 2 * ceil(threads / 64). The other constant
        // zero store, when present, initializes the last wave's upper slot.
        let counter = 2 * dims.iter().product::<u32>().div_ceil(64);
        let zero_stores: Vec<_> = dxil
            .insts
            .iter()
            .filter_map(|&(id, code, ref args)| {
                if code != 44 || dxil.constant(id - args[1]) != Some(0) {
                    return None;
                }
                dxil.insts.iter().find_map(|&(ptr, code, ref gep)| {
                    (ptr == id - args[0] && code == 43)
                        .then(|| dxil.constant(ptr - gep[4]))
                        .flatten()
                })
            })
            .collect();
        assert_eq!(
            zero_stores
                .into_iter()
                .filter(|&i| i != counter)
                .collect::<Vec<_>>(),
            zero_slot.into_iter().collect::<Vec<_>>(),
            "{dims:?}: only an absent upper ballot slot needs initialization",
        );
    }
}

#[test]
fn wave32_partial_wave_readlane_zeros_a_nonexistent_source() {
    let body = [
        [
            0xD760_000C,
            0x0001_7F00, // v_readlane_b32 s12, v0, 63
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let dxil = Ir::new(&lower(&body, 96).dxil);
    let tail = dxil.partial_wave(64);
    let selects: Vec<_> = dxil
        .insts
        .iter()
        .filter(|&&(id, code, ref args)| {
            code == 29 && id - args[2] == tail && dxil.constant(id - args[0]) == Some(0)
        })
        .collect();
    assert!(
        selects
            .iter()
            .any(|&&(id, _, ref args)| dxil.constant(id - args[1]) == Some(63)),
        "redirect the absent source to live lane 0 for LDS"
    );
    assert!(
        selects.iter().any(|&&(id, _, ref args)| dxil
            .insts
            .iter()
            .any(|&(value, code, _)| { code == 20 && value == id - args[1] })),
        "send zero to the UAV for the absent source"
    );
}

#[test]
fn wave64_readlane_wraps_67_to_lane_3_in_full_and_partial_waves() {
    let body = [
        [
            0xD760_000C,
            0x0001_FF00, // v_readlane_b32 s12, v0, 67
            67,
            0x7E02_020C, // v_mov_b32 v1, s12
        ]
        .as_slice(),
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    for threads in [64, 96] {
        let dxil = Ir::new(&lower(&body, threads).dxil);
        let (lane, _) = dxil
            .mask(63)
            .find(|&(_, v)| dxil.is_console_thread(v))
            .unwrap();
        assert!(
            dxil.insts.iter().any(|&(id, code, ref args)| {
                code == 28
                    && args[2] == u64::from(pred::EQ)
                    && id - args[0] == lane
                    && dxil.constant(id - args[1]) == Some(3)
            }),
            "{threads} threads: lane 3 must write the exchange slot"
        );
        let (store, args) = dxil
            .call(140)
            .next()
            .expect("the result is written to the UAV");
        assert!(
            dxil.insts
                .iter()
                .any(|&(id, code, _)| id == store - args[3] && code == 20),
            "{threads} threads: the UAV must receive the exchanged value"
        );
    }
}

fn graphics_readlane(selector: &[u32], wave64: bool) -> Ir {
    let body = [
        selector,
        &[
            0x7E00_0201, // v_mov_b32 v0, s1
            0xD760_000C,
            0x0000_0500, // v_readlane_b32 s12, v0, s2
            0x7E02_020C, // v_mov_b32 v1, s12
            0xE070_0000,
            0x8002_0100, // buffer_store_dword v1, off, s[8:11], 0
        ],
    ]
    .concat();
    let mut native = native_of(&body, wave64, 32);
    native.stage = HwStage::Ps;
    native.io = StageIo::Ps {
        inputs: vec![],
        input_addr: 0,
        db_shader_control: 0,
        patches: vec![],
    };
    Ir::new(&try_lower_native(&native).unwrap().dxil)
}

fn host_readlane_selector(dxil: &Ir) -> u64 {
    let (read, args) = dxil.call(117).last().expect("dynamic lane read");
    let masked = read - args[1];
    assert!(!dxil.mask(31).any(|(id, _)| id == masked));
    let (count, _) = dxil.call(112).next().expect("host wave lane count");
    let mask = dxil
        .bin(Bin::Sub)
        .find_map(|(id, a, b)| (a == count && dxil.constant(b) == Some(1)).then_some(id))
        .expect("host wave lane count minus one");
    let (_, a, b) = dxil
        .bin(Bin::And)
        .find(|&(id, _, _)| id == masked)
        .expect("waveReadLaneAt uses a masked selector");
    if a == mask {
        b
    } else {
        assert_eq!(b, mask, "waveReadLaneAt uses the host wave mask");
        a
    }
}

#[test]
fn graphics_readlane_masks_an_ordinary_sgpr_selector_by_host_width() {
    for wave64 in [false, true] {
        let dxil = graphics_readlane(&[0x8002_FF00, 67], wave64); // s_add_u32 s2, s0, 67
        let selector = host_readlane_selector(&dxil);
        assert!(dxil.bin(Bin::Add).any(|(sum, a, b)| {
            sum == selector && [a, b].into_iter().any(|v| dxil.constant(v) == Some(67))
        }));
    }
}

#[test]
fn wave32_graphics_readlane_preserves_a_host_lane_after_scalar_arithmetic() {
    let dxil = graphics_readlane(
        &[
            0xD765_0002,
            0x0001_00C1, // v_mbcnt_lo_u32_b32 v2, -1, 0
            0x7E04_0502, // v_readfirstlane_b32 s2, v2
            0x8002_8002, // s_add_u32 s2, s2, 0
        ],
        false,
    );
    host_readlane_selector(&dxil);
    assert!(dxil.has_call(118));
}

#[test]
fn wave32_partial_wave_and_keeps_its_own_reduction() {
    let mut reduction = super::wave::WAVE_OR_V7_TO_S7;
    reduction[2] += 0x41; // v_cndmask selects -1 instead of 0 outside saved EXEC.
    for i in [3, 5, 7, 9, 13, 16] {
        reduction[i] -= 1 << 25; // Replace v_or_b32 with v_and_b32.
    }
    let body = [
        [0x7E0E_0300].as_slice(), // v_mov_b32 v7, v0
        &reduction,
        &[0x7E02_0207], // v_mov_b32 v1, s7
        &STORE_V1_PER_THREAD,
    ]
    .concat();
    let dxil = Ir::new(&lower(&body, 96).dxil);
    let tail = dxil.partial_wave(64);
    let and = dxil
        .call(120)
        .find(|&(id, args)| dxil.constant(id - args[1]) == Some(0))
        .expect("waveActiveBit.i32 AND")
        .0;
    assert!(
        dxil.insts.iter().any(|&(id, code, ref args)| {
            code == 29
                && id - args[2] == tail
                && id - args[0] == and
                && dxil.bin(Bin::And).any(|(v, _, _)| v == id - args[1])
        }),
        "the final wave must keep its own AND instead of combining it with zero"
    );
}
