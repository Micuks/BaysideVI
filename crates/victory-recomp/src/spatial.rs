//! Clean-room Rust surgical recompilation of hot spatial culling kernels
//! (`game_scarlett_master.exe` 1.0.2.1):
//!
//! - `vic_SpatialRadiusCullAvx2` (`+0x54c03e0`, 71 instructions, #18 in self time
//!   across the entire title binary): SoA 3D radius cull emitting indices and
//!   squared distances for entities with `dist_sq <= r_sq[i]` and `i < count`.
//!
//! - `vic_SpatialSegmentCullAvx2` (`+0x2987e60`): SoA line segment distance cull
//!   emitting indices and squared distances. Ported from ReVictory-RDNA3.
//!
//! Improvements over the title's AVX2 loops:
//! 1. Hoists all 4 SoA base pointers (`xs`, `ys`, `zs`, `r_sq`) out of the
//!    inner loop (the title reloads all 4 pointers from `[r9 + 0x08..0x20]` on
//!    every 8-entity iteration).
//! 2. Uses full 512-bit AVX-512 (`avx512f`) on Zen 5 / AVX-512 hosts to process
//!    16 entities per iteration with native hardware `_mm512_mask_compressstoreu_*`
//!    (zero 8 KiB permutation LUT loads, zero `VPERMPS`, zero stores on culled
//!    chunks).
//! 3. On AVX2+FMA hosts (and for an odd trailing chunk), skips output writes
//!    completely when the 8-lane match mask is zero and scatters only active
//!    lanes via `trailing_zeros()`.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[cfg(windows)]
use super::{FunctionTarget, RecompStatus};

/// Image RVA of `vic_SpatialRadiusCullAvx2` (`0x1454c03e0 - 0x140000000`).
pub const SPATIAL_RADIUS_CULL_RVA: usize = 0x54c_03e0;
/// Image RVA of `vic_SpatialSegmentCullAvx2` (`0x142987e60 - 0x140000000`).
pub const SPATIAL_SEGMENT_CULL_RVA: usize = 0x298_7e60;
/// Image RVA of `CULL_AdvanceSpatialGridIterator` (`0x144eaa760 - 0x140000000`).
pub const ADVANCE_SPATIAL_GRID_ITER_RVA: usize = 0x4ea_a760;

const BITSET_VTABLE_FN_A_RVA: usize = 0x5ea_fc40;
const BITSET_VTABLE_FN_B_RVA: usize = 0x23c_73d0;

static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);

/// Verified 24-byte prologue of `vic_SpatialRadiusCullAvx2` (`0x1454c03e0..0x1454c03f8`).
#[cfg(windows)]
pub(crate) const SPATIAL_RADIUS_CULL_PROLOGUE: &[u8] = &[
    0x56, 0x57, 0x48, 0x83, 0xec, 0x48, 0xc5, 0x78, 0x29, 0x4c, 0x24, 0x30,
    0xc5, 0x78, 0x29, 0x44, 0x24, 0x20, 0xc5, 0xf8, 0x29, 0x7c, 0x24, 0x10,
];

/// Verified 24-byte prologue of `vic_SpatialSegmentCullAvx2` (`0x142987e60..0x142987e78`).
#[cfg(windows)]
pub(crate) const SPATIAL_SEGMENT_CULL_PROLOGUE: &[u8] = &[
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xc0, 0x00, 0x00, 0x00, 0xc5, 0x78,
    0x29, 0xbc, 0x24, 0xb0, 0x00, 0x00, 0x00, 0xc5,
];

#[cfg(windows)]
pub(crate) const ADVANCE_SPATIAL_GRID_ITER_PROLOGUE: &[u8] = &[
    0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xc8,
    0x48, 0x8d, 0x35, 0xcd,
];

