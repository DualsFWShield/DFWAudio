//! Thème sombre de l'application (couleurs, typographie, espacements).

use egui::{Color32, Context, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};

pub const BG: Color32 = Color32::from_rgb(0x0A, 0x0D, 0x12);
pub const PANEL: Color32 = Color32::from_rgb(0x0E, 0x12, 0x19);
pub const CARD: Color32 = Color32::from_rgb(0x13, 0x18, 0x21);
pub const CARD_HI: Color32 = Color32::from_rgb(0x1A, 0x21, 0x2D);
pub const BORDER: Color32 = Color32::from_rgb(0x23, 0x2B, 0x38);
pub const TEXT: Color32 = Color32::from_rgb(0xE9, 0xED, 0xF4);
pub const MUTED: Color32 = Color32::from_rgb(0x96, 0xA2, 0xB6);
pub const DIM: Color32 = Color32::from_rgb(0x64, 0x70, 0x85);
pub const ACCENT: Color32 = Color32::from_rgb(0x4F, 0xD1, 0xE8);
pub const OK: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);
pub const WARN: Color32 = Color32::from_rgb(0xFB, 0xBF, 0x24);
pub const DANGER: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);
pub const VIOLET: Color32 = Color32::from_rgb(0x9B, 0x8C, 0xFF);

/// Couleurs d'accent attribuées aux sorties (stables pour un même identifiant).
pub const PALETTE: [Color32; 6] = [
    Color32::from_rgb(0x4F, 0xD1, 0xE8),
    Color32::from_rgb(0x9B, 0x8C, 0xFF),
    Color32::from_rgb(0xF5, 0xB8, 0x4A),
    Color32::from_rgb(0x5B, 0xE4, 0x9B),
    Color32::from_rgb(0xFF, 0x7A, 0xB6),
    Color32::from_rgb(0x6F, 0xA8, 0xFF),
];

/// Couleur translucide à partir d'une couleur opaque.
pub fn alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// Éclaircit une couleur en mélangeant vers le blanc.
pub fn lighten(c: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |v: u8| (v as f32 + (255.0 - v as f32) * t).round() as u8;
    Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
}

/// Couleur d'accent stable dérivée de l'identifiant du périphérique.
pub fn accent_for(id: &str) -> Color32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    PALETTE[(h % PALETTE.len() as u64) as usize]
}

pub fn apply(ctx: &Context) {
    let mut v = Visuals::dark();
    v.override_text_color = Some(TEXT);
    v.panel_fill = PANEL;
    v.window_fill = CARD;
    v.window_stroke = Stroke::new(1.0f32, BORDER);
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = BG;
    v.faint_bg_color = CARD_HI;
    v.code_bg_color = CARD_HI;
    v.selection.bg_fill = alpha(ACCENT, 70);
    v.selection.stroke = Stroke::new(1.0f32, ACCENT);
    v.hyperlink_color = ACCENT;
    v.slider_trailing_fill = true;

    let r = CornerRadius::same(9);
    v.widgets.noninteractive.bg_fill = CARD;
    v.widgets.noninteractive.weak_bg_fill = CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0f32, MUTED);
    v.widgets.noninteractive.corner_radius = r;

    v.widgets.inactive.bg_fill = CARD_HI;
    v.widgets.inactive.weak_bg_fill = CARD_HI;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0f32, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0f32, TEXT);
    v.widgets.inactive.corner_radius = r;

    v.widgets.hovered.bg_fill = Color32::from_rgb(0x22, 0x2B, 0x3A);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x22, 0x2B, 0x3A);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0f32, alpha(ACCENT, 150));
    v.widgets.hovered.fg_stroke = Stroke::new(1.5f32, Color32::WHITE);
    v.widgets.hovered.corner_radius = r;
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.bg_fill = alpha(ACCENT, 60);
    v.widgets.active.weak_bg_fill = alpha(ACCENT, 60);
    v.widgets.active.bg_stroke = Stroke::new(1.0f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.5f32, Color32::WHITE);
    v.widgets.active.corner_radius = r;
    v.widgets.active.expansion = 0.0;

    v.widgets.open.bg_fill = CARD_HI;
    v.widgets.open.weak_bg_fill = CARD_HI;
    v.widgets.open.corner_radius = r;

    ctx.set_visuals(v);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(11.0, 5.0);
    style.spacing.interact_size.y = 28.0;
    style.spacing.combo_width = 220.0;
    style.spacing.scroll.bar_width = 8.0;
    style.spacing.scroll.floating = true;
    style.text_styles.insert(
        TextStyle::Body,
        FontId::new(13.5, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(13.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(11.5, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(20.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.5, FontFamily::Monospace),
    );
    ctx.set_style(style);
}
