// Rendu procédural SDF anti-aliasé de l'icône DFW Audio Router.
// Inclus à la fois par `build.rs` (génération de `assets/app.ico`) et `src/icon.rs`
// (icône de fenêtre et de zone de notification) pour une source unique.

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        lerp_f32(a[0], b[0], t),
        lerp_f32(a[1], b[1], t),
        lerp_f32(a[2], b[2], t),
    ]
}

#[inline]
fn hex_rgb(c: u32) -> [f32; 3] {
    [
        ((c >> 16) & 0xFF) as f32 / 255.0,
        ((c >> 8) & 0xFF) as f32 / 255.0,
        (c & 0xFF) as f32 / 255.0,
    ]
}

#[inline]
fn blend_over(dst: &mut [f32; 4], src_rgb: [f32; 3], src_a: f32) {
    let src_a = src_a.clamp(0.0, 1.0);
    let out_a = src_a + dst[3] * (1.0 - src_a);
    if out_a <= 1e-6 {
        return;
    }
    for c in 0..3 {
        dst[c] = (src_rgb[c] * src_a + dst[c] * dst[3] * (1.0 - src_a)) / out_a;
    }
    dst[3] = out_a;
}

/// Distance signée d'une superellipse (squircle) centrée en `(0.5, 0.5)`.
/// Négative à l'intérieur, positive à l'extérieur.
#[inline]
fn sd_squircle(u: f32, v: f32, half_size: f32, power: f32) -> f32 {
    let x = ((u - 0.5).abs() / half_size).max(0.0);
    let y = ((v - 0.5).abs() / half_size).max(0.0);
    (x.powf(power) + y.powf(power)).powf(1.0 / power) - 1.0
}

#[inline]
fn sd_round_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - hx + r;
    let qy = (py - cy).abs() - hy + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Distance signée vers un quadrilatère convexe défini dans l'ordre horaire.
#[inline]
fn sd_convex_quad(px: f32, py: f32, pts: [(f32, f32); 4]) -> f32 {
    let mut d = f32::MAX;
    let mut inside = true;
    for i in 0..4 {
        let (ax, ay) = pts[i];
        let (bx, by) = pts[(i + 1) % 4];
        let ex = bx - ax;
        let ey = by - ay;
        let wx = px - ax;
        let wy = py - ay;
        let denom = (ex * ex + ey * ey).max(1e-8);
        let t = ((wx * ex + wy * ey) / denom).clamp(0.0, 1.0);
        let dx = wx - ex * t;
        let dy = wy - ey * t;
        let dist_sq = dx * dx + dy * dy;
        if dist_sq < d {
            d = dist_sq;
        }
        // En repère écran (y vers le bas), un contour horaire donne cross >= 0 à l'intérieur.
        let cross = ex * wy - ey * wx;
        if cross < 0.0 {
            inside = false;
        }
    }
    if inside {
        -d.sqrt()
    } else {
        d.sqrt()
    }
}

/// Distance signée vers un arc circulaire centré en `(cx, cy)`, symétrique ou non
/// autour de `center_angle`, d'ouverture totale `2 * half_aperture`, à bouts ronds.
#[inline]
fn sd_arc(
    px: f32,
    py: f32,
    cx: f32,
    cy: f32,
    radius: f32,
    half_thickness: f32,
    center_angle: f32,
    half_aperture: f32,
) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    let (sc, cc) = center_angle.sin_cos();
    let rx = dx * cc + dy * sc;
    let ry = (-dx * sc + dy * cc).abs();
    let (sa, ca) = half_aperture.sin_cos();
    let dist_to_spine = if ca * ry > sa * rx {
        let ex = rx - radius * ca;
        let ey = ry - radius * sa;
        (ex * ex + ey * ey).sqrt()
    } else {
        ((rx * rx + ry * ry).sqrt() - radius).abs()
    };
    dist_to_spine - half_thickness
}

