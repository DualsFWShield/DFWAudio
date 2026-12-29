//! Icône de l'application (64×64 anti-aliasée), partagée entre la fenêtre et
//! la zone de notification.

use std::sync::OnceLock;

pub const SIZE: u32 = 64;

static CACHED_RGBA: OnceLock<Vec<u8>> = OnceLock::new();

include!("icon_art.rs");

fn render_rgba() -> Vec<u8> {
    render_icon_rgba_ss(SIZE, 4)
}

/// Slice RGBA statique mis en cache (sans allocation ni copie après le 1er appel).
pub fn rgba_slice() -> &'static [u8] {
    CACHED_RGBA.get_or_init(render_rgba).as_slice()
}

/// Pixels RGBA non prémultipliés, `SIZE × SIZE × 4` octets, ligne par ligne.
pub fn rgba() -> Vec<u8> {
    rgba_slice().to_vec()
}
