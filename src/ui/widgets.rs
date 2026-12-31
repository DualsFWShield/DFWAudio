//! Composants d'interface dessinés sur mesure pour peak-rust : puces, badges,
//! VU-mètres, graphe d'égalisation, logo, curseurs logarithmiques.

use super::theme::*;
pub use crate::audio::volume::{gain_to_db, master_slider_to_gain, output_slider_to_gain};
use crate::filter::{chain_coeffs, ChainParams, FilterSlope, EQ_BANDS};
use peak_rust::prelude::*;
use peak_rust::render::{ellipsize, line_height, measure, wrap, Shape};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

// ---------------------------------------------------------------- Caches UI (vidés à la fermeture vers le tray)

#[derive(Clone, PartialEq, Eq, Hash)]
struct ChainKey {
    hpf_on: bool,
    hpf_hz: u32,
    hpf_slope: u8,
    lpf_on: bool,
    lpf_hz: u32,
    lpf_slope: u8,
    notch_on: bool,
    notch_hz: u32,
    notch_gain_db: u32,
    notch_q: u32,
    eq_on: bool,
    bands: [(u32, u32, u32); EQ_BANDS],
    sample_rate: u32,
}

impl ChainKey {
    fn new(p: &ChainParams, sample_rate: u32) -> Self {
        let slope_u8 = |s: FilterSlope| s.to_u8();
        Self {
            hpf_on: p.hpf_on,
            hpf_hz: p.hpf_hz.to_bits(),
            hpf_slope: slope_u8(p.hpf_slope),
            lpf_on: p.lpf_on,
            lpf_hz: p.lpf_hz.to_bits(),
            lpf_slope: slope_u8(p.lpf_slope),
            notch_on: p.notch_on,
            notch_hz: p.notch_hz.to_bits(),
            notch_gain_db: p.notch_gain_db.to_bits(),
            notch_q: p.notch_q.to_bits(),
            eq_on: p.eq_on,
            bands: p.bands.map(|b| (b.freq_hz.to_bits(), b.gain_db.to_bits(), b.q.to_bits())),
            sample_rate,
        }
    }
}

thread_local! {
    static TEXT_MEASURE_CACHE: RefCell<HashMap<(u64, u32, Weight), f32>> = RefCell::new(HashMap::new());
    static CARD_HEIGHT_CACHE: RefCell<HashMap<Id, (u32, f32)>> = RefCell::new(HashMap::new());
    static EQ_CURVE_CACHE: RefCell<Option<(ChainKey, Vec<(f32, f32)>)>> = const { RefCell::new(None) };
}

/// Libère les caches mémoire UI lorsque la fenêtre est détruite (mode tray).
pub fn clear_ui_caches() {
    TEXT_MEASURE_CACHE.with(|c| c.borrow_mut().clear());
    CARD_HEIGHT_CACHE.with(|c| c.borrow_mut().clear());
    EQ_CURVE_CACHE.with(|c| *c.borrow_mut() = None);
}

fn measure_cached(s: &str, size: f32, weight: Weight) -> f32 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    let key = (hasher.finish(), size.to_bits(), weight);
    TEXT_MEASURE_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(&w) = map.get(&key) {
            return w;
        }
        let w = measure(s, size, weight);
        if map.len() >= 1024 {
            map.clear();
        }
        map.insert(key, w);
        w
    })
}

/// Carte sans ombre floutée (`Shape::Shadow` de `peak-rust` coûte ~6 `powf` par pixel
/// en CPU monothread sur un halo de 39 px). Mêmes marges et rayon que `ui.card()`.
#[track_caller]
pub fn fast_card<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    const PAD: f32 = 20.0;
    const RADIUS: f32 = 14.0;
    let id = ui.id();
    let avail = ui.available();
    let width_key = avail.w.round() as u32;
    let est_h = CARD_HEIGHT_CACHE.with(|cache| {
        cache
            .borrow()
            .get(&id)
            .filter(|(wk, _)| *wk == width_key)
            .map(|&(_, h)| h)
            .unwrap_or(80.0)
    });
    let est_rect = Rect::new(avail.x, avail.y, avail.w, est_h);
    ui.fill(est_rect, RADIUS, CARD);
    ui.stroke(est_rect, RADIUS, 1.0, BORDER);
    let inner = Rect::new(
        avail.x + PAD,
        avail.y + PAD,
        (avail.w - PAD * 2.0).max(0.0),
        (f32::MAX / 4.0).max(0.0),
    );
    let gap = ui.theme().gap;
    let (out, used_h) = ui.at(inner, |ui| {
        let out = f(ui);
        let after_y = ui.available().y;
        let used_h = if after_y > inner.y {
            (after_y - inner.y - gap).max(0.0)
        } else {
            0.0
        };
        (out, used_h)
    });
    let real_h = (used_h + PAD * 2.0).max(40.0);
    if (real_h - est_h).abs() > 0.5 {
        CARD_HEIGHT_CACHE.with(|cache| {
            let mut map = cache.borrow_mut();
            if map.len() >= 512 {
                map.clear();
            }
            map.insert(id, (width_key, real_h));
        });
        ui.request_animation();
    }
    let _ = ui.allocate(vec2(avail.w, real_h));
    out
}

