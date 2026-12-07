//! Dark screen edges (`VICTORY_DARK_EDGES=0`): the title's PostFX composite
//! multiplies the picture by a vertical and a horizontal colour gradient (the
//! "dark edges": the timecycle's `postfx_grad_*`: at night its top is
//! multiplied by 0.1 and its bottom by 0.3, with a part the card works out
//! from the picture), and the local-exposure bilateral grid carries a copy of
//! the same gradient. With the switch at `0` the six multiplies of each are
//! made multiplies by 1.0, so the colour goes on unchanged and no square
//! blocks show where the grid's copy and the composite's disagree.
//!
//! Ported from gamingwithhomie/larp PR #591 `5a48d3c`
//! (`crates/larp-shader/src/emit/postfx.rs`, GPL-3.0-or-later), which ported
//! Darner's (TrustNo1, git.gtahub.st/trustno1/Darner) `postfx.rs`, whose
//! gradient is after ZiZc3's VI-Patch "No Dark Edges". The matchers are
//! Darner's, shape for shape and constant for constant; only the gradient
//! strip is here (our vignette and depth of field are live title-code hooks in
//! `victory-loader/src/postfx.rs`).
//!
//! The console code is patched before translation, and only where a program
//! has exactly the shape looked for; anything else is left as it is.

use crate::gfx10::{self, Fields, Operand};
use crate::native::{HwStage, NativeProgram};

/// The PostFX composite's screen gradient. In `PS_Composite*_97148495` a
/// colour from top to bottom (constants from 0x290, sixteen dwords; lerps on
/// the pixel's height, `v_fmac_f32 g, x, v5`) and one from left to right
/// (from 0x2d0; lerps on its width, `..., v4`) are made at the pixel's place,
/// and before the first `s_cbranch_scc1` after the second load the scene's
/// colour is multiplied by both, a channel at a time, in six one-word
/// `v_mul_legacy_f32` (in a row in some variants, among other instructions in
/// others): `a = gv * c` (`gv` last written by a lerp on v5, `c` not) and
/// `a' = a * gh` (`a` last written by one of those, `gh` by a lerp on v4).
/// Returns the six instructions' byte offsets and their replacements, the
/// same multiplies by 1.0 (`a = 1.0 * c`, `a' = 1.0 * a`), so the colour goes
/// on unchanged. Anything else (not three of each, a product taken twice) is
/// left alone.
fn find_postfx_gradient_muls(native: &NativeProgram) -> Option<[(usize, u32); 6]> {
    if native.stage != HwStage::Ps {
        return None;
    }
    let insns = gfx10::decode(&native.code).ok()?;
    let load16 = |i: &gfx10::Instruction, at: i32| {
        i.name() == Some("s_buffer_load_dwordx16")
            && matches!(
                i.fields(native.wave64),
                Fields::Smem {
                    data: Some(Operand::Scalar { dwords: 16, .. }),
                    offset,
                    ..
                } if offset == at
            )
    };
    let start = insns.iter().position(|i| load16(i, 0x290))?;
    let horizontal = start + insns[start..].iter().position(|i| load16(i, 0x2d0))?;
    let end = horizontal
        + insns[horizontal..]
            .iter()
            .position(|i| i.name() == Some("s_cbranch_scc1"))?;
    let last_writer = |k: usize, r: u32| (start..k).rev().find(|&j| writes_vgpr(&insns[j], r));
    let lerp_on = |k: usize, r: u32, uv: u32| {
        last_writer(k, r).is_some_and(|j| {
            matches!(insns[j].words.as_slice(), &[w] if w >> 25 == 0x2b && (w >> 9) & 0xff == uv)
        })
    };
    // (vdst, vsrc1, src0 as a VGPR) of a one-word VOP2 v_mul_legacy_f32.
    let mul = |i: &gfx10::Instruction| -> Option<(u32, u32, u32)> {
        let &[w] = i.words.as_slice() else {
            return None;
        };
        let src0 = w & 0x1ff;
        (i.name() == Some("v_mul_legacy_f32") && w >> 25 == 0x07 && src0 >= 256)
            .then(|| ((w >> 17) & 0xff, (w >> 9) & 0xff, src0 - 256))
    };
    let mut firsts: Vec<(usize, u32, u32)> = Vec::new();
    let mut seconds: Vec<(usize, u32, u32, usize)> = Vec::new();
    for k in horizontal..end {
        let Some((d, s1, s0)) = mul(&insns[k]) else {
            continue;
        };
        let pair = [(s0, s1), (s1, s0)];
        if let Some(&(_, c)) = pair
            .iter()
            .find(|&&(g, c)| lerp_on(k, g, 5) && !lerp_on(k, c, 5))
        {
            firsts.push((k, d, c));
        } else if let Some((a, j)) = pair.iter().find_map(|&(a, h)| {
            let j = last_writer(k, a)?;
            (lerp_on(k, h, 4) && firsts.iter().any(|f| f.0 == j)).then_some((a, j))
        }) {
            seconds.push((k, d, a, j));
        }
    }
    if firsts.len() != 3 || seconds.len() != 3 {
        return None;
    }
    let mut paired: Vec<usize> = seconds.iter().map(|s| s.3).collect();
    paired.sort_unstable();
    paired.dedup();
    if paired.len() != 3 {
        return None;
    }
    // The inline constant 1.0, and the one-word VOP2 `v_mul_legacy_f32`.
    const ONE: u32 = 0xf2;
    let op = |vdst: u32, vsrc1: u32| 0x0e00_0000 | (vdst << 17) | (vsrc1 << 9) | ONE;
    let mut out = [(0, 0); 6];
    for (n, (k, d, src)) in firsts
        .iter()
        .copied()
        .chain(seconds.iter().map(|&(k, d, a, _)| (k, d, a)))
        .enumerate()
    {
        out[n] = (insns[k].offset, op(d, src));
    }
    Some(out)
}