/// Title SoA spatial grid descriptor passed in `r9`.
#[repr(C)]
pub struct SpatialGrid {
    pub count: i32,
    pub _pad: u32,
    pub xs: *const f32,
    pub ys: *const f32,
    pub zs: *const f32,
    pub r_sq: *const f32,
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)]
unsafe fn spatial_radius_cull_avx512(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    mut out_pos: u32,
    grid: &SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    center: [f32; 3],
) -> u32 {
    use std::arch::x86_64::{
        _CMP_LE_OQ, _mm512_add_epi32, _mm512_cmp_ps_mask, _mm512_cmpgt_epi32_mask,
        _mm512_fmadd_ps, _mm512_loadu_ps, _mm512_mask_compressstoreu_epi32,
        _mm512_mask_compressstoreu_ps, _mm512_mul_ps, _mm512_set_epi32, _mm512_set1_epi32,
        _mm512_set1_ps, _mm512_sub_ps,
    };

    let xs = grid.xs;
    let ys = grid.ys;
    let zs = grid.zs;
    let r_sq_ptr = grid.r_sq;
    let count = grid.count;

    let cx = _mm512_set1_ps(center[0]);
    let cy = _mm512_set1_ps(center[1]);
    let cz = _mm512_set1_ps(center[2]);
    let v_count = _mm512_set1_epi32(count);
    let step16 = _mm512_set1_epi32(16);

    let mut chunk = start_chunk;
    let mut elem_off = (start_chunk as usize) << 3;
    let mut v_idx = _mm512_add_epi32(
        _mm512_set1_epi32((start_chunk.wrapping_mul(8)) as i32),
        _mm512_set_epi32(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0),
    );

    // Process 2 chunks (16 entities) per iteration.
    while end_chunk.wrapping_sub(chunk) >= 2 {
        // SAFETY: Two padded chunks remain in each input array. The loads allow unaligned addresses.
        let (vx, vy, vz, vr) = unsafe {
            (
                _mm512_loadu_ps(xs.add(elem_off)),
                _mm512_loadu_ps(ys.add(elem_off)),
                _mm512_loadu_ps(zs.add(elem_off)),
                _mm512_loadu_ps(r_sq_ptr.add(elem_off)),
            )
        };

        let dx = _mm512_sub_ps(vx, cx);
        let dy = _mm512_sub_ps(vy, cy);
        let dz = _mm512_sub_ps(vz, cz);

        let d2 = _mm512_fmadd_ps(dz, dz, _mm512_fmadd_ps(dy, dy, _mm512_mul_ps(dx, dx)));

        let m_rad = _mm512_cmp_ps_mask::<_CMP_LE_OQ>(d2, vr);
        let m_cnt = _mm512_cmpgt_epi32_mask(v_count, v_idx);
        let mask = m_rad & m_cnt;

        if mask != 0 {
            // SAFETY: Both output arrays have room for the selected elements.
            unsafe {
                _mm512_mask_compressstoreu_epi32(
                    out_indices.add(out_pos as usize).cast(),
                    mask,
                    v_idx,
                );
                _mm512_mask_compressstoreu_ps(out_dist_sq.add(out_pos as usize), mask, d2);
            }
            out_pos = out_pos.wrapping_add(mask.count_ones());
        }

        chunk += 2;
        elem_off += 16;
        v_idx = _mm512_add_epi32(v_idx, step16);
    }

    if chunk < end_chunk {
        // Handle the single odd trailing 8-entity chunk with AVX2+FMA.
        // SAFETY: The final chunk and its outputs are in bounds on the AVX-512
        // hosts supported by this path, which also provide AVX2 and FMA.
        out_pos = unsafe {
            spatial_radius_cull_avx2(out_indices, out_dist_sq, out_pos, grid, chunk, end_chunk, center)
        };
    }

    out_pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn spatial_radius_cull_avx2(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    mut out_pos: u32,
    grid: &SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    center: [f32; 3],
) -> u32 {
    use std::arch::x86_64::{
        _CMP_LE_OQ, _mm256_add_epi32, _mm256_and_ps, _mm256_castsi256_ps, _mm256_cmp_ps,
        _mm256_cmpgt_epi32, _mm256_fmadd_ps, _mm256_loadu_ps, _mm256_movemask_ps, _mm256_mul_ps,
        _mm256_set_epi32, _mm256_set1_epi32, _mm256_set1_ps, _mm256_storeu_ps, _mm256_sub_ps,
    };

    let xs = grid.xs;
    let ys = grid.ys;
    let zs = grid.zs;
    let r_sq_ptr = grid.r_sq;

    let cx = _mm256_set1_ps(center[0]);
    let cy = _mm256_set1_ps(center[1]);
    let cz = _mm256_set1_ps(center[2]);
    let v_count = _mm256_set1_epi32(grid.count);
    let step8 = _mm256_set1_epi32(8);

    let mut elem_off = (start_chunk as usize) << 3;
    let mut v_idx = _mm256_add_epi32(
        _mm256_set1_epi32((start_chunk.wrapping_mul(8)) as i32),
        _mm256_set_epi32(7, 6, 5, 4, 3, 2, 1, 0),
    );

    let mut rem = end_chunk - start_chunk;
    while rem != 0 {
        // SAFETY: One padded chunk remains in each input array.
        let (vx, vy, vz, vr) = unsafe {
            (
                _mm256_loadu_ps(xs.add(elem_off)),
                _mm256_loadu_ps(ys.add(elem_off)),
                _mm256_loadu_ps(zs.add(elem_off)),
                _mm256_loadu_ps(r_sq_ptr.add(elem_off)),
            )
        };

        let dx = _mm256_sub_ps(vx, cx);
        let dy = _mm256_sub_ps(vy, cy);
        let dz = _mm256_sub_ps(vz, cz);

        let d2 = _mm256_fmadd_ps(dz, dz, _mm256_fmadd_ps(dy, dy, _mm256_mul_ps(dx, dx)));

        let m_rad = _mm256_cmp_ps::<_CMP_LE_OQ>(d2, vr);
        let m_cnt = _mm256_castsi256_ps(_mm256_cmpgt_epi32(v_count, v_idx));
        let mut mask = _mm256_movemask_ps(_mm256_and_ps(m_cnt, m_rad)) as u32;

        if mask != 0 {
            let mut d2_arr = [0.0f32; 8];
            // SAFETY: The stack array holds all eight floats.
            unsafe { _mm256_storeu_ps(d2_arr.as_mut_ptr(), d2) };
            let base_idx = elem_off as u32;
            while mask != 0 {
                let lane = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                // SAFETY: The mask gives a lane below eight and the outputs have room.
                unsafe {
                    *out_indices.add(out_pos as usize) = base_idx.wrapping_add(lane as u32);
                    *out_dist_sq.add(out_pos as usize) = *d2_arr.get_unchecked(lane);
                }
                out_pos = out_pos.wrapping_add(1);
            }
        }

        elem_off += 8;
        v_idx = _mm256_add_epi32(v_idx, step8);
        rem -= 1;
    }

    out_pos
}

unsafe fn spatial_radius_cull_scalar(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    mut out_pos: u32,
    grid: &SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    center: [f32; 3],
) -> u32 {
    let start = (start_chunk as usize) << 3;
    let end = (end_chunk as usize) << 3;
    for idx in start..end {
        if grid.count <= idx as i32 {
            continue;
        }
        // SAFETY: This index is in the grid arrays and the outputs have room.
        unsafe {
            let dx = *grid.xs.add(idx) - center[0];
            let dy = *grid.ys.add(idx) - center[1];
            let dz = *grid.zs.add(idx) - center[2];
            let d2 = dz.mul_add(dz, dy.mul_add(dy, dx * dx));
            if d2 <= *grid.r_sq.add(idx) {
                *out_indices.add(out_pos as usize) = idx as u32;
                *out_dist_sq.add(out_pos as usize) = d2;
                out_pos = out_pos.wrapping_add(1);
            }
        }
    }
    out_pos
}

/// Replacement for `vic_SpatialRadiusCullAvx2` (`+0x54c03e0`).
pub extern "win64" fn recomp_spatial_radius_cull(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    dst_base_idx: u32,
    grid: *const SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    center: *const [f32; 3],
) -> u32 {
    if start_chunk >= end_chunk {
        return dst_base_idx;
    }
    // SAFETY: ABI and pointer validity match `vic_SpatialRadiusCullAvx2` (`+0x54c03e0`).
    unsafe {
        let g = &*grid;
        let c = *center;
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx512f") {
                return spatial_radius_cull_avx512(
                    out_indices,
                    out_dist_sq,
                    dst_base_idx,
                    g,
                    start_chunk,
                    end_chunk,
                    c,
                );
            }
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                return spatial_radius_cull_avx2(
                    out_indices,
                    out_dist_sq,
                    dst_base_idx,
                    g,
                    start_chunk,
                    end_chunk,
                    c,
                );
            }
        }
        spatial_radius_cull_scalar(out_indices, out_dist_sq, dst_base_idx, g, start_chunk, end_chunk, c)
    }
}