fn cached_response_curve(params: &ChainParams, sample_rate: u32) -> Vec<(f32, f32)> {
    let key = ChainKey::new(params, sample_rate);
    EQ_CURVE_CACHE.with(|cache| {
        let mut slot = cache.borrow_mut();
        if let Some((ref k, ref curve)) = *slot {
            if *k == key {
                return curve.clone();
            }
        }
        let sr = sample_rate as f32;
        let coeffs = chain_coeffs(params, sr);
        let base_pts = 112usize;
        let mut freqs = Vec::with_capacity(base_pts + 20);
        for i in 0..base_pts {
            let t = i as f32 / (base_pts - 1) as f32;
            freqs.push(20.0 * (1000.0f32).powf(t));
        }
        if params.notch_on {
            // Densifie autour du notch pour conserver une encoche très nette.
            let center = params.notch_hz.clamp(20.0, 20_000.0);
            for k in -9i32..=9 {
                let f = (center * 2f32.powf(k as f32 / 14.0)).clamp(20.0, 20_000.0);
                freqs.push(f);
            }
            freqs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            freqs.dedup_by(|a, b| (*a - *b).abs() / b.max(1.0) < 0.004);
        }
        let curve: Vec<(f32, f32)> = freqs
            .into_iter()
            .map(|f| {
                let db = coeffs.iter().map(|c| c.magnitude_db(f, sr)).sum();
                (f, db)
            })
            .collect();
        *slot = Some((key, curve.clone()));
        curve
    })
}

// ---------------------------------------------------------------- Texte

/// Paragraphe simple (se replie sur la largeur disponible).
pub fn text(ui: &mut Ui, s: &str, size: f32, weight: Weight, color: Color) {
    ui.paragraph(s, size, weight, color, Align::Left);
}

/// Texte sur une ligne, tronqué avec ellipsis s'il dépasse `width`.
pub fn text_fixed(
    ui: &mut Ui,
    width: f32,
    s: &str,
    size: f32,
    weight: Weight,
    color: Color,
) -> Rect {
    let width = width.max(0.0);
    let rect = ui.allocate(vec2(width, line_height(size).max(18.0)));
    let shown = ellipsize(s, size, weight, width);
    ui.text_in(rect, &shown, size, weight, color, Align::Left);
    rect
}

/// Texte sur une ligne aligné à droite dans une largeur fixe.
pub fn text_right(
    ui: &mut Ui,
    width: f32,
    s: &str,
    size: f32,
    weight: Weight,
    color: Color,
) -> Rect {
    let width = width.max(0.0);
    let rect = ui.allocate(vec2(width, line_height(size).max(18.0)));
    let shown = ellipsize(s, size, weight, width);
    ui.text_in(rect, &shown, size, weight, color, Align::Right);
    rect
}

pub fn section_label(ui: &mut Ui, s: &str) {
    ui.paragraph(
        &s.to_uppercase(),
        10.5,
        Weight::Semibold,
        DIM,
        Align::Left,
    );
}

/// Pousse le contenu suivant à droite dans une `row` (largeur du groupe à droite).
pub fn push_right(ui: &mut Ui, right_w: f32) {
    let avail = ui.available_width();
    ui.space((avail - right_w).max(0.0));
}

// ---------------------------------------------------------------- Puces & badges

pub fn chip_w(label: &str) -> f32 {
    measure_cached(label, 12.5, Weight::Medium).ceil() + 20.0
}

pub fn small_chip_w(label: &str) -> f32 {
    measure_cached(label, 11.5, Weight::Medium).ceil() + 16.0
}

pub fn badge_w(label: &str) -> f32 {
    measure_cached(label, 10.5, Weight::Semibold).ceil() + 14.0
}

// ---------------------------------------------------------------- Barre supérieure

pub fn topbar_btn_w(label: &str) -> f32 {
    (measure_cached(label, 12.0, Weight::Medium).ceil() + 22.0).max(60.0)
}

