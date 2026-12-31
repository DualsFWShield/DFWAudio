//! Thème sombre de l'application (couleurs, typographie, espacements) pour
//! peak-rust.

use peak_rust::prelude::Color;
use peak_rust::theme::Theme;

pub const BG: Color = Color::hex(0x0A0D12);
pub const PANEL: Color = Color::hex(0x0E1219);
pub const CARD: Color = Color::hex(0x131821);
pub const CARD_HI: Color = Color::hex(0x1A212D);
pub const HOVER: Color = Color::hex(0x222B3A);
pub const BORDER: Color = Color::hex(0x232B38);
pub const TEXT: Color = Color::hex(0xE9EDF4);
pub const MUTED: Color = Color::hex(0x96A2B6);
pub const DIM: Color = Color::hex(0x647085);
pub const ACCENT: Color = Color::hex(0x4FD1E8);
pub const ON_ACCENT: Color = Color::hex(0x07131A);
pub const OK: Color = Color::hex(0x4ADE80);
pub const WARN: Color = Color::hex(0xFBBF24);
pub const DANGER: Color = Color::hex(0xF87171);
pub const VIOLET: Color = Color::hex(0x9B8CFF);
pub const INFO: Color = Color::hex(0x6FA8FF);

/// Couleurs d'accent attribuées aux sorties (stables pour un même identifiant).
pub const PALETTE: [Color; 6] = [
    Color::hex(0x4FD1E8),
    Color::hex(0x9B8CFF),
    Color::hex(0xF5B84A),
    Color::hex(0x5BE49B),
    Color::hex(0xFF7AB6),
    Color::hex(0x6FA8FF),
];

/// Couleur translucide à partir d'une couleur opaque.
pub const fn alpha(c: Color, a: u8) -> Color {
    Color::rgba(c.r, c.g, c.b, a)
}

/// Éclaircit une couleur en mélangeant vers le blanc.
pub fn lighten(c: Color, t: f32) -> Color {
    c.lighten(t)
}

/// Couleur d'accent stable dérivée de l'identifiant du périphérique.
pub fn accent_for(id: &str) -> Color {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    PALETTE[(h % PALETTE.len() as u64) as usize]
}

/// Thème peak-rust accordé aux couleurs de DFW Audio Router.
pub fn theme() -> Theme {
    Theme {
        dark: true,
        bg: BG,
        surface: CARD,
        surface_alt: CARD_HI,
        surface_hover: HOVER,
        border: BORDER,
        text: TEXT,
        text_dim: MUTED,
        text_faint: DIM,
        accent: ACCENT,
        on_accent: ON_ACCENT,
        success: OK,
        warning: WARN,
        danger: DANGER,
        radius: 9.0,
        radius_lg: 14.0,
        gap: 8.0,
        control_height: 32.0,
        font_size: 13.5,
        reduce_motion: false,
    }
}