struct SegmentParams {
    start: [f32; 3],
    delta: [f32; 3],
    scaled_delta: [f32; 3],
}

fn segment_params(seg_start: [f32; 3], seg_end: [f32; 3]) -> SegmentParams {
    let delta = [
        seg_end[0] - seg_start[0],
        seg_end[1] - seg_start[1],
        seg_end[2] - seg_start[2],
    ];
    let [dx, dy, dz] = delta;
    let len_sq = dz.mul_add(dz, dy.mul_add(dy, dx * dx));
    // Match the title's vrcpps estimate and one Newton-Raphson step.
    // For a zero-length segment the projection clamp maps NaN to zero.
    #[cfg(target_arch = "x86_64")]
    let inv_len_sq = {
        use std::arch::x86_64::{_mm_cvtss_f32, _mm_rcp_ss, _mm_set_ss};
        // SAFETY: SSE is part of the x86-64 baseline.
        let rcp = unsafe { _mm_cvtss_f32(_mm_rcp_ss(_mm_set_ss(len_sq))) };
        rcp * (2.0 - len_sq * rcp)
    };
    #[cfg(not(target_arch = "x86_64"))]
    let inv_len_sq = 1.0 / len_sq;
    SegmentParams {
        start: seg_start,
        delta,
        scaled_delta: delta.map(|d| d * inv_len_sq),
    }
}

fn segment_chunk_limit(count: i32) -> u32 {
    (count.max(0) as u32).div_ceil(8)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)]