/// Bouton uniforme de barre supérieure (hauteur 30 px, typo 12 px).
pub fn topbar_btn(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    accent: Color,
    tinted: bool,
) -> Response {
    let id = ui.id();
    let width = topbar_btn_w(label);
    let rect = ui.allocate(vec2(width, 30.0));
    let mut response = ui.interact(id, rect);
    let hover = ui
        .animate(
            id,
            0,
            if response.hovered { 1.0 } else { 0.0 },
            SpringKind::Snappy,
        )
        .clamp(0.0, 1.0);
    let (fill, stroke, ink) = if selected {
        (
            alpha(accent, 50),
            alpha(accent, 225),
            lighten(accent, 0.42),
        )
    } else if tinted {
        (
            alpha(accent, 18).mix(alpha(accent, 44), hover),
            alpha(accent, 110).mix(accent, hover * 0.85),
            lighten(accent, 0.28).mix(Color::WHITE, hover * 0.35),
        )
    } else {
        (
            CARD_HI.mix(HOVER, hover),
            BORDER.mix(alpha(accent, 160), hover * 0.8),
            TEXT,
        )
    };
    ui.fill(rect, 9.0, fill);
    ui.stroke(rect, 9.0, 1.0, stroke);
    ui.text_in(rect, label, 12.0, Weight::Medium, ink, Align::Center);
    if ui.focus_ring_visible(id) {
        ui.stroke(rect.expand(2.0), 11.0, 2.0, accent);
    }
    response.changed = response.clicked;
    response
}

fn topbar_seg_w(label: &str, compact: bool) -> f32 {
    let pad = if compact { 14.0 } else { 18.0 };
    let min_w = if compact { 48.0 } else { 56.0 };
    (measure_cached(label, 12.0, Weight::Medium).ceil() + pad).max(min_w)
}

pub fn topbar_segmented_w(labels: &[&str], compact: bool) -> f32 {
    if labels.is_empty() {
        return 0.0;
    }
    let inner: f32 = labels.iter().map(|l| topbar_seg_w(l, compact)).sum();
    6.0 + inner + (labels.len() - 1) as f32 * 2.0
}

/// Groupe segmenté encadré pour la barre supérieure (hauteur 30 px).
/// Retourne l'index cliqué s'il y a lieu.
pub fn topbar_segmented(
    ui: &mut Ui,
    items: &[(&str, bool, Color, &str)],
    compact: bool,
) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let labels: Vec<&str> = items.iter().map(|(l, _, _, _)| *l).collect();
    let total_w = topbar_segmented_w(&labels, compact);
    let outer = ui.allocate(vec2(total_w, 30.0));
    ui.fill(outer, 9.0, BG);
    ui.stroke(outer, 9.0, 1.0, BORDER);

    let mut x = outer.x + 3.0;
    let mut clicked = None;
    for (i, &(label, selected, accent, tip)) in items.iter().enumerate() {
        let seg_w = topbar_seg_w(label, compact);
        let seg_rect = Rect::new(x, outer.y + 3.0, seg_w, 24.0);
        let was_clicked = ui.keyed(i, |ui| {
            let id = ui.id();
            let r = ui.interact(id, seg_rect);
            let hover = ui
                .animate(
                    id,
                    0,
                    if r.hovered { 1.0 } else { 0.0 },
                    SpringKind::Snappy,
                )
                .clamp(0.0, 1.0);
            if selected {
                ui.fill(seg_rect, 6.5, alpha(accent, 48));
                ui.stroke(seg_rect, 6.5, 1.0, alpha(accent, 215));
                ui.text_in(
                    seg_rect,
                    label,
                    12.0,
                    Weight::Medium,
                    lighten(accent, 0.42),
                    Align::Center,
                );
            } else {
                if hover > 0.01 {
                    ui.fill(seg_rect, 6.5, alpha(HOVER, (hover * 210.0).round() as u8));
                }
                ui.text_in(
                    seg_rect,
                    label,
                    12.0,
                    Weight::Medium,
                    MUTED.mix(TEXT, hover * 0.85),
                    Align::Center,
                );
            }
            if ui.focus_ring_visible(id) {
                ui.stroke(seg_rect.expand(1.5), 8.0, 2.0, accent);
            }
            ui.tooltip(&r, tip);
            r.clicked
        });
        if was_clicked {
            clicked = Some(i);
        }
        x += seg_w + 2.0;
    }
    clicked
}

/// Séparateur vertical centré entre deux groupes de la barre supérieure.
pub fn topbar_sep(ui: &mut Ui) {
    let rect = ui.allocate(vec2(1.0, 30.0));
    ui.fill(
        Rect::new(rect.x, rect.y + 6.0, 1.0, 18.0),
        0.5,
        alpha(MUTED, 58),
    );
}