/// The local-exposure grid's copy of the screen gradient
/// (`BilateralGrid:CS_ComputeLuminanceBilateralGrid_fd055897`): the composite
/// picks its local exposure out of a bilateral grid by the brightness of its
/// colour after the gradient, and the grid is built from the scene multiplied
/// by the same gradient (worked out again from the same constants and lerped
/// on the pixel's place). With the gradient taken out of the composite alone
/// the brightness looked up is not the one the grid was built from: blocks of
/// the grid's size, lighter or darker, show wherever bright and dark meet.
/// So it is taken out here too: three `v_mul_legacy_f32 a = g * c` (`c` last
/// written by an image sample, `g` by a one-word `v_fmac_f32` lerp on one
/// register) and three `a' = a * h` (`a` one of those products, `h` a lerp on
/// another register), made multiplies by 1.0 as in
/// [`find_postfx_gradient_muls`]. Anything else is left alone.
fn find_grid_gradient_muls(native: &NativeProgram) -> Option<[(usize, u32); 6]> {
    if native.stage != HwStage::Cs {
        return None;
    }
    let insns = gfx10::decode(&native.code).ok()?;
    let last_writer = |k: usize, r: u32| (0..k).rev().find(|&j| writes_vgpr(&insns[j], r));
    // The register a one-word `v_fmac_f32` that last wrote `r` lerps on.
    let lerp_on = |k: usize, r: u32| {
        last_writer(k, r).and_then(|j| match insns[j].words.as_slice() {
            &[w] if w >> 25 == 0x2b => Some((w >> 9) & 0xff),
            _ => None,
        })
    };
    let sampled = |k: usize, r: u32| {
        last_writer(k, r).is_some_and(|j| insns[j].words.first().is_some_and(|w| w >> 26 == 0x3c))
    };
    let mul = |i: &gfx10::Instruction| -> Option<(u32, u32, u32)> {
        let &[w] = i.words.as_slice() else {
            return None;
        };
        let src0 = w & 0x1ff;
        (i.name() == Some("v_mul_legacy_f32") && w >> 25 == 0x07 && src0 >= 256)
            .then(|| ((w >> 17) & 0xff, (w >> 9) & 0xff, src0 - 256))
    };
    // (index, vdst, colour, lerp register) and (index, vdst, product, its
    // first's index, lerp register).
    let mut firsts: Vec<(usize, u32, u32, u32)> = Vec::new();
    let mut seconds: Vec<(usize, u32, u32, usize, u32)> = Vec::new();
    for k in 0..insns.len() {
        let Some((d, s1, s0)) = mul(&insns[k]) else {
            continue;
        };
        let pair = [(s0, s1), (s1, s0)];
        if let Some((c, x)) = pair
            .iter()
            .find_map(|&(g, c)| Some((c, lerp_on(k, g).filter(|_| sampled(k, c))?)))
        {
            firsts.push((k, d, c, x));
        } else if let Some((a, j, y)) = pair.iter().find_map(|&(a, h)| {
            let j = last_writer(k, a)?;
            firsts.iter().any(|f| f.0 == j).then_some(())?;
            Some((a, j, lerp_on(k, h)?))
        }) {
            seconds.push((k, d, a, j, y));
        }
    }
    if firsts.len() != 3 || seconds.len() != 3 {
        return None;
    }
    let (x, y) = (firsts[0].3, seconds[0].4);
    if x == y || firsts.iter().any(|f| f.3 != x) || seconds.iter().any(|s| s.4 != y) {
        return None;
    }
    let mut paired: Vec<usize> = seconds.iter().map(|s| s.3).collect();
    paired.sort_unstable();
    paired.dedup();
    if paired.len() != 3 {
        return None;
    }
    // The inline constant 1.0, and the one-word VOP2 `v_mul_legacy_f32`.
    const ONE: u32 = 0xf2;
    let op = |vdst: u32, vsrc1: u32| 0x0e00_0000 | (vdst << 17) | (vsrc1 << 9) | ONE;
    let mut out = [(0, 0); 6];
    for (n, (k, d, src)) in firsts
        .iter()
        .map(|&(k, d, c, _)| (k, d, c))
        .chain(seconds.iter().map(|&(k, d, a, _, _)| (k, d, a)))
        .enumerate()
    {
        out[n] = (insns[k].offset, op(d, src));
    }
    Some(out)
}