unsafe fn spatial_segment_cull_avx512(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    mut out_pos: u32,
    grid: &SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    segment: &SegmentParams,
) -> u32 {
    use std::arch::x86_64::{
        _CMP_LE_OQ, _mm512_add_epi32, _mm512_cmp_ps_mask, _mm512_cmpgt_epi32_mask, _mm512_fmadd_ps,
        _mm512_fnmadd_ps, _mm512_loadu_ps, _mm512_mask_compressstoreu_epi32,
        _mm512_mask_compressstoreu_ps, _mm512_max_ps, _mm512_min_ps, _mm512_mul_ps,
        _mm512_set_epi32, _mm512_set1_epi32, _mm512_set1_ps, _mm512_sub_ps,
    };

    let xs = grid.xs;
    let ys = grid.ys;
    let zs = grid.zs;
    let r_sq_ptr = grid.r_sq;

    let ax = _mm512_set1_ps(segment.start[0]);
    let ay = _mm512_set1_ps(segment.start[1]);
    let az = _mm512_set1_ps(segment.start[2]);
    let dx = _mm512_set1_ps(segment.delta[0]);
    let dy = _mm512_set1_ps(segment.delta[1]);
    let dz = _mm512_set1_ps(segment.delta[2]);
    let idx_v = _mm512_set1_ps(segment.scaled_delta[0]);
    let idy_v = _mm512_set1_ps(segment.scaled_delta[1]);
    let idz_v = _mm512_set1_ps(segment.scaled_delta[2]);
    let v_zero = _mm512_set1_ps(0.0);
    let v_one = _mm512_set1_ps(1.0);
    let v_count = _mm512_set1_epi32(grid.count);
    let lanes = _mm512_set_epi32(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0);

    let mut chunk = start_chunk;
    let mut elem_off = (start_chunk as usize) << 3;

    while end_chunk - chunk >= 2 {
        // The clamped range keeps every padded lane index within i32::MAX.
        let v_idx = _mm512_add_epi32(_mm512_set1_epi32(elem_off as i32), lanes);
        // SAFETY: The input arrays cover all 16 padded elements of this iteration.
        let (vx, vy, vz, vr) = unsafe {
            (
                _mm512_loadu_ps(xs.add(elem_off)),
                _mm512_loadu_ps(ys.add(elem_off)),
                _mm512_loadu_ps(zs.add(elem_off)),
                _mm512_loadu_ps(r_sq_ptr.add(elem_off)),
            )
        };

        let px = _mm512_sub_ps(vx, ax);
        let py = _mm512_sub_ps(vy, ay);
        let pz = _mm512_sub_ps(vz, az);

        let proj = _mm512_fmadd_ps(
            pz,
            idz_v,
            _mm512_fmadd_ps(py, idy_v, _mm512_mul_ps(px, idx_v)),
        );
        let t = _mm512_min_ps(_mm512_max_ps(proj, v_zero), v_one);

        // Closest-point error: `ex = (vx - ax) - t * dx = fnmadd(t, dx, px)`
        let ex = _mm512_fnmadd_ps(t, dx, px);
        let ey = _mm512_fnmadd_ps(t, dy, py);
        let ez = _mm512_fnmadd_ps(t, dz, pz);

        let d2 = _mm512_fmadd_ps(ez, ez, _mm512_fmadd_ps(ex, ex, _mm512_mul_ps(ey, ey)));

        let m_rad = _mm512_cmp_ps_mask::<_CMP_LE_OQ>(d2, vr);
        let m_cnt = _mm512_cmpgt_epi32_mask(v_count, v_idx);
        let mask = m_rad & m_cnt;

        if mask != 0 {
            // SAFETY: The output arrays have room for every selected element.
            unsafe {
                _mm512_mask_compressstoreu_epi32(
                    out_indices.add(out_pos as usize).cast(),
                    mask,
                    v_idx,
                );
                _mm512_mask_compressstoreu_ps(out_dist_sq.add(out_pos as usize), mask, d2);
            }
            out_pos = out_pos.wrapping_add(mask.count_ones());
        }

        chunk += 2;
        elem_off += 16;
    }

    if chunk < end_chunk {
        // SAFETY: Dispatch verified AVX2 and FMA. The remaining chunk is within the arrays.
        out_pos = unsafe {
            spatial_segment_cull_avx2(
                out_indices,
                out_dist_sq,
                out_pos,
                grid,
                chunk,
                end_chunk,
                segment,
            )
        };
    }

    out_pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn spatial_segment_cull_avx2(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    mut out_pos: u32,
    grid: &SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    segment: &SegmentParams,
) -> u32 {
    use std::arch::x86_64::{
        _CMP_LE_OQ, _mm256_add_epi32, _mm256_and_ps, _mm256_castsi256_ps, _mm256_cmp_ps,
        _mm256_cmpgt_epi32, _mm256_fmadd_ps, _mm256_fnmadd_ps, _mm256_loadu_ps, _mm256_max_ps,
        _mm256_min_ps, _mm256_movemask_ps, _mm256_mul_ps, _mm256_set_epi32, _mm256_set1_epi32,
        _mm256_set1_ps, _mm256_storeu_ps, _mm256_sub_ps,
    };

    let xs = grid.xs;
    let ys = grid.ys;
    let zs = grid.zs;
    let r_sq_ptr = grid.r_sq;

    let ax = _mm256_set1_ps(segment.start[0]);
    let ay = _mm256_set1_ps(segment.start[1]);
    let az = _mm256_set1_ps(segment.start[2]);
    let dx = _mm256_set1_ps(segment.delta[0]);
    let dy = _mm256_set1_ps(segment.delta[1]);
    let dz = _mm256_set1_ps(segment.delta[2]);
    let idx_v = _mm256_set1_ps(segment.scaled_delta[0]);
    let idy_v = _mm256_set1_ps(segment.scaled_delta[1]);
    let idz_v = _mm256_set1_ps(segment.scaled_delta[2]);
    let v_zero = _mm256_set1_ps(0.0);
    let v_one = _mm256_set1_ps(1.0);
    let v_count = _mm256_set1_epi32(grid.count);
    let lanes = _mm256_set_epi32(7, 6, 5, 4, 3, 2, 1, 0);

    let mut elem_off = (start_chunk as usize) << 3;

    let mut rem = end_chunk - start_chunk;
    while rem != 0 {
        let v_idx = _mm256_add_epi32(_mm256_set1_epi32(elem_off as i32), lanes);
        // SAFETY: The input arrays cover all 8 padded elements of this iteration.
        let (vx, vy, vz, vr) = unsafe {
            (
                _mm256_loadu_ps(xs.add(elem_off)),
                _mm256_loadu_ps(ys.add(elem_off)),
                _mm256_loadu_ps(zs.add(elem_off)),
                _mm256_loadu_ps(r_sq_ptr.add(elem_off)),
            )
        };

        let px = _mm256_sub_ps(vx, ax);
        let py = _mm256_sub_ps(vy, ay);
        let pz = _mm256_sub_ps(vz, az);

        let proj = _mm256_fmadd_ps(
            pz,
            idz_v,
            _mm256_fmadd_ps(py, idy_v, _mm256_mul_ps(px, idx_v)),
        );
        let t = _mm256_min_ps(_mm256_max_ps(proj, v_zero), v_one);

        let ex = _mm256_fnmadd_ps(t, dx, px);
        let ey = _mm256_fnmadd_ps(t, dy, py);
        let ez = _mm256_fnmadd_ps(t, dz, pz);

        let d2 = _mm256_fmadd_ps(ez, ez, _mm256_fmadd_ps(ex, ex, _mm256_mul_ps(ey, ey)));

        let m_rad = _mm256_cmp_ps::<_CMP_LE_OQ>(d2, vr);
        let m_cnt = _mm256_castsi256_ps(_mm256_cmpgt_epi32(v_count, v_idx));
        let mut mask = _mm256_movemask_ps(_mm256_and_ps(m_cnt, m_rad)) as u32;

        if mask != 0 {
            let mut d2_arr = [0.0f32; 8];
            // SAFETY: The stack array holds all eight floats.
            unsafe { _mm256_storeu_ps(d2_arr.as_mut_ptr(), d2) };
            let base_idx = elem_off as u32;
            while mask != 0 {
                let lane = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                // SAFETY: Both outputs have capacity, and the mask gives a lane below eight.
                unsafe {
                    *out_indices.add(out_pos as usize) = base_idx + lane as u32;
                    *out_dist_sq.add(out_pos as usize) = d2_arr[lane];
                }
                out_pos = out_pos.wrapping_add(1);
            }
        }

        elem_off += 8;
        rem -= 1;
    }

    out_pos
}

unsafe fn spatial_segment_cull_scalar(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    mut out_pos: u32,
    grid: &SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    segment: &SegmentParams,
) -> u32 {
    let SegmentParams {
        start: [ax, ay, az],
        delta: [dx, dy, dz],
        scaled_delta: [ix, iy, iz],
    } = *segment;
    let start = (start_chunk as usize) << 3;
    let end = ((end_chunk as usize) << 3).min(grid.count as usize);
    for idx in start..end {
        // SAFETY: This index is inside the grid arrays and both output arrays have capacity.
        unsafe {
            let px = *grid.xs.add(idx) - ax;
            let py = *grid.ys.add(idx) - ay;
            let pz = *grid.zs.add(idx) - az;
            let proj = pz.mul_add(iz, py.mul_add(iy, px * ix));
            let t = if proj > 0.0 { proj } else { 0.0 };
            let t = if t < 1.0 { t } else { 1.0 };
            let ex = (-t).mul_add(dx, px);
            let ey = (-t).mul_add(dy, py);
            let ez = (-t).mul_add(dz, pz);
            let d2 = ez.mul_add(ez, ex.mul_add(ex, ey * ey));
            if d2 <= *grid.r_sq.add(idx) {
                *out_indices.add(out_pos as usize) = idx as u32;
                *out_dist_sq.add(out_pos as usize) = d2;
                out_pos = out_pos.wrapping_add(1);
            }
        }
    }
    out_pos
}

/// Replacement for `vic_SpatialSegmentCullAvx2` (`+0x2987e60`).
///
/// Returns the next output index for a nonempty clamped range, or zero for an empty range.
///
/// # Safety
///
/// If `start_chunk < end_chunk`, `grid` must be valid to read. If the range remains
/// nonempty after clamping to the grid, both endpoints must be readable and the grid
/// arrays must cover all eight elements of every remaining chunk, including padding
/// after `grid.count`. Both output arrays must be writable from `dst_base_idx` for every
/// element that could pass the cull, without overlapping the inputs, each other, or
/// wrapping the index.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "win64" fn recomp_spatial_segment_cull(
    out_indices: *mut u32,
    out_dist_sq: *mut f32,
    dst_base_idx: u32,
    grid: *const SpatialGrid,
    start_chunk: u32,
    end_chunk: u32,
    seg_start: *const [f32; 3],
    seg_end: *const [f32; 3],
) -> u32 {
    if start_chunk >= end_chunk {
        return 0;
    }
    // SAFETY: The grid is readable for a nonempty requested range.
    let g = unsafe { &*grid };
    let end_chunk = end_chunk.min(segment_chunk_limit(g.count));
    if start_chunk >= end_chunk {
        return 0;
    }
    // SAFETY: The caller supplies readable endpoints and arrays for the clamped range,
    // and writable output arrays.
    unsafe {
        let segment = segment_params(*seg_start, *seg_end);
        #[cfg(target_arch = "x86_64")]
        {
            let avx2_fma = std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma");
            if avx2_fma && std::arch::is_x86_feature_detected!("avx512f") {
                return spatial_segment_cull_avx512(
                    out_indices,
                    out_dist_sq,
                    dst_base_idx,
                    g,
                    start_chunk,
                    end_chunk,
                    &segment,
                );
            }
            if avx2_fma {
                return spatial_segment_cull_avx2(
                    out_indices,
                    out_dist_sq,
                    dst_base_idx,
                    g,
                    start_chunk,
                    end_chunk,
                    &segment,
                );
            }
        }
        spatial_segment_cull_scalar(
            out_indices,
            out_dist_sq,
            dst_base_idx,
            g,
            start_chunk,
            end_chunk,
            &segment,
        )
    }
}