/// Puce cliquable (hauteur 28).
pub fn chip(ui: &mut Ui, label: &str, selected: bool, accent: Color) -> Response {
    let id = ui.id();
    let width = chip_w(label);
    let rect = ui.allocate(vec2(width, 28.0));
    let mut response = ui.interact(id, rect);
    let hover = ui.animate(
        id,
        0,
        if response.hovered { 1.0 } else { 0.0 },
        SpringKind::Snappy,
    )
    .clamp(0.0, 1.0);
    let fill = if selected {
        alpha(accent, 38)
    } else {
        CARD_HI.mix(HOVER, hover)
    };
    let stroke = if selected {
        accent
    } else {
        BORDER.mix(alpha(accent, 140), hover * 0.7)
    };
    let ink = if selected {
        lighten(accent, 0.35)
    } else {
        TEXT
    };
    ui.fill(rect, 9.0, fill);
    ui.stroke(rect, 9.0, 1.0, stroke);
    ui.text_in(rect, label, 12.5, Weight::Medium, ink, Align::Center);
    if ui.focus_ring_visible(id) {
        ui.stroke(rect.expand(2.0), 11.0, 2.0, accent);
    }
    response.changed = response.clicked;
    response
}

/// Petite puce cliquable (hauteur 24).
pub fn small_chip(ui: &mut Ui, label: &str, selected: bool, accent: Color) -> Response {
    let id = ui.id();
    let width = small_chip_w(label);
    let rect = ui.allocate(vec2(width, 24.0));
    let mut response = ui.interact(id, rect);
    let hover = ui.animate(
        id,
        0,
        if response.hovered { 1.0 } else { 0.0 },
        SpringKind::Snappy,
    )
    .clamp(0.0, 1.0);
    let fill = if selected {
        alpha(accent, 38)
    } else {
        CARD_HI.mix(HOVER, hover)
    };
    let stroke = if selected {
        alpha(accent, 200)
    } else {
        BORDER.mix(alpha(accent, 130), hover * 0.7)
    };
    let ink = if selected {
        lighten(accent, 0.35)
    } else {
        MUTED.mix(TEXT, hover * 0.6)
    };
    ui.fill(rect, 8.0, fill);
    ui.stroke(rect, 8.0, 1.0, stroke);
    ui.text_in(rect, label, 11.5, Weight::Medium, ink, Align::Center);
    if ui.focus_ring_visible(id) {
        ui.stroke(rect.expand(2.0), 10.0, 2.0, accent);
    }
    response.changed = response.clicked;
    response
}

/// Petit bouton carré texte (monter, descendre, retirer).
pub fn icon_button(ui: &mut Ui, label: &str, tint: Color) -> Response {
    let id = ui.id();
    let rect = ui.allocate(vec2(26.0, 24.0));
    let mut response = ui.interact(id, rect);
    let hover = ui.animate(
        id,
        0,
        if response.hovered { 1.0 } else { 0.0 },
        SpringKind::Snappy,
    )
    .clamp(0.0, 1.0);
    ui.fill(rect, 8.0, CARD_HI.mix(HOVER, hover));
    ui.stroke(rect, 8.0, 1.0, BORDER.mix(tint, hover * 0.5));
    ui.text_in(
        rect,
        label,
        13.0,
        Weight::Medium,
        tint.mix(TEXT, hover * 0.5),
        Align::Center,
    );
    if ui.focus_ring_visible(id) {
        ui.stroke(rect.expand(2.0), 10.0, 2.0, tint);
    }
    response.changed = response.clicked;
    response
}

/// Dessine un badge dans un rectangle explicite.
pub fn draw_badge(ui: &mut Ui, rect: Rect, label: &str, color: Color) {
    ui.fill(rect, 6.0, alpha(color, 30));
    ui.stroke(rect, 6.0, 1.0, alpha(color, 90));
    let shown = ellipsize(label, 10.5, Weight::Semibold, (rect.w - 8.0).max(0.0));
    ui.text_in(
        rect,
        &shown,
        10.5,
        Weight::Semibold,
        lighten(color, 0.2),
        Align::Center,
    );
}

/// Badge coloré (hauteur 20, placé dans le flux).
pub fn badge(ui: &mut Ui, label: &str, color: Color) -> Rect {
    let width = badge_w(label);
    let row = ui.allocate(vec2(width, 20.0));
    draw_badge(ui, row, label, color);
    row
}

/// Point coloré centré dans une allocation carrée.
pub fn dot(ui: &mut Ui, diameter: f32, color: Color) {
    let rect = ui.allocate(vec2(diameter, diameter));
    let side = diameter.min(rect.w).min(rect.h);
    ui.fill(
        Rect::from_center(rect.center(), side, side),
        side * 0.5,
        color,
    );
}