/// Whether `i` may write VGPR `r` (by encoding; memory loads counted as
/// writing four registers, so that a doubt never makes a match).
fn writes_vgpr(i: &gfx10::Instruction, r: u32) -> bool {
    let Some(&w) = i.words.first() else {
        return false;
    };
    let w1 = i.words.get(1).copied().unwrap_or(0);
    let span = |base: u32, n: u32| (base..base + n).contains(&r);
    if w >> 31 == 0 {
        // VOP2, VOP1 (0x3f; v_readfirstlane writes an SGPR), VOPC (0x3e: VCC).
        return match w >> 25 {
            0x3e => false,
            0x3f => (w >> 9) & 0xff != 2 && (w >> 17) & 0xff == r,
            _ => (w >> 17) & 0xff == r,
        };
    }
    match w >> 26 {
        0x35 => (w >> 16) & 0x3ff >= 0x100 && w & 0xff == r, // VOP3 (compares write SGPRs)
        0x33 => w & 0xff == r,                               // VOP3P
        0x32 => (w >> 18) & 0xff == r,                       // VINTRP
        0x3c => span((w1 >> 8) & 0xff, ((w >> 8) & 0xf).count_ones().max(1)), // MIMG
        0x38 => span((w1 >> 8) & 0xff, 4),                   // MUBUF / MTBUF
        0x36 | 0x37 => span(w1 >> 24, 4),                    // DS, FLAT / GLOBAL
        _ => false,
    }
}

/// Every word the gradient strip changes in `native`: the composite's or the
/// local-exposure grid's, whichever the program is (all found in the program
/// as it was).
fn gradient_patches(native: &NativeProgram) -> Vec<(usize, u32)> {
    find_postfx_gradient_muls(native)
        .or_else(|| find_grid_gradient_muls(native))
        .map(|found| found.to_vec())
        .unwrap_or_default()
}

/// Whether the stored container is one of the two programs the gradient
/// strip looks for: a PostFX composite (its names carry `Composite`) or the
/// local-exposure bilateral grid (by its program name). A cheap test on the
/// stored bytes, so no other program is decoded twice.
fn named(container: &[u8]) -> bool {
    const GRID: &[u8] = b"ComputeLuminanceBilateralGrid";
    (container.len() <= 16_384 && container.windows(9).any(|w| w == b"Composite"))
        || (container.len() <= 65_536 && container.windows(GRID.len()).any(|w| w == GRID))
}