type SpatialGridCheckFn = unsafe extern "win64" fn(*const u8, u32) -> u8;

/// Fast 64-bit `trailing_zeros()` bitset scan used by `CULL_AdvanceSpatialGridIterator`
/// for the inline occupancy bitset path (`vtable[+0xf0]` is `0x145eafc40` or `0x1423c73d0`).
#[inline]
unsafe fn advance_bitset_scan(bitset: *const u8, mut idx: u32, limit: u32) -> Option<u32> {
    while idx < limit {
        let masked = idx & 0x3f_ffff;
        if masked == 0x3f_ffff {
            idx = idx.wrapping_add(1);
            continue;
        }
        // Scan up to the end of this 4M-element chunk or `limit`, whichever comes first.
        let chunk_rem = 0x3f_ffff - masked;
        let run_end = idx.saturating_add(chunk_rem).min(limit);
        let max_masked_exclusive = (run_end - idx) + masked;
        let last_valid_byte = ((max_masked_exclusive - 1) >> 3) as usize;

        let mut cur_bit = masked as usize;
        let end_bit = max_masked_exclusive as usize;
        while cur_bit < end_bit {
            let byte_idx = cur_bit >> 3;
            let bit_in_byte = cur_bit & 7;
            // Read 8 bytes via `u64` whenever 8 full bytes lie within `[0..=last_valid_byte]`.
            if byte_idx + 7 <= last_valid_byte {
                // SAFETY: `byte_idx + 7 <= last_valid_byte` guarantees all 8 bytes are in bounds.
                let word = unsafe { (bitset.add(byte_idx) as *const u64).read_unaligned() } >> bit_in_byte;
                if word != 0 {
                    let found_bit = cur_bit + word.trailing_zeros() as usize;
                    if found_bit < end_bit {
                        return Some(idx + (found_bit as u32 - masked));
                    }
                    return None;
                }
                cur_bit += 64 - bit_in_byte;
            } else {
                // SAFETY: `byte_idx <= last_valid_byte`.
                let b = unsafe { bitset.add(byte_idx).read() } >> bit_in_byte;
                if b != 0 {
                    let found_bit = cur_bit + b.trailing_zeros() as usize;
                    if found_bit < end_bit {
                        return Some(idx + (found_bit as u32 - masked));
                    }
                    return None;
                }
                cur_bit += 8 - bit_in_byte;
            }
        }
        idx = run_end;
    }
    None
}

/// Replacement for `CULL_AdvanceSpatialGridIterator` (`+0x4eaa760`, 68 xrefs):
/// replaces bit-by-bit occupancy scanning with 64-bit `TZCNT` word scanning.
pub extern "win64" fn recomp_advance_spatial_grid_iter(iter: *mut u8) {
    let base = IMAGE_BASE.load(Relaxed);
    let fast_a = base + BITSET_VTABLE_FN_A_RVA;
    let fast_b = base + BITSET_VTABLE_FN_B_RVA;
    // SAFETY: verified instruction-by-instruction against `+0x4eaa760`.
    unsafe {
        let grid = (iter as *const *const u8).read();
        let limit = (grid.add(0x10) as *const u32).read();
        let next_idx = (iter.add(0x08) as *const u32).read().wrapping_add(1);
        if next_idx >= limit {
            (iter as *mut u64).write(0);
            (iter.add(0x08) as *mut u64).write(0xffff_ffffu64);
            return;
        }
        let vtable = (grid as *const *const usize).read();
        let check_fn_addr = vtable.add(0xf0 / 8).read();
        if check_fn_addr == fast_a || check_fn_addr == fast_b {
            let bitset = (grid.add(0x60) as *const *const u8).read();
            if let Some(found) = advance_bitset_scan(bitset, next_idx, limit) {
                (iter.add(0x08) as *mut u32).write(found);
            } else {
                (iter as *mut u64).write(0);
                (iter.add(0x08) as *mut u64).write(0xffff_ffffu64);
            }
            return;
        }

        let check_fn: SpatialGridCheckFn = std::mem::transmute(check_fn_addr);
        let mut idx = next_idx;
        loop {
            (iter.add(0x08) as *mut u32).write(idx);
            let cur_grid = (iter as *const *const u8).read();
            let cur_limit = (cur_grid.add(0x10) as *const u32).read();
            if idx >= cur_limit {
                (iter as *mut u64).write(0);
                (iter.add(0x08) as *mut u64).write(0xffff_ffffu64);
                return;
            }
            let handle = (((cur_grid.add(0x0c) as *const u32).read() & 0x3f) << 22) | (idx & 0x3f_ffff);
            if check_fn(cur_grid, handle) != 0 {
                return;
            }
            idx = (iter.add(0x08) as *const u32).read().wrapping_add(1);
        }
    }
}

