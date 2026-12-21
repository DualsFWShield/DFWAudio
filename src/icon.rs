//! Icône de l'application (64×64 anti-aliasée), partagée entre la fenêtre et
//! la zone de notification.

use std::sync::OnceLock;

pub const SIZE: u32 = 64;

static CACHED_RGBA: OnceLock<Vec<u8>> = OnceLock::new();

fn rounded_rect_contains(
    x: f32,
    y: f32,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    radius: f32,
) -> bool {
    let cx = x.clamp(left + radius, right - radius);
    let cy = y.clamp(top + radius, bottom - radius);
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= radius * radius
}

fn blend_over(dst: &mut [f32; 4], src_rgb: [u8; 3], src_a: f32) {
    let out_a = src_a + dst[3] * (1.0 - src_a);
    if out_a <= 1e-6 {
        return;
    }
    for c in 0..3 {
        let s = src_rgb[c] as f32 / 255.0;
        dst[c] = (s * src_a + dst[c] * dst[3] * (1.0 - src_a)) / out_a;
    }
    dst[3] = out_a;
}

fn sample_logo(u: f32, v: f32) -> [f32; 4] {
    let mut px = [0.0f32; 4];
    if !rounded_rect_contains(u, v, 0.03, 0.03, 0.97, 0.97, 0.24) {
        return px;
    }
    blend_over(&mut px, [0x10, 0x25, 0x2D], 1.0);
    if !rounded_rect_contains(u, v, 0.075, 0.075, 0.925, 0.925, 0.205) {
        blend_over(&mut px, [0x4F, 0xD1, 0xE8], 0.55);
    }
    let bars: [(f32, f32, [u8; 3]); 4] = [
        (0.24, 0.34, [0x4F, 0xD1, 0xE8]),
        (0.41, 0.62, [0x4F, 0xD1, 0xE8]),
        (0.58, 0.46, [0x9B, 0x8C, 0xFF]),
        (0.75, 0.28, [0x9B, 0x8C, 0xFF]),
    ];
    let hw: f32 = 0.052;
    let br: f32 = 0.04;
    for (cx, h, color) in bars {
        let hh = h * 0.5;
        if rounded_rect_contains(
            u,
            v,
            cx - hw,
            0.5 - hh,
            cx + hw,
            0.5 + hh,
            br.min(hw).min(hh),
        ) {
            blend_over(&mut px, color, 1.0);
        }
    }
    px
}

fn render_rgba() -> Vec<u8> {
    let size = SIZE;
    let ss = 3u32;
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

/// Slice RGBA statique mis en cache (sans allocation ni copie après le 1er appel).
pub fn rgba_slice() -> &'static [u8] {
    CACHED_RGBA.get_or_init(render_rgba).as_slice()
}

/// Pixels RGBA non prémultipliés, `SIZE × SIZE × 4` octets, ligne par ligne.
pub fn rgba() -> Vec<u8> {
    rgba_slice().to_vec()
}
