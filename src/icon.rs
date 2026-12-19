//! Icône de l'application (pixel art 32×32), partagée entre la fenêtre et la
//! zone de notification.

pub const SIZE: u32 = 32;

/// Pixels RGBA non prémultipliés, `SIZE × SIZE × 4` octets, ligne par ligne.
pub fn rgba() -> Vec<u8> {
    let size = SIZE;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let put = |rgba: &mut Vec<u8>, x: i32, y: i32, c: [u8; 3]| {
        if x < 0 || y < 0 || x >= size as i32 || y >= size as i32 {
            return;
        }
        let i = ((y as u32 * size + x as u32) * 4) as usize;
        rgba[i] = c[0];
        rgba[i + 1] = c[1];
        rgba[i + 2] = c[2];
        rgba[i + 3] = 255;
    };
    // Fond arrondi
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let r = 7;
            let cx = if x < r { r } else if x >= size as i32 - r { size as i32 - 1 - r } else { x };
            let cy = if y < r { r } else if y >= size as i32 - r { size as i32 - 1 - r } else { y };
            let dx = (x - cx).abs();
            let dy = (y - cy).abs();
            if dx * dx + dy * dy <= r * r {
                put(&mut rgba, x, y, [0x10, 0x25, 0x2D]);
            }
        }
    }
    // Barres d'onde
    let bars: [(i32, i32, i32, [u8; 3]); 4] = [
        (8, 12, 21, [0x4F, 0xD1, 0xE8]),
        (13, 7, 26, [0x4F, 0xD1, 0xE8]),
        (18, 10, 23, [0x9B, 0x8C, 0xFF]),
        (23, 13, 20, [0x9B, 0x8C, 0xFF]),
    ];
    for (x0, top, bottom, color) in bars {
        for y in top..=bottom {
            put(&mut rgba, x0, y, color);
            put(&mut rgba, x0 + 1, y, color);
        }
    }
    rgba
}