#[cfg(windows)]
pub(crate) unsafe fn apply(base: usize, size: usize, pool: &mut super::DetourPool) -> usize {
    IMAGE_BASE.store(base, Relaxed);
    let targets = [
        FunctionTarget {
            name: "vic_SpatialRadiusCullAvx2",
            offset: SPATIAL_RADIUS_CULL_RVA,
            prologue: SPATIAL_RADIUS_CULL_PROLOGUE,
            replacement: recomp_spatial_radius_cull as *const () as usize,
        },
        FunctionTarget {
            name: "vic_SpatialSegmentCullAvx2",
            offset: SPATIAL_SEGMENT_CULL_RVA,
            prologue: SPATIAL_SEGMENT_CULL_PROLOGUE,
            replacement: recomp_spatial_segment_cull as *const () as usize,
        },
        FunctionTarget {
            name: "CULL_AdvanceSpatialGridIterator",
            offset: ADVANCE_SPATIAL_GRID_ITER_RVA,
            prologue: ADVANCE_SPATIAL_GRID_ITER_PROLOGUE,
            replacement: recomp_advance_spatial_grid_iter as *const () as usize,
        },
    ];
    let mut replaced = 0usize;
    for target in &targets {
        // SAFETY: delegated to caller.
        match unsafe { super::install_detour(base, size, pool, target) } {
            RecompStatus::Done => {
                replaced += 1;
                tracing::info!(
                    func = target.name,
                    offset = format_args!("{:#x}", target.offset),
                    "surgical recomp [spatial]: replaced"
                );
            }
            RecompStatus::Differs => {
                tracing::warn!(
                    func = target.name,
                    offset = format_args!("{:#x}", target.offset),
                    "surgical recomp [spatial]: prologue differs, skipped"
                );
            }
            RecompStatus::Failed(why) => {
                tracing::warn!(
                    func = target.name,
                    offset = format_args!("{:#x}", target.offset),
                    why,
                    "surgical recomp [spatial]: install failed"
                );
            }
        }
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_cull_matches_scalar_across_edge_cases() {
        // 40 entities (5 chunks: tests even 16-wide AVX-512 pairs + odd 8-wide tail)
        let n_chunks = 5u32;
        let cap = (n_chunks * 8) as usize;
        let mut xs = vec![0.0f32; cap];
        let mut ys = vec![0.0f32; cap];
        let mut zs = vec![0.0f32; cap];
        let mut r_sq = vec![0.0f32; cap];

        for i in 0..cap {
            xs[i] = (i as f32) * 1.5 - 20.0;
            ys[i] = ((i % 7) as f32) * 2.0 - 6.0;
            zs[i] = ((i % 5) as f32) * 3.0 - 6.0;
            r_sq[i] = if i % 4 == 0 {
                500.0
            } else if i % 9 == 0 {
                f32::NAN
            } else {
                120.0
            };
        }
        // Make entity 13 sit exactly on the radius boundary (d2 == r_sq).
        let center = [1.0f32, -2.0, 3.0];
        xs[13] = 4.0;
        ys[13] = 2.0;
        zs[13] = 3.0;
        r_sq[13] = 25.0; // (3)^2 + (4)^2 + 0^2 == 25.0

        // Test partial `count` cutting into the last chunk (count = 37 < 40).
        let grid = SpatialGrid {
            count: 37,
            _pad: 0,
            xs: xs.as_ptr(),
            ys: ys.as_ptr(),
            zs: zs.as_ptr(),
            r_sq: r_sq.as_ptr(),
        };

        for (start_chunk, end_chunk, base_dst) in [
            (0, 5, 0),
            (1, 5, 3),
            (0, 1, 0),
            (2, 2, 7),
            (4, 2, 7),
            (0, 4, 2),
        ] {
            let mut ref_idx = vec![0xdead_beefu32; cap + 16];
            let mut ref_d2 = vec![-1.0f32; cap + 16];
            let ref_end = if start_chunk >= end_chunk {
                base_dst
            } else {
                // SAFETY: The test arrays cover all requested input and output elements.
                unsafe {
                    spatial_radius_cull_scalar(
                        ref_idx.as_mut_ptr(),
                        ref_d2.as_mut_ptr(),
                        base_dst,
                        &grid,
                        start_chunk,
                        end_chunk,
                        center,
                    )
                }
            };

            let mut got_idx = vec![0xdead_beefu32; cap + 16];
            let mut got_d2 = vec![-1.0f32; cap + 16];
            let got_end = recomp_spatial_radius_cull(
                got_idx.as_mut_ptr(),
                got_d2.as_mut_ptr(),
                base_dst,
                &grid,
                start_chunk,
                end_chunk,
                &center,
            );
            assert_eq!(got_end, ref_end, "count mismatch for {start_chunk}..{end_chunk}");
            assert_eq!(
                &got_idx[..got_end as usize],
                &ref_idx[..ref_end as usize],
                "indices mismatch for {start_chunk}..{end_chunk}"
            );
            for k in (base_dst as usize)..(got_end as usize) {
                assert_eq!(
                    got_d2[k].to_bits(),
                    ref_d2[k].to_bits(),
                    "dist_sq bit mismatch at {k} for {start_chunk}..{end_chunk}"
                );
            }
            // Verify zero out-of-bounds writes past `got_end`!
            assert_eq!(got_idx[got_end as usize], 0xdead_beef);

            // Also explicitly test AVX2 path on x86_64 if supported.
            #[cfg(target_arch = "x86_64")]
            if start_chunk < end_chunk
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                let mut avx2_idx = vec![0xdead_beefu32; cap + 16];
                let mut avx2_d2 = vec![-1.0f32; cap + 16];
                // SAFETY: Feature checks and the test arrays cover the AVX2 call.
                let avx2_end = unsafe {
                    spatial_radius_cull_avx2(
                        avx2_idx.as_mut_ptr(),
                        avx2_d2.as_mut_ptr(),
                        base_dst,
                        &grid,
                        start_chunk,
                        end_chunk,
                        center,
                    )
                };
                assert_eq!(avx2_end, ref_end);
                assert_eq!(&avx2_idx[..avx2_end as usize], &ref_idx[..ref_end as usize]);
                for k in (base_dst as usize)..(avx2_end as usize) {
                    assert_eq!(avx2_d2[k].to_bits(), ref_d2[k].to_bits());
                }
            }
        }
    }

    #[test]
    fn advance_bitset_scan_matches_bit_by_bit_across_word_and_tail_boundaries() {
        let mut bits = [0u8; 32]; // 256 bits
        let set_positions = [0u32, 1, 7, 8, 63, 64, 65, 130, 199, 250, 255];
        for &p in &set_positions {
            bits[(p >> 3) as usize] |= 1u8 << (p & 7);
        }
        let mut got = Vec::new();
        let mut cur = 0u32;
        // SAFETY: The test bitset has storage for all 256 bits.
        while let Some(next) = unsafe { advance_bitset_scan(bits.as_ptr(), cur, 256) } {
            got.push(next);
            cur = next + 1;
        }
        assert_eq!(got, set_positions);

        // Truncated limit excludes bits >= limit.
        // SAFETY: Both scan ranges are within the test bitset.
        let (last, past_last) = unsafe {
            (
                advance_bitset_scan(bits.as_ptr(), 131, 200),
                advance_bitset_scan(bits.as_ptr(), 200, 250),
            )
        };
        assert_eq!(last, Some(199));
        assert_eq!(past_last, None);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn spatial_segment_cull_matches_title_reciprocal_at_radius_boundary() {
        use std::arch::x86_64::{_mm_cvtss_f32, _mm_rcp_ps, _mm_set1_ps};

        // A = 0, B = 2, P = 0.75 gives len_sq = 4. Use the packed estimate
        // to derive the title's boundary independently of segment_params.
        // SAFETY: SSE is part of the x86-64 baseline.
        let rcp = unsafe { _mm_cvtss_f32(_mm_rcp_ps(_mm_set1_ps(4.0))) };
        let inv = rcp * (2.0 - 4.0 * rcp);
        let error = 0.75 - (0.75 * (2.0 * inv)) * 2.0;
        let boundary = error * error;

        let mut xs = [0.75; 24];
        xs[3] = f32::NAN;
        let yz = [0.0; 24];
        let mut radii = [-1.0; 24];
        radii[0] = f32::from_bits(0x2700_0000); // 2^-49
        radii[1] = boundary;
        radii[2] = boundary.next_up();
        radii[3] = f32::INFINITY;
        radii[4] = f32::NAN;
        radii[5] = boundary.next_down();
        radii[23] = boundary;
        let grid = SpatialGrid {
            count: 24,
            _pad: 0,
            xs: xs.as_ptr(),
            ys: yz.as_ptr(),
            zs: yz.as_ptr(),
            r_sq: radii.as_ptr(),
        };

        let mut expected_indices = vec![1, 2, 23];
        if boundary <= radii[0] {
            expected_indices.insert(0, 0);
        }
        assert_segment_cull(
            &grid,
            [0.0; 3],
            [2.0, 0.0, 0.0],
            3,
            &expected_indices,
            boundary,
        );
    }

    #[test]
    fn spatial_segment_cull_degenerate_segment_uses_distance_to_start() {
        let xs = [3.0, 3.0, f32::NAN, 3.0, 0.0, 0.0, 0.0, 0.0];
        let yz = [2.0; 8];
        let radii = [
            1.0,
            1.0f32.next_down(),
            f32::INFINITY,
            f32::NAN,
            0.0,
            0.0,
            0.0,
            0.0,
        ];
        let grid = SpatialGrid {
            count: 4,
            _pad: 0,
            xs: xs.as_ptr(),
            ys: yz.as_ptr(),
            zs: yz.as_ptr(),
            r_sq: radii.as_ptr(),
        };
        assert_segment_cull(&grid, [2.0; 3], [2.0; 3], 1, &[0], 1.0);
    }

    fn assert_segment_cull(
        grid: &SpatialGrid,
        start: [f32; 3],
        end: [f32; 3],
        end_chunk: u32,
        expected_indices: &[u32],
        expected_distance: f32,
    ) {
        let mut indices = [u32::MAX; 24];
        let mut distances = [-1.0; 24];
        // SAFETY: Each fixture provides all padded elements and at most 24 outputs.
        let out = unsafe {
            recomp_spatial_segment_cull(
                indices.as_mut_ptr(),
                distances.as_mut_ptr(),
                0,
                grid,
                0,
                end_chunk,
                &start,
                &end,
            )
        } as usize;
        assert_eq!(&indices[..out], expected_indices);
        for distance in &distances[..out] {
            assert_eq!(distance.to_bits(), expected_distance.to_bits());
        }
        assert_eq!(indices[out], u32::MAX);
        assert_eq!(distances[out], -1.0);
    }

    #[test]
    fn spatial_segment_cull_returns_zero_for_empty_ranges() {
        let mut indices = [u32::MAX; 16];
        let mut distances = [-1.0; 16];
        let inputs = [0.0; 8];
        let grid = SpatialGrid {
            count: 0,
            _pad: 0,
            xs: inputs.as_ptr(),
            ys: inputs.as_ptr(),
            zs: inputs.as_ptr(),
            r_sq: inputs.as_ptr(),
        };
        for (start, end) in [(0, 1), (1, 1), (2, 1)] {
            // SAFETY: The nonempty range has a full padded chunk and valid outputs.
            let out = unsafe {
                recomp_spatial_segment_cull(
                    indices.as_mut_ptr(),
                    distances.as_mut_ptr(),
                    4,
                    &grid,
                    start,
                    end,
                    &[0.0; 3],
                    &[1.0; 3],
                )
            };
            assert_eq!(out, 0, "{start}..{end}");
        }
        assert_eq!(indices, [u32::MAX; 16]);
        assert_eq!(distances, [-1.0; 16]);
    }

    #[test]
    fn spatial_segment_cull_clamps_oversized_chunk_ranges() {
        let inputs = [0.0; 24];
        let mut grid = SpatialGrid {
            count: 19,
            _pad: 0,
            xs: inputs.as_ptr(),
            ys: inputs.as_ptr(),
            zs: inputs.as_ptr(),
            r_sq: inputs.as_ptr(),
        };
        let expected_indices: Vec<_> = (0..19).collect();
        for end_chunk in [0x1000_0000, u32::MAX] {
            assert_segment_cull(&grid, [0.0; 3], [1.0; 3], end_chunk, &expected_indices, 0.0);
        }

        grid.count = i32::MAX;
        assert_eq!(segment_chunk_limit(grid.count), 0x1000_0000);
        // SAFETY: The grid descriptor is readable and the range begins past its last
        // chunk, so the input arrays, endpoints, and outputs are never accessed.
        let out = unsafe {
            recomp_spatial_segment_cull(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                10,
                &grid,
                0x1000_0000,
                u32::MAX,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(out, 0);
    }

    #[test]
    fn spatial_segment_cull_matches_scalar_across_edge_cases() {
        let n_chunks = 5u32;
        let cap = (n_chunks * 8) as usize;
        let mut xs = vec![0.0f32; cap];
        let mut ys = vec![0.0f32; cap];
        let mut zs = vec![0.0f32; cap];
        let mut r_sq = vec![0.0f32; cap];

        for i in 0..cap {
            xs[i] = (i as f32) * 1.25 - 15.0;
            ys[i] = ((i % 7) as f32) * 2.5 - 7.5;
            zs[i] = ((i % 5) as f32) * 2.0 - 4.0;
            r_sq[i] = if i % 4 == 0 {
                250.0
            } else if i % 11 == 0 {
                f32::NAN
            } else {
                36.0
            };
        }
        let grid = SpatialGrid {
            count: 37,
            _pad: 0,
            xs: xs.as_ptr(),
            ys: ys.as_ptr(),
            zs: zs.as_ptr(),
            r_sq: r_sq.as_ptr(),
        };

        for (seg_start, seg_end) in [
            ([1.0f32, -2.0, 0.5], [11.0f32, 3.0, -4.5]),
            ([2.0f32, 2.0, 2.0], [2.0f32, 2.0, 2.0]), // degenerate zero-length segment
        ] {
            let segment = segment_params(seg_start, seg_end);
            for (start_chunk, end_chunk, base_dst) in [
                (0, 5, 0),
                (1, 5, 3),
                (0, 1, 0),
                (2, 2, 7),
                (4, 2, 7),
                (0, 4, 2),
            ] {
                let mut ref_idx = vec![0xdead_beefu32; cap + 16];
                let mut ref_d2 = vec![-1.0f32; cap + 16];
                let ref_end = if start_chunk >= end_chunk {
                    0
                } else {
                    // SAFETY: The test allocates and initializes the full range and outputs.
                    unsafe {
                        spatial_segment_cull_scalar(
                            ref_idx.as_mut_ptr(),
                            ref_d2.as_mut_ptr(),
                            base_dst,
                            &grid,
                            start_chunk,
                            end_chunk,
                            &segment,
                        )
                    }
                };

                let mut got_idx = vec![0xdead_beefu32; cap + 16];
                let mut got_d2 = vec![-1.0f32; cap + 16];
                // SAFETY: The test owns all requested chunks, endpoints, and output storage.
                let got_end = unsafe {
                    recomp_spatial_segment_cull(
                        got_idx.as_mut_ptr(),
                        got_d2.as_mut_ptr(),
                        base_dst,
                        &grid,
                        start_chunk,
                        end_chunk,
                        &seg_start,
                        &seg_end,
                    )
                };
                assert_eq!(got_end, ref_end);
                assert_eq!(&got_idx[..got_end as usize], &ref_idx[..ref_end as usize]);
                for k in (base_dst as usize)..(got_end as usize) {
                    assert_eq!(got_d2[k].to_bits(), ref_d2[k].to_bits());
                }
                assert_eq!(got_idx[got_end as usize], 0xdead_beef);

                #[cfg(target_arch = "x86_64")]
                if start_chunk < end_chunk
                    && std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("fma")
                {
                    let mut avx2_idx = vec![0xdead_beefu32; cap + 16];
                    let mut avx2_d2 = vec![-1.0f32; cap + 16];
                    // SAFETY: Feature checks and the test storage cover the AVX2 call.
                    let avx2_end = unsafe {
                        spatial_segment_cull_avx2(
                            avx2_idx.as_mut_ptr(),
                            avx2_d2.as_mut_ptr(),
                            base_dst,
                            &grid,
                            start_chunk,
                            end_chunk,
                            &segment,
                        )
                    };
                    assert_eq!(avx2_end, ref_end);
                    assert_eq!(&avx2_idx[..avx2_end as usize], &ref_idx[..ref_end as usize]);
                    for k in (base_dst as usize)..(avx2_end as usize) {
                        assert_eq!(avx2_d2[k].to_bits(), ref_d2[k].to_bits());
                    }
                }
            }
        }
    }
}