/// Leaves the screen gradient out of `native` when `strip` is set and the
/// stored `container` is a program a gradient lives in; patches only the
/// exact shape looked for. Called before the program is lowered.
pub(crate) fn apply(native: &mut NativeProgram, container: &[u8], strip: bool) {
    if !strip || !named(container) {
        return;
    }
    for (at, word) in gradient_patches(native) {
        native.code[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDPGM: u32 = 0xbf81_0000;
    const WAIT: u32 = 0xbf8c_0000;

    fn program(stage: HwStage, words: &[u32]) -> NativeProgram {
        NativeProgram {
            stage,
            wave64: true,
            vgprs: 64,
            layout: Vec::new(),
            used: Vec::new(),
            io: Default::default(),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        }
    }

    /// `s_buffer_load_dwordx4` (op 10) or `x16` (op 12) into `s[sdata..]`.
    fn load(op: u32, sdata: u32, offset: u32) -> [u32; 2] {
        [0xf400_0000 | op << 18 | sdata << 6, 0xfa00_0000 | offset]
    }

    /// One-word VOP2 with a VGPR `src0`: `v_mul_legacy_f32` 7, `v_fmac_f32` 43.
    fn vop2(op: u32, vdst: u32, src0: u32, vsrc1: u32) -> u32 {
        op << 25 | vdst << 17 | vsrc1 << 9 | (256 + src0)
    }

    /// The composite's gradient: lerps on v5 into v10..13 and on v4 into
    /// v13..16, the colour v0..3 multiplied by both.
    fn composite() -> NativeProgram {
        let mut words = load(12, 16, 0x290).to_vec();
        words.extend(load(12, 32, 0x2d0));
        words.push(WAIT);
        for c in 0..3 {
            words.push(vop2(43, 10 + c, 20, 5));
            words.push(vop2(43, 13 + c, 21, 4));
        }
        for c in 0..3 {
            words.push(vop2(7, 30 + c, 10 + c, c));
            words.push(vop2(7, 33 + c, 30 + c, 13 + c));
        }
        words.extend([0xbf85_0000, ENDPGM]);
        program(HwStage::Ps, &words)
    }

    /// The grid's copy: the colour sampled into v0..3 (`image_sample`),
    /// lerps on v40 and v41.
    fn grid() -> NativeProgram {
        let mut words = vec![0xf080_0708, 0x0000_0008, WAIT];
        for c in 0..3 {
            words.push(vop2(43, 10 + c, 20, 40));
            words.push(vop2(43, 13 + c, 21, 41));
        }
        for c in 0..3 {
            words.push(vop2(7, 30 + c, 10 + c, c));
            words.push(vop2(7, 33 + c, 30 + c, 13 + c));
        }
        words.push(ENDPGM);
        program(HwStage::Cs, &words)
    }

    fn names(p: &NativeProgram, at: &[(usize, u32)]) -> Vec<&'static str> {
        let insns = gfx10::decode(&p.code).unwrap();
        at.iter()
            .map(|&(a, _)| insns.iter().find(|i| i.offset == a).unwrap().name().unwrap())
            .collect()
    }

    #[test]
    fn the_gradient_multiplies_become_multiplies_by_one() {
        for mut p in [composite(), grid()] {
            let found = gradient_patches(&p);
            assert_eq!(found.len(), 6);
            assert_eq!(names(&p, &found), ["v_mul_legacy_f32"; 6]);
            // src0 is the inline 1.0, vsrc1 what was multiplied.
            assert!(found.iter().all(|&(_, w)| w & 0x1ff == 0xf2));
            let sources: Vec<u32> = found.iter().map(|&(_, w)| (w >> 9) & 0xff).collect();
            assert_eq!(sources, [0, 1, 2, 30, 31, 32]);
            apply(&mut p, b"PS_Composite", true);
            for &(at, w) in &found {
                assert_eq!(p.code[at..at + 4], w.to_le_bytes());
            }
            assert_eq!(names(&p, &found), ["v_mul_legacy_f32"; 6]);
        }
    }

    #[test]
    fn a_gradient_short_of_three_channels_is_left_alone() {
        let mut p = grid();
        // The last multiply becomes `s_nop`.
        let last = p.code.len() - 8;
        p.code[last..last + 4].copy_from_slice(&0xbf80_0000u32.to_le_bytes());
        assert!(gradient_patches(&p).is_empty());
    }

    #[test]
    fn nothing_changes_without_the_switch_or_the_names() {
        for mut p in [composite(), grid()] {
            let original = p.code.clone();
            apply(&mut p, b"PS_Composite", false);
            assert_eq!(p.code, original);
            apply(&mut p, b"PS_Unrelated", true);
            assert_eq!(p.code, original);
        }
        // (the names the strip looks for are what it is asked of)
        assert!(named(b"...PS_Composite_97148495..."));
        assert!(named(b"...CS_ComputeLuminanceBilateralGrid_fd055897..."));
        assert!(!named(b"PS_Unrelated"));
    }

    #[test]
    fn only_its_own_shape_is_patched() {
        // (the composite's matcher finds nothing in the grid and the other
        // way round, and the stage is part of the shape)
        assert!(find_postfx_gradient_muls(&grid()).is_none());
        assert!(find_grid_gradient_muls(&composite()).is_none());
        let mut ps_grid = grid();
        ps_grid.stage = HwStage::Ps;
        let mut cs_composite = composite();
        cs_composite.stage = HwStage::Cs;
        for mut p in [ps_grid, cs_composite] {
            let original = p.code.clone();
            apply(&mut p, b"PS_Composite", true);
            assert_eq!(p.code, original);
        }
    }
}