/// Interrupteur léger sans ombre portée CPU (`Shape::Shadow`), même gabarit `46×28`.
#[track_caller]
pub fn compact_toggle(ui: &mut Ui<'_>, value: bool) -> Option<bool> {
    const W: f32 = 46.0;
    const H: f32 = 28.0;
    let id = ui.id();
    let rect = ui.allocate(vec2(W, 32.0));
    let response = ui.interact(id, rect);
    let next = if response.clicked { !value } else { value };
    let on = ui.animate(id, 0, if next { 1.0 } else { 0.0 }, SpringKind::Snappy);
    let t = on.clamp(0.0, 1.0);
    let track = Rect::new(rect.x, rect.center().y - H * 0.5, W, H);
    ui.fill(track, H * 0.5, HOVER.mix(ACCENT, t));
    ui.stroke(track, H * 0.5, 1.0, BORDER);

    let knob_d = H - 6.0;
    let travel = W - 6.0 - knob_d;
    let knob = Rect::new(track.x + 3.0 + travel * t, track.y + 3.0, knob_d, knob_d);
    ui.fill(knob, knob_d * 0.5, Color::WHITE.mix(ON_ACCENT, t));
    if ui.focus_ring_visible(id) {
        ui.stroke(track.expand(3.0), H * 0.5 + 3.0, 2.0, ACCENT);
    }
    response.clicked.then_some(next)
}

// ---------------------------------------------------------------- Logo

/// Petite icône vectorielle assortie à la DA DFW (fond obsidian, bordure cyan-acier,
/// cône bleu->cyan, onde interne blanche et double branche de routage cyan).
pub fn logo(ui: &mut Ui, size: f32) {
    let rect = ui.allocate(vec2(size, size));
    let r = size * 0.25;
    ui.fill(rect, r, Color::hex(0x0E1523));
    ui.stroke(rect, r, (size * 0.045).max(1.2), Color::hex(0x205372));

    let p = |u: f32, v: f32| vec2(rect.x + rect.w * u, rect.y + rect.h * v);

    // Bloc arrière moteur
    ui.fill(
        Rect::new(
            rect.x + rect.w * 0.18,
            rect.y + rect.h * 0.38,
            rect.w * 0.115,
            rect.h * 0.24,
        ),
        size * 0.03,
        Color::hex(0x3B60E8),
    );
    // Pavillon acoustique bleu -> cyan
    ui.push(Shape::Polygon {
        points: vec![p(0.32, 0.38), p(0.49, 0.23), p(0.49, 0.77), p(0.32, 0.62)],
        paint: Paint::diagonal(
            Color::hex(0x1BC6EE),
            Color::hex(0x1A84EA),
            Color::hex(0x3B60E8),
        ),
    });

    let arc_pts = |radius: f32, a0: f32, a1: f32| -> Vec<Vec2> {
        let steps = 10;
        (0..=steps)
            .map(|i| {
                let a = a0 + (a1 - a0) * (i as f32 / steps as f32);
                p(0.45 + radius * a.cos(), 0.50 + radius * a.sin())
            })
            .collect()
    };

    // Onde interne blanche
    ui.push(Shape::Path {
        lines: vec![arc_pts(0.17, -0.68, 0.68)],
        width: (size * 0.072).max(1.6),
        color: Color::hex(0xF6F8FB),
    });
    // Onde externe scindée en deux branches (multi-sorties)
    ui.push(Shape::Path {
        lines: vec![
            arc_pts(0.31, -0.83, -0.25),
            arc_pts(0.31, 0.25, 0.83),
        ],
        width: (size * 0.072).max(1.6),
        color: Color::hex(0x1FD0F2),
    });
}

// ---------------------------------------------------------------- Mesures

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    a.mix(b, t.clamp(0.0, 1.0))
}

/// Couleur d'un niveau (dBFS) : accent -> vert -> ambre -> rouge.
pub fn level_color(db: f32, accent: Color) -> Color {
    if db <= -24.0 {
        lerp_color(accent, OK, ((db + 60.0) / 36.0).clamp(0.0, 1.0) * 0.7)
    } else if db <= -9.0 {
        lerp_color(OK, WARN, ((db + 24.0) / 15.0).clamp(0.0, 1.0))
    } else if db <= -1.0 {
        lerp_color(WARN, DANGER, ((db + 9.0) / 8.0).clamp(0.0, 1.0))
    } else {
        DANGER
    }
}

