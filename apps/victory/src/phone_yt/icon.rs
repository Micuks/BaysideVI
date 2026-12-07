//! Procedural 256x256 RGBA8 YouTube app icon matching GTA VI's circular phone
//! home-screen icon style (white circular badge + YouTube-red rounded rectangle
//! + centered white play triangle, 4x4 supersampled).

pub(super) const ICON_SIZE: u16 = 256;

/// Signed distance to a rounded box centered at `(0, 0)` with half-extents
/// `(hx, hy)` and corner radius `r`.
#[inline]
fn sd_rounded_box(x: f32, y: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = x.abs() - hx + r;
    let qy = y.abs() - hy + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Signed distance to a triangle with counter-clockwise vertices `(ax, ay)`,
/// `(bx, by)`, `(cx, cy)` (negative inside).
#[allow(clippy::too_many_arguments)]
#[inline]
fn point_in_triangle(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> bool {
    let d1 = (px - bx) * (ay - by) - (ax - bx) * (py - by);
    let d2 = (px - cx) * (by - cy) - (bx - cx) * (py - cy);
    let d3 = (px - ax) * (cy - ay) - (cx - ax) * (py - ay);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

/// Renders a crisp 256x256 RGBA8 (`DXGI_FORMAT_R8G8B8A8_UNORM`) circular
/// YouTube app icon into a leaked/static-lifetime boxed buffer.
pub(super) fn generate_youtube_icon_rgba8() -> Box<[u8]> {
    let w = ICON_SIZE as usize;
    let h = ICON_SIZE as usize;
    let mut buf = vec![0u8; w * h * 4];

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let circle_r = 122.0_f32;

    // Classic YouTube rounded rectangle dimensions (centered).
    let yt_hx = 78.0_f32;
    let yt_hy = 55.0_f32;
    let yt_r = 28.0_f32;

    // White play triangle vertices (optically centered slightly right).
    let tri_ax = -20.0_f32;
    let tri_ay = -28.0_f32;
    let tri_bx = -20.0_f32;
    let tri_by = 28.0_f32;
    let tri_cx = 31.0_f32;
    let tri_cy = 0.0_f32;

    // 4x4 stratified supersampling for razor-sharp anti-aliased edges.
    const SS: usize = 4;
    const INV_SS: f32 = 1.0 / (SS as f32);
    const INV_SAMPLES: f32 = 1.0 / ((SS * SS) as f32);

    for py in 0..h {
        for px in 0..w {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..SS {
                let fy = py as f32 + (sy as f32 + 0.5) * INV_SS - cy;
                for sx in 0..SS {
                    let fx = px as f32 + (sx as f32 + 0.5) * INV_SS - cx;
                    let dist2 = fx * fx + fy * fy;
                    if dist2 > circle_r * circle_r {
                        continue;
                    }

                    // Inside circular badge.
                    let (r, g, b) = if sd_rounded_box(fx, fy, yt_hx, yt_hy, yt_r) <= 0.0 {
                        if point_in_triangle(fx, fy, tri_ax, tri_ay, tri_bx, tri_by, tri_cx, tri_cy)
                        {
                            // Pure white play triangle.
                            (1.0, 1.0, 1.0)
                        } else {
                            // Subtle vertical glossy YouTube-red gradient (#FF1414 -> #D60000).
                            let t = ((fy + yt_hy) / (2.0 * yt_hy)).clamp(0.0, 1.0);
                            (1.0 - 0.16 * t, 0.08 * (1.0 - t), 0.08 * (1.0 - t))
                        }
                    } else {
                        // Clean white-to-soft-silver circular badge matching GTA VI's Photos icon.
                        let t = ((fy + circle_r) / (2.0 * circle_r)).clamp(0.0, 1.0);
                        let shade = 1.0 - 0.09 * t;
                        (shade, shade, (shade + 0.01).min(1.0))
                    };

                    acc_r += r;
                    acc_g += g;
                    acc_b += b;
                    acc_a += 1.0;
                }
            }

            let a = acc_a * INV_SAMPLES;
            let idx = (py * w + px) * 4;
            if a > 0.0 {
                // Straight RGB (divide by coverage) with clean anti-aliased alpha,
                // zeroed RGB where alpha == 0 so bilinear filtering stays artifact-free.
                let inv_cov = 1.0 / acc_a;
                buf[idx] = ((acc_r * inv_cov).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                buf[idx + 1] = ((acc_g * inv_cov).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                buf[idx + 2] = ((acc_b * inv_cov).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                buf[idx + 3] = (a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    }

    buf.into_boxed_slice()
}

/// Signed distance to an axis-aligned ellipse centered at `(cx, cy)` with radii `(rx, ry)` (< 0 inside).
#[inline]
fn in_ellipse(x: f32, y: f32, cx: f32, cy: f32, rx: f32, ry: f32) -> bool {
    let dx = (x - cx) / rx;
    let dy = (y - cy) / ry;
    dx * dx + dy * dy <= 1.0
}

/// Renders a crisp 256x256 RGBA8 (`DXGI_FORMAT_R8G8B8A8_UNORM`) circular
/// DuckDuckGo app icon (vibrant #DE5833 orange-red circular badge + iconic
/// white duck, golden beak, green bowtie) matching GTA VI's circular phone style.
pub(super) fn generate_duckduckgo_icon_rgba8() -> Box<[u8]> {
    let w = ICON_SIZE as usize;
    let h = ICON_SIZE as usize;
    let mut buf = vec![0u8; w * h * 4];

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let circle_r = 122.0_f32;
    let inner_ring_r = 96.0_f32;

    const SS: usize = 4;
    const INV_SS: f32 = 1.0 / (SS as f32);
    const INV_SAMPLES: f32 = 1.0 / ((SS * SS) as f32);

    for py in 0..h {
        for px in 0..w {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..SS {
                let fy = py as f32 + (sy as f32 + 0.5) * INV_SS - cy;
                for sx in 0..SS {
                    let fx = px as f32 + (sx as f32 + 0.5) * INV_SS - cx;
                    let dist2 = fx * fx + fy * fy;
                    if dist2 > circle_r * circle_r {
                        continue;
                    }

                    // Base vibrant DuckDuckGo orange-red gradient (#E35D38 -> #C8411D).
                    let t = ((fy + circle_r) / (2.0 * circle_r)).clamp(0.0, 1.0);
                    let mut col = (0.890 - 0.105 * t, 0.365 - 0.110 * t, 0.220 - 0.105 * t);

                    // Subtle white ring accent around the inner portrait (classic DDG badge).
                    let dist = dist2.sqrt();
                    if dist >= inner_ring_r - 4.0 && dist <= inner_ring_r + 3.0 {
                        col = (1.0, 1.0, 1.0);
                    }

                    // Inside the inner portrait circle: Dax the Duck!
                    if dist <= inner_ring_r - 2.0 {
                        // White duck head, tuft, and curved neck/shoulders.
                        let in_head = in_ellipse(fx, fy, -10.0, -24.0, 38.0, 36.0);
                        let in_tuft1 = in_ellipse(fx, fy, -18.0, -61.0, 16.0, 10.0);
                        let in_tuft2 = in_ellipse(fx, fy, -4.0, -63.0, 14.0, 9.0);
                        let in_neck = in_ellipse(fx, fy, -14.0, 34.0, 38.0, 56.0);
                        let in_chest = in_ellipse(fx, fy, -8.0, 74.0, 62.0, 44.0);
                        let in_duck = in_head || in_tuft1 || in_tuft2 || in_neck || in_chest;

                        if in_duck {
                            // Subtle warm shading on the lower chest.
                            let sh = ((fy + 60.0) / 160.0).clamp(0.0, 1.0);
                            col = (1.0 - 0.04 * sh, 1.0 - 0.04 * sh, 1.0 - 0.03 * sh);
                        }

                        // Friendly eyes (white sclera + dark blue-navy pupils + crisp highlight).
                        let in_eye_l = in_ellipse(fx, fy, -24.0, -27.0, 8.5, 10.5);
                        let in_eye_r = in_ellipse(fx, fy, 4.0, -28.0, 8.5, 10.5);
                        if in_eye_l || in_eye_r {
                            col = (0.11, 0.16, 0.24);
                        }
                        if in_ellipse(fx, fy, -21.5, -30.5, 2.8, 3.0)
                            || in_ellipse(fx, fy, 6.5, -31.5, 2.8, 3.0)
                        {
                            col = (1.0, 1.0, 1.0);
                        }

                        // Golden-orange duck bill pointing right (#FFB800 -> #F28C00).
                        let in_bill_upper = in_ellipse(fx, fy, 26.0, -9.0, 33.0, 14.0);
                        let in_bill_lower = in_ellipse(fx, fy, 20.0, 3.0, 26.0, 11.0);
                        if in_bill_upper || in_bill_lower {
                            let bt = ((fy + 23.0) / 36.0).clamp(0.0, 1.0);
                            col = (1.0 - 0.05 * bt, 0.75 - 0.20 * bt, 0.06);
                            // Smile crease between upper & lower bill.
                            if fy > -2.0 && fy < 2.2 && fx > 8.0 && fx < 46.0 {
                                col = (0.78, 0.42, 0.02);
                            }
                        }

                        // Iconic green bowtie at collar (#5DB03E / #3E8E28).
                        let bow_l = point_in_triangle(fx, fy, -44.0, 38.0, -44.0, 74.0, -6.0, 56.0);
                        let bow_r = point_in_triangle(fx, fy, 32.0, 38.0, 32.0, 74.0, -6.0, 56.0);
                        let bow_knot = in_ellipse(fx, fy, -6.0, 56.0, 11.0, 11.0);
                        if bow_l || bow_r {
                            col = (0.365, 0.690, 0.243);
                        }
                        if bow_knot {
                            col = (0.255, 0.560, 0.165);
                        }
                    }

                    acc_r += col.0;
                    acc_g += col.1;
                    acc_b += col.2;
                    acc_a += 1.0;
                }
            }

            let a = acc_a * INV_SAMPLES;
            let idx = (py * w + px) * 4;
            if a > 0.0 {
                let inv_cov = 1.0 / acc_a;
                buf[idx] = ((acc_r * inv_cov).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                buf[idx + 1] = ((acc_g * inv_cov).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                buf[idx + 2] = ((acc_b * inv_cov).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                buf[idx + 3] = (a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    }

    buf.into_boxed_slice()
}