fn sample_logo(u: f32, v: f32) -> [f32; 4] {
    let mut px = [0.0f32; 4];

    // 1. Cadre squircle fidèle à la DA de DFWOptimizer.ico et dfwghub.ico
    let outer_d = sd_squircle(u, v, 0.456, 4.15);
    if outer_d > 0.0 {
        return px;
    }

    // Bordure métallique cyan-acier fine (#205372 en haut -> #163C54 -> #0E2838 en bas)
    let rim_col = if v < 0.5 {
        lerp_rgb(hex_rgb(0x235B7D), hex_rgb(0x163C54), v * 2.0)
    } else {
        lerp_rgb(hex_rgb(0x163C54), hex_rgb(0x0E2838), (v - 0.5) * 2.0)
    };
    blend_over(&mut px, rim_col, 1.0);

    // Liseré sombre net entre la bordure et le fond
    let inner_rim_d = sd_squircle(u, v, 0.432, 4.15);
    if inner_rim_d <= 0.0 {
        blend_over(&mut px, hex_rgb(0x070C14), 1.0);
    }

    // Fond obsidian-navy (#121928 en haut -> #070A12 en bas)
    let bg_d = sd_squircle(u, v, 0.422, 4.15);
    if bg_d <= 0.0 {
        let bg_col = lerp_rgb(
            hex_rgb(0x121A2A),
            hex_rgb(0x070A12),
            ((v - 0.07) / 0.86).clamp(0.0, 1.0),
        );
        blend_over(&mut px, bg_col, 1.0);

        // Halo cyan très subtil derrière le symbole acoustique
        let gx = (u - 0.53) / 0.36;
        let gy = (v - 0.49) / 0.34;
        let glow = (1.0 - (gx * gx + gy * gy).sqrt()).clamp(0.0, 1.0);
        if glow > 0.0 {
            blend_over(&mut px, hex_rgb(0x189CEB), glow * glow * 0.10);
        }
    }

    // Dégradé principal DFW (bleu royal bas-gauche -> azur -> cyan électrique haut-droit)
    let grad_t = ((u - 0.20) * 1.15 + (0.74 - v) * 0.85).clamp(0.0, 1.0);
    let body_col = if grad_t < 0.48 {
        lerp_rgb(hex_rgb(0x3B5CE8), hex_rgb(0x1A86EB), grad_t / 0.48)
    } else {
        lerp_rgb(hex_rgb(0x1A86EB), hex_rgb(0x20CCF0), (grad_t - 0.48) / 0.52)
    };

    // 2. Corps du haut-parleur (centré optiquement +0.018 vers la droite)
    let shift = 0.018;
    let back_block_d = sd_round_box(u, v, 0.238 + shift, 0.50, 0.056, 0.112, 0.026);
    let cone_d = sd_convex_quad(
        u,
        v,
        [
            (0.324 + shift, 0.388),
            (0.478 + shift, 0.252),
            (0.478 + shift, 0.748),
            (0.324 + shift, 0.612),
        ],
    ) - 0.022;
    if back_block_d <= 0.0 || cone_d <= 0.0 {
        blend_over(&mut px, body_col, 1.0);
        if cone_d <= 0.0 && v < 0.50 {
            let hi = ((0.50 - v) / 0.26).clamp(0.0, 1.0);
            blend_over(&mut px, hex_rgb(0x7EE8FF), hi * 0.16);
        }
    }

    // 3. Onde interne focale — blanc glacé pur (signature visuelle DFW)
    let inner_arc_d = sd_arc(u, v, 0.445 + shift, 0.50, 0.172, 0.036, 0.0, 0.68);
    if inner_arc_d <= 0.0 {
        let wt = ((v - 0.30) / 0.40).clamp(0.0, 1.0);
        let white_col = lerp_rgb(hex_rgb(0xF6F8FB), hex_rgb(0xDCE4F0), wt);
        blend_over(&mut px, white_col, 1.0);
    }

    // 4. Onde externe fendue en 2 branches — évoque le routage multi-sorties
    let upper_arc_d = sd_arc(u, v, 0.445 + shift, 0.50, 0.312, 0.037, -0.54, 0.29);
    let lower_arc_d = sd_arc(u, v, 0.445 + shift, 0.50, 0.312, 0.037, 0.54, 0.29);
    if upper_arc_d <= 0.0 || lower_arc_d <= 0.0 {
        let wt = ((v - 0.20) / 0.60).clamp(0.0, 1.0);
        let arc_col = if wt < 0.5 {
            lerp_rgb(hex_rgb(0x24D8F6), hex_rgb(0x1A9CEB), wt * 2.0)
        } else {
            lerp_rgb(hex_rgb(0x1A9CEB), hex_rgb(0x2C6BE8), (wt - 0.5) * 2.0)
        };
        blend_over(&mut px, arc_col, 1.0);
    }

    px
}

fn render_icon_rgba_ss(size: u32, ss: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let mut sum = [0.0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let u = (x as f32 + (sx as f32 + 0.5) / ss as f32) / size as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / ss as f32) / size as f32;
                    let s = sample_logo(u, v);
                    sum[0] += s[0] * s[3];
                    sum[1] += s[1] * s[3];
                    sum[2] += s[2] * s[3];
                    sum[3] += s[3];
                }
            }
            let n = (ss * ss) as f32;
            let a = (sum[3] / n).clamp(0.0, 1.0);
            let i = ((y * size + x) * 4) as usize;
            if a > 1e-5 {
                rgba[i] = ((sum[0] / sum[3]).clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[i + 1] = ((sum[1] / sum[3]).clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[i + 2] = ((sum[2] / sum[3]).clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[i + 3] = (a * 255.0).round() as u8;
            }
        }
    }
    rgba
}