fn db_to_frac(db: f32) -> f32 {
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Petit VU-mètre horizontal (crête lissée) sans texte.
pub fn mini_meter(ui: &mut Ui, peak: f32, accent: Color, width: f32, height: f32) {
    let rect = ui.allocate(vec2(width.max(10.0), height));
    ui.fill(rect, 2.0, Color::hex(0x1C232F));
    let peak = peak.max(0.0);
    let db = 20.0 * peak.max(1e-6).log10();
    let frac = db_to_frac(db);
    if frac > 0.0 {
        let fill = Rect::new(rect.x, rect.y, rect.w * frac, rect.h);
        ui.fill(fill, 2.0, level_color(db, accent));
    }
}

/// VU-mètre principal avec valeur en dBFS et témoin d'écrêtage.
pub fn peak_meter(ui: &mut Ui, peak: f32, accent: Color, height: f32) {
    let avail = ui.available_width();
    let label_w = 74.0;
    let meter_w = (avail - label_w - 10.0).max(60.0);
    let rect = ui.allocate(vec2(avail, height));
    let meter = Rect::new(rect.x, rect.y, meter_w, height);
    ui.fill(meter, 4.0, Color::hex(0x1C232F));

    // Graduations -24 / -12 / -6 dBFS.
    for db in [-24.0f32, -12.0, -6.0] {
        let x = meter.x + meter.w * db_to_frac(db);
        ui.fill(
            Rect::new(x - 0.5, meter.y + 1.0, 1.0, (meter.h - 2.0).max(1.0)),
            0.0,
            alpha(BG, 150),
        );
    }

    let peak = peak.max(0.0);
    let db = 20.0 * peak.max(1e-6).log10();
    let frac = db_to_frac(db);
    if frac > 0.002 {
        let fill_w = meter.w * frac;
        let segments = 48;
        for i in 0..segments {
            let t0 = i as f32 / segments as f32;
            let t1 = (i + 1) as f32 / segments as f32;
            if t0 >= frac {
                break;
            }
            let x0 = meter.x + fill_w.min(t0 * meter.w) + 0.5;
            let x1 = meter.x + fill_w.min(t1 * meter.w);
            if x1 - x0 > 0.2 {
                let db_at = -60.0 + 60.0 * t0;
                ui.fill(
                    Rect::new(x0, meter.y + 1.0, x1 - x0, (meter.h - 2.0).max(1.0)),
                    0.0,
                    level_color(db_at, accent),
                );
            }
        }
    }

    let lx = meter.right() + 10.0;
    let label_rect = Rect::new(lx, rect.y, label_w, height);
    if peak >= 0.999 {
        ui.text_in(label_rect, "ÉCRÊTE", 11.5, Weight::Medium, DANGER, Align::Left);
    } else if peak <= 1e-4 {
        ui.text_in(label_rect, "−∞ dB", 11.5, Weight::Medium, DIM, Align::Left);
    } else {
        let txt = format!("{:.1} dB", db).replace('.', ",");
        let col = if db > -6.0 { WARN } else { MUTED };
        ui.text_in(label_rect, &txt, 11.5, Weight::Medium, col, Align::Left);
    }
}

// ---------------------------------------------------------------- Graphe EQ

pub fn fmt_hz_short(v: f32) -> String {
    if v >= 1000.0 {
        let k = v / 1000.0;
        if (k - k.round()).abs() < 0.05 {
            format!("{:.0}k", k)
        } else {
            format!("{:.1}k", k).replace('.', ",")
        }
    } else {
        format!("{:.0}", v)
    }
}

/// Courbe de réponse complète de la sortie (passe-haut, EQ 5 bandes, passe-bas).
pub fn eq_graph(ui: &mut Ui, params: &ChainParams, accent: Color, height: f32) -> Response {
    let id = ui.id();
    let width = ui.available_width();
    let rect = ui.allocate(vec2(width, height));
    let resp = ui.sense(id, rect);
    ui.fill(rect, 10.0, Color::hex(0x080B10));
    ui.stroke(rect, 10.0, 1.0, BORDER);

    let plot = Rect::new(
        rect.x + 42.0,
        rect.y + 14.0,
        rect.w - 56.0,
        rect.h - 36.0,
    );
    if plot.w < 40.0 || plot.h < 30.0 {
        return resp;
    }

    let db_min = -24.0f32;
    let db_max = 24.0f32;
    let f_min = 20.0f32;
    let f_max = 20_000.0f32;
    let fy = |db: f32| {
        plot.bottom() - ((db.clamp(db_min, db_max) - db_min) / (db_max - db_min)) * plot.h
    };
    let fx = |f: f32| {
        plot.x
            + ((f.clamp(f_min, f_max).log10() - f_min.log10()) / (f_max.log10() - f_min.log10()))
                * plot.w
    };

    // Grille horizontale (dB).
    for (db, label) in [
        (24.0f32, "+24"),
        (12.0, "+12"),
        (0.0, "0"),
        (-12.0, "−12"),
        (-24.0, "−24"),
    ] {
        let y = fy(db);
        let color = if db == 0.0 {
            Color::hex(0x3B485C)
        } else {
            Color::hex(0x181F2A)
        };
        ui.fill(Rect::new(plot.x, y - 0.5, plot.w, 1.0), 0.0, color);
        ui.text_in(
            Rect::new(rect.x + 8.0, y - 6.0, 32.0, 12.0),
            label,
            9.5,
            Weight::Regular,
            DIM,
            Align::Left,
        );
    }

    // Grille verticale (fréquences).
    for (f, label) in [
        (50.0f32, "50"),
        (100.0, "100"),
        (200.0, "200"),
        (500.0, "500"),
        (1_000.0, "1k"),
        (2_000.0, "2k"),
        (5_000.0, "5k"),
        (10_000.0, "10k"),
    ] {
        let x = fx(f);
        ui.fill(
            Rect::new(x - 0.5, plot.y, 1.0, plot.h),
            0.0,
            Color::hex(0x151B25),
        );
        ui.text_in(
            Rect::new(x - 16.0, plot.bottom() + 4.0, 32.0, 12.0),
            label,
            9.5,
            Weight::Regular,
            DIM,
            Align::Center,
        );
    }

    // Fréquences de coupure.
    if params.hpf_on {
        let x = fx(params.hpf_hz);
        ui.fill(Rect::new(x - 0.5, plot.y, 1.0, plot.h), 0.0, alpha(WARN, 170));
        let lx = (x + 5.0).min(plot.right() - 56.0);
        ui.text_in(
            Rect::new(lx, plot.bottom() - 14.0, 55.0, 12.0),
            &format!("HPF {}", fmt_hz_short(params.hpf_hz)),
            9.5,
            Weight::Medium,
            WARN,
            Align::Left,
        );
    }
    if params.lpf_on {
        let x = fx(params.lpf_hz);
        ui.fill(
            Rect::new(x - 0.5, plot.y, 1.0, plot.h),
            0.0,
            alpha(VIOLET, 190),
        );
        let align_left = x < plot.x + 70.0;
        let lx = if align_left { x + 5.0 } else { x - 60.0 };
        ui.text_in(
            Rect::new(lx, plot.bottom() - 28.0, 55.0, 12.0),
            &format!("LPF {}", fmt_hz_short(params.lpf_hz)),
            9.5,
            Weight::Medium,
            lighten(VIOLET, 0.2),
            if align_left { Align::Left } else { Align::Right },
        );
    }
    if params.notch_on {
        let x = fx(params.notch_hz);
        ui.fill(
            Rect::new(x - 0.5, plot.y, 1.0, plot.h),
            0.0,
            alpha(DANGER, 190),
        );
        let align_left = x < plot.right() - 78.0;
        let lx = if align_left { x + 5.0 } else { x - 75.0 };
        ui.text_in(
            Rect::new(lx, plot.y + 4.0, 72.0, 12.0),
            &format!("Notch {}", fmt_hz_short(params.notch_hz)),
            9.5,
            Weight::Medium,
            lighten(DANGER, 0.15),
            if align_left { Align::Left } else { Align::Right },
        );
    }

    // Courbe cachée + aire par bandes verticales O(1) (remplace le polygone 322 sommets O(px*N)).
    let curve = cached_response_curve(params, crate::hub::SAMPLE_RATE);
    let pts: Vec<Vec2> = curve.iter().map(|(f, db)| vec2(fx(*f), fy(*db))).collect();
    let y0 = fy(0.0);
    if pts.len() >= 2 {
        let fill_col = alpha(accent, 42);
        for seg in pts.windows(2) {
            let (p0, p1) = (seg[0], seg[1]);
            let x = p0.x;
            let w = (p1.x - p0.x + 0.6).max(1.0);
            let ym = (p0.y + p1.y) * 0.5;
            let (top, h) = if ym < y0 {
                (ym, y0 - ym)
            } else {
                (y0, ym - y0)
            };
            if h > 0.5 {
                ui.fill(Rect::new(x, top, w, h), 0.0, fill_col);
            }
        }
        ui.push(Shape::Path {
            lines: vec![pts],
            width: 2.3,
            color: accent,
        });
    }

    // 5 points de réglage de l'EQ.
    for (i, band) in params.bands.iter().enumerate() {
        let pos = vec2(fx(band.freq_hz), fy(band.gain_db));
        if params.eq_on {
            ui.fill(Rect::from_center(pos, 11.0, 11.0), 5.5, BG);
            ui.fill(Rect::from_center(pos, 7.6, 7.6), 3.8, accent);
        } else {
            ui.fill(Rect::from_center(pos, 6.0, 6.0), 3.0, DIM);
        }
        let ly = (pos.y - 14.0).max(plot.y + 6.0);
        ui.text_in(
            Rect::new(pos.x - 14.0, ly - 6.0, 28.0, 12.0),
            &format!("B{}", i + 1),
            9.5,
            Weight::Medium,
            if params.eq_on { TEXT } else { DIM },
            Align::Center,
        );
    }

    resp
}

// ---------------------------------------------------------------- Curseur log

/// Curseur logarithmique (fréquences) : la position est mappée sur log10.
pub fn slider_log(
    ui: &mut Ui,
    value: &mut f32,
    min: f32,
    max: f32,
    width: f32,
) -> Response {
    let min = min.max(1e-3);
    let max = max.max(min + 1e-3);
    let lo = min.log10();
    let hi = max.log10();
    let mut t = ((value.clamp(min, max).log10() - lo) / (hi - lo)).clamp(0.0, 1.0);
    let resp = Slider::new(&mut t, 0.0..=1.0).width(width).show(ui);
    if resp.changed {
        *value = 10f32.powf(lo + t * (hi - lo)).clamp(min, max);
    }
    resp
}

// ---------------------------------------------------------------- Formatage

pub fn fmt_db(v: f32) -> String {
    if v > 0.0001 {
        format!("+{:.1} dB", v).replace('.', ",")
    } else if v < -0.0001 {
        format!("{:.1} dB", v).replace('.', ",")
    } else {
        "0,0 dB".to_string()
    }
}

pub fn fmt_gain(slider_val: f32) -> String {
    match gain_to_db(output_slider_to_gain(slider_val)) {
        Some(db) => fmt_db(db),
        None => "−∞ dB".to_string(),
    }
}

pub fn fmt_master_db(slider_val: f32) -> String {
    match gain_to_db(master_slider_to_gain(slider_val)) {
        Some(db) => fmt_db(db),
        None => "−∞ dB".to_string(),
    }
}

pub fn fmt_hz(v: f32) -> String {
    if v >= 1000.0 {
        format!("{:.1} kHz", v / 1000.0).replace('.', ",")
    } else {
        format!("{:.0} Hz", v)
    }
}

pub fn fmt_ms(v: f32) -> String {
    if v < 10.0 {
        format!("{:.1} ms", v).replace('.', ",")
    } else {
        format!("{:.0} ms", v)
    }
}

/// Lignes d'un texte replié (pour calculer une hauteur de carte explicite).
pub fn wrapped_lines(s: &str, size: f32, weight: Weight, width: f32) -> usize {
    wrap(s, size, weight, width.max(1.0)).len().max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_card_and_eq_graph_render_and_cache() {
        let mut rt = Runtime::new(theme());
        let mut params = ChainParams::default();
        params.notch_on = true;
        params.notch_hz = 160.0;
        params.notch_gain_db = -14.0;
        params.notch_q = 10.0;
        let _ = rt.frame(800.0, 500.0, 1.0, 0.016, |ui| {
            fast_card(ui, |ui| {
                let _ = eq_graph(ui, &params, ACCENT, 196.0);
                let _ = compact_toggle(ui, true);
            });
        });
        let cached = cached_response_curve(&params, crate::hub::SAMPLE_RATE);
        assert!(cached.len() > 112);
        clear_ui_caches();
        assert!(TEXT_MEASURE_CACHE.with(|c| c.borrow().is_empty()));
        assert!(CARD_HEIGHT_CACHE.with(|c| c.borrow().is_empty()));
        assert!(EQ_CURVE_CACHE.with(|c| c.borrow().is_none()));
    }

    #[test]
    fn topbar_widgets_render_with_consistent_sizes() {
        let mut rt = Runtime::new(theme());
        let stream_w = topbar_segmented_w(&["Partagé", "Exclusif"], false);
        let lat_w = topbar_segmented_w(&["Basse", "Équilibré", "Stable"], false);
        let info_w = topbar_btn_w("Infos");
        let quit_w = topbar_btn_w("Quitter");
        assert!(stream_w > 110.0);
        assert!(lat_w > stream_w);
        assert!(info_w >= 60.0);
        assert!(quit_w >= 60.0);
        let _ = rt.frame(900.0, 120.0, 1.0, 0.016, |ui| {
            ui.row(|ui| {
                let _ = topbar_segmented(
                    ui,
                    &[
                        ("Partagé", true, VIOLET, "Mode partagé"),
                        ("Exclusif", false, WARN, "Mode exclusif"),
                    ],
                    false,
                );
                topbar_sep(ui);
                let _ = topbar_btn(ui, "NOAH ▾", false, OK, true);
                let _ = topbar_btn(ui, "Actualiser", false, ACCENT, false);
                let _ = topbar_btn(ui, "Infos", true, INFO, true);
                let _ = topbar_btn(ui, "Quitter", false, DANGER, true);
            });
        });
    }
}
