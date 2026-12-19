//! Composants d'interface dessinés sur mesure : puces, curseurs, VU-mètre,
//! graphe d'égalisation, logo.

use super::theme::*;
use crate::filter::{
    response_curve, ChainParams, HIGH_SHELF_HZ, LOW_SHELF_HZ, MID_PEAK_HZ,
};
use crate::hub::SAMPLE_RATE;
use egui::{
    pos2, vec2, Align2, Button, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, Mesh, Pos2,
    Rect, Response, RichText, Sense, Shape, Stroke, TextWrapMode, Ui,
};

pub fn card(accent: Color32, selected: bool) -> Frame {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(
            1.0_f32,
            if selected { alpha(accent, 190) } else { BORDER },
        ))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(16)
}

pub fn chip(ui: &mut Ui, label: impl Into<String>, selected: bool, accent: Color32) -> Response {
    let fill = if selected { alpha(accent, 38) } else { CARD_HI };
    let stroke = if selected { accent } else { BORDER };
    let text = if selected { lighten(accent, 0.35) } else { TEXT };
    ui.add(
        Button::new(RichText::new(label).size(12.5).color(text))
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, stroke))
            .corner_radius(CornerRadius::same(9))
            .min_size(vec2(0.0, 28.0))
            // Un libellé de puce ne se coupe jamais : la puce passe entière à la ligne.
            .wrap_mode(TextWrapMode::Extend),
    )
}

pub fn small_chip(ui: &mut Ui, label: impl Into<String>, selected: bool, accent: Color32) -> Response {
    let fill = if selected { alpha(accent, 38) } else { CARD_HI };
    let stroke = if selected { alpha(accent, 200) } else { BORDER };
    let text = if selected { lighten(accent, 0.35) } else { MUTED };
    ui.add(
        Button::new(RichText::new(label).size(11.5).color(text))
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, stroke))
            .corner_radius(CornerRadius::same(8))
            .min_size(vec2(0.0, 24.0))
            .wrap_mode(TextWrapMode::Extend),
    )
}

pub fn icon_button(ui: &mut Ui, label: &str, tint: Color32) -> Response {
    ui.add(
        Button::new(RichText::new(label).size(13.0).color(tint))
            .fill(CARD_HI)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(8))
            .min_size(vec2(26.0, 24.0)),
    )
}

pub fn badge(ui: &mut Ui, text: impl Into<String>, color: Color32) {
    Frame::new()
        .fill(alpha(color, 30))
        .stroke(Stroke::new(1.0_f32, alpha(color, 90)))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            // `extend` empêche le texte de se replier lettre par lettre dans une
            // rangée `horizontal_wrapped` : le badge entier passe à la ligne.
            ui.add(
                Label::new(
                    RichText::new(text)
                        .size(10.5)
                        .color(lighten(color, 0.2))
                        .strong(),
                )
                .extend(),
            );
        });
}

pub fn section_label(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .size(10.5)
            .color(DIM)
            .strong(),
    );
}

/// Interrupteur compact dessiné à la main. L'appelant bascule son état si `clicked()`.
pub fn switch(ui: &mut Ui, on: bool, accent: Color32) -> Response {
    let size = vec2(34.0, 18.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let track = Rect::from_center_size(rect.center(), vec2(32.0, 16.0));
        let fill = if on { alpha(accent, 170) } else { Color32::from_rgb(0x2A, 0x33, 0x42) };
        p.rect_filled(track, CornerRadius::same(8), fill);
        if resp.hovered() {
            p.rect_stroke(
                track,
                CornerRadius::same(8),
                Stroke::new(1.0_f32, alpha(accent, 150)),
                egui::StrokeKind::Inside,
            );
        }
        let cx = if on { track.right() - 8.0 } else { track.left() + 8.0 };
        p.circle_filled(pos2(cx, track.center().y), 6.0, if on { Color32::WHITE } else { MUTED });
    }
    resp
}

// ---------------------------------------------------------------- Curseurs

#[derive(Clone, Copy, Debug)]
pub struct SliderSpec {
    pub min: f32,
    pub max: f32,
    pub log: bool,
    pub default: f32,
}

impl SliderSpec {
    pub fn linear(min: f32, max: f32, default: f32) -> Self {
        Self {
            min,
            max,
            log: false,
            default,
        }
    }

    pub fn log(min: f32, max: f32, default: f32) -> Self {
        Self {
            min,
            max,
            log: true,
            default,
        }
    }

    fn to_frac(&self, v: f32) -> f32 {
        let v = v.clamp(self.min, self.max);
        if self.log {
            (v / self.min).ln() / (self.max / self.min).ln()
        } else {
            (v - self.min) / (self.max - self.min)
        }
    }

    fn from_frac(&self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        if self.log {
            self.min * (self.max / self.min).powf(t)
        } else {
            self.min + t * (self.max - self.min)
        }
    }
}

/// Curseur horizontal au style de l'application.
/// Clic-glisser pour régler, double-clic pour revenir à la valeur par défaut,
/// flèches gauche/droite quand le curseur a le focus.
pub fn slider(
    ui: &mut Ui,
    value: &mut f32,
    spec: SliderSpec,
    accent: Color32,
    width: f32,
    height: f32,
) -> Response {
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(vec2(width.max(40.0), height), Sense::click_and_drag());
    let pad = 8.0;
    let track_left = rect.left() + pad;
    let track_right = rect.right() - pad;
    let usable = (track_right - track_left).max(1.0);
    let old = *value;

    if enabled {
        if resp.double_clicked() {
            *value = spec.default;
        } else if resp.is_pointer_button_down_on() {
            if let Some(pos) = ui.ctx().pointer_interact_pos() {
                let t = ((pos.x - track_left) / usable).clamp(0.0, 1.0);
                *value = spec.from_frac(t);
            }
        } else if resp.has_focus() {
            let (left, right) = ui.input(|i| {
                (i.key_pressed(egui::Key::ArrowLeft), i.key_pressed(egui::Key::ArrowRight))
            });
            if left || right {
                let mut t = spec.to_frac(*value);
                t = (t + if right { 0.01 } else { -0.01 }).clamp(0.0, 1.0);
                *value = spec.from_frac(t);
            }
        }
    }
    *value = value.clamp(spec.min, spec.max);

    let resp = if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    };

    if ui.is_rect_visible(rect) {
        let p = ui.painter_at(rect);
        let cy = rect.center().y;
        let rail = Rect::from_min_max(pos2(track_left, cy - 3.0), pos2(track_right, cy + 3.0));
        p.rect_filled(rail, CornerRadius::same(3), Color32::from_rgb(0x27, 0x30, 0x3E));

        // Repère de valeur par défaut.
        let td = spec.to_frac(spec.default).clamp(0.0, 1.0);
        let dx = track_left + td * usable;
        p.line_segment(
            [pos2(dx, cy + 6.0), pos2(dx, cy + 9.0)],
            Stroke::new(1.0_f32, alpha(MUTED, 120)),
        );

        let t = spec.to_frac(*value).clamp(0.0, 1.0);
        let kx = track_left + t * usable;
        let fill_color = if enabled { accent } else { DIM };
        if t > 0.001 {
            let filled = Rect::from_min_max(pos2(track_left, cy - 3.0), pos2(kx, cy + 3.0));
            p.rect_filled(filled, CornerRadius::same(3), fill_color);
        }
        let active = resp.is_pointer_button_down_on() || resp.hovered() || resp.has_focus();
        if enabled && resp.hovered() {
            p.circle_filled(pos2(kx, cy), 11.0, alpha(accent, 36));
        }
        let knob_fill = if !enabled {
            CARD_HI
        } else if active {
            Color32::WHITE
        } else {
            Color32::from_rgb(0xE4, 0xE9, 0xF1)
        };
        p.circle_filled(pos2(kx, cy), 7.0, knob_fill);
        p.circle_stroke(
            pos2(kx, cy),
            7.0,
            Stroke::new(2.0_f32, if active { Color32::WHITE } else { fill_color }),
        );
    }
    let _ = old;
    resp
}

/// Barre de progression cliquable/glissable pour la lecture d'un fichier.
/// Retourne `(preview, commit)` : `preview` pendant le glissement, `commit`
/// au relâchement (ou au clic).
pub fn seek_bar(
    ui: &mut Ui,
    frac: f64,
    accent: Color32,
    height: f32,
) -> (Response, Option<f64>, Option<f64>) {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::click_and_drag());
    let pad = 7.0;
    let left = rect.left() + pad;
    let right = rect.right() - pad;
    let usable = (right - left).max(1.0);
    let frac_at = |x: f32| (((x - left) / usable) as f64).clamp(0.0, 1.0);

    let pointer_down = resp.is_pointer_button_down_on();
    let pointer_frac = ui
        .ctx()
        .pointer_interact_pos()
        .map(|pos| frac_at(pos.x));
    let preview = if pointer_down { pointer_frac } else { None };
    let commit = if resp.drag_stopped() || resp.clicked() {
        pointer_frac
    } else {
        None
    };

    let show = (preview.unwrap_or(frac).clamp(0.0, 1.0)) as f32;
    if ui.is_rect_visible(rect) {
        let p = ui.painter_at(rect);
        let cy = rect.center().y;
        let rail = Rect::from_min_max(pos2(left, cy - 3.0), pos2(right, cy + 3.0));
        p.rect_filled(rail, CornerRadius::same(3), Color32::from_rgb(0x27, 0x30, 0x3E));
        let kx = left + show * usable;
        if show > 0.0005 {
            p.rect_filled(
                Rect::from_min_max(pos2(left, cy - 3.0), pos2(kx, cy + 3.0)),
                CornerRadius::same(3),
                accent,
            );
        }
        if resp.hovered() || pointer_down {
            p.circle_filled(pos2(kx, cy), 10.0, alpha(accent, 40));
        }
        p.circle_filled(pos2(kx, cy), 6.0, Color32::WHITE);
        p.circle_stroke(pos2(kx, cy), 6.0, Stroke::new(2.0_f32, accent));
    }
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    (resp, preview, commit)
}

// ---------------------------------------------------------------- Mesures

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// Couleur d'un niveau (dBFS) : accent -> vert -> ambre -> rouge.
pub fn level_color(db: f32, accent: Color32) -> Color32 {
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
pub fn mini_meter(ui: &mut Ui, peak: f32, accent: Color32, width: f32, height: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width.max(10.0), height), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(0x1C, 0x23, 0x2F));
    let peak = peak.max(0.0);
    let db = 20.0 * peak.max(1e-6).log10();
    let frac = db_to_frac(db);
    if frac > 0.0 {
        let fill = Rect::from_min_max(rect.min, pos2(rect.left() + rect.width() * frac, rect.bottom()));
        let c = level_color(db, accent);
        p.rect_filled(fill, CornerRadius::same(2), c);
    }
}

/// VU-mètre principal avec valeur en dBFS et témoin d'écrêtage.
pub fn peak_meter(ui: &mut Ui, peak: f32, accent: Color32, height: f32) {
    let avail = ui.available_width();
    let label_w = 74.0;
    let meter_w = (avail - label_w - 10.0).max(60.0);
    let (rect, _) = ui.allocate_exact_size(vec2(avail, height), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter_at(rect);
    let meter = Rect::from_min_max(rect.min, pos2(rect.left() + meter_w, rect.bottom()));
    p.rect_filled(meter, CornerRadius::same(4), Color32::from_rgb(0x1C, 0x23, 0x2F));

    // Graduations -60 / -24 / -12 / -6 / 0 dBFS.
    for db in [-24.0f32, -12.0, -6.0] {
        let x = meter.left() + meter.width() * db_to_frac(db);
        p.line_segment(
            [pos2(x, meter.top() + 1.0), pos2(x, meter.bottom() - 1.0)],
            Stroke::new(1.0_f32, alpha(BG, 150)),
        );
    }

    let peak = peak.max(0.0);
    let db = 20.0 * peak.max(1e-6).log10();
    let frac = db_to_frac(db);
    if frac > 0.002 {
        // Dégradé par petits segments pour refléter les zones de niveau.
        let fill_w = meter.width() * frac;
        let segments = 48;
        for i in 0..segments {
            let t0 = i as f32 / segments as f32;
            let t1 = (i + 1) as f32 / segments as f32;
            if t0 >= frac {
                break;
            }
            let seg = Rect::from_min_max(
                pos2(meter.left() + fill_w.min(t0 * meter.width()) + 0.5, meter.top() + 1.0),
                pos2(meter.left() + fill_w.min(t1 * meter.width()), meter.bottom() - 1.0),
            );
            if seg.width() > 0.2 {
                let db_at = -60.0 + 60.0 * t0;
                p.rect_filled(seg, CornerRadius::ZERO, level_color(db_at, accent));
            }
        }
    }

    // Étiquette à droite.
    let lx = meter.right() + 10.0;
    if peak >= 0.999 {
        p.text(
            pos2(lx, rect.center().y),
            Align2::LEFT_CENTER,
            "ÉCRÊTE",
            FontId::proportional(11.5),
            DANGER,
        );
    } else if peak <= 1e-4 {
        p.text(
            pos2(lx, rect.center().y),
            Align2::LEFT_CENTER,
            "−∞ dB",
            FontId::proportional(11.5),
            DIM,
        );
    } else {
        p.text(
            pos2(lx, rect.center().y),
            Align2::LEFT_CENTER,
            format!("{:.1} dB", db).replace('.', ","),
            FontId::proportional(11.5),
            if db > -6.0 { WARN } else { MUTED },
        );
    }
}

// ---------------------------------------------------------------- Graphe EQ

fn fmt_hz_short(v: f32) -> String {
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

/// Courbe de réponse complète de la sortie (passe-haut, EQ 3 bandes, passe-bas).
pub fn eq_graph(ui: &mut Ui, params: &ChainParams, accent: Color32, height: f32) -> Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(10), Color32::from_rgb(0x08, 0x0B, 0x10));
    p.rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(1.0_f32, BORDER),
        egui::StrokeKind::Inside,
    );

    let plot = Rect::from_min_max(
        pos2(rect.left() + 42.0, rect.top() + 14.0),
        pos2(rect.right() - 14.0, rect.bottom() - 22.0),
    );
    if plot.width() < 40.0 || plot.height() < 30.0 {
        return resp;
    }

    let db_min = -24.0f32;
    let db_max = 24.0f32;
    let f_min = 20.0f32;
    let f_max = 20_000.0f32;
    let fy = |db: f32| {
        plot.bottom()
            - ((db.clamp(db_min, db_max) - db_min) / (db_max - db_min)) * plot.height()
    };
    let fx = |f: f32| {
        plot.left()
            + ((f.clamp(f_min, f_max).log10() - f_min.log10()) / (f_max.log10() - f_min.log10()))
                * plot.width()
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
            Color32::from_rgb(0x3B, 0x48, 0x5C)
        } else {
            Color32::from_rgb(0x18, 0x1F, 0x2A)
        };
        p.line_segment([pos2(plot.left(), y), pos2(plot.right(), y)], Stroke::new(1.0_f32, color));
        p.text(
            pos2(rect.left() + 8.0, y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(9.5),
            DIM,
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
        p.line_segment(
            [pos2(x, plot.top()), pos2(x, plot.bottom())],
            Stroke::new(1.0_f32, Color32::from_rgb(0x15, 0x1B, 0x25)),
        );
        p.text(
            pos2(x, plot.bottom() + 10.0),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(9.5),
            DIM,
        );
    }

    // Fréquences de coupure.
    if params.hpf_on {
        let x = fx(params.hpf_hz);
        p.line_segment(
            [pos2(x, plot.top()), pos2(x, plot.bottom())],
            Stroke::new(1.0_f32, alpha(WARN, 170)),
        );
        p.text(
            pos2(x + 5.0, plot.bottom() - 8.0),
            Align2::LEFT_CENTER,
            format!("HPF {}", fmt_hz_short(params.hpf_hz)),
            FontId::proportional(9.5),
            WARN,
        );
    }
    if params.lpf_on {
        let x = fx(params.lpf_hz);
        p.line_segment(
            [pos2(x, plot.top()), pos2(x, plot.bottom())],
            Stroke::new(1.0_f32, alpha(VIOLET, 190)),
        );
        p.text(
            pos2(x - 5.0, plot.bottom() - 8.0),
            Align2::RIGHT_CENTER,
            format!("LPF {}", fmt_hz_short(params.lpf_hz)),
            FontId::proportional(9.5),
            lighten(VIOLET, 0.2),
        );
    }

    // Courbe + aire entre la courbe et la ligne 0 dB.
    let curve = response_curve(params, SAMPLE_RATE as f32, 180);
    let pts: Vec<Pos2> = curve
        .iter()
        .map(|(f, db)| pos2(fx(*f), fy(*db)))
        .collect();
    let y0 = fy(0.0);
    let mut mesh = Mesh::default();
    let fill = alpha(accent, 46);
    for w in pts.windows(2) {
        if (w[0].y - y0).abs() < 0.05 && (w[1].y - y0).abs() < 0.05 {
            continue;
        }
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(pos2(w[0].x, y0), fill);
        mesh.colored_vertex(w[0], fill);
        mesh.colored_vertex(w[1], fill);
        mesh.colored_vertex(pos2(w[1].x, y0), fill);
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    p.add(Shape::mesh(mesh));
    p.add(Shape::line(pts.clone(), Stroke::new(7.0_f32, alpha(accent, 26))));
    p.add(Shape::line(pts, Stroke::new(2.2_f32, accent)));

    // Points de réglage de l'EQ.
    let point = |freq: f32, db: f32, on: bool, label: &str| {
        let pos = pos2(fx(freq), fy(db));
        if on {
            p.circle_filled(pos, 5.5, BG);
            p.circle_filled(pos, 3.8, accent);
        } else {
            p.circle_filled(pos, 3.0, DIM);
        }
        let color = if on { TEXT } else { DIM };
        let ly = (pos.y - 15.0).max(plot.top() + 6.0);
        p.text(
            pos2(pos.x, ly),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(10.0),
            color,
        );
    };
    point(LOW_SHELF_HZ, params.low_gain_db, params.eq_on, "Grave");
    point(MID_PEAK_HZ, params.mid_gain_db, params.eq_on, "Médium");
    point(HIGH_SHELF_HZ, params.high_gain_db, params.eq_on, "Aigu");

    resp
}

// ---------------------------------------------------------------- Logo

/// Petite icône vectorielle : carré arrondi sombre, barres d'onde accent.
pub fn logo(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(10), Color32::from_rgb(0x12, 0x2A, 0x33));
    p.rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(1.0_f32, alpha(ACCENT, 140)),
        egui::StrokeKind::Inside,
    );
    let bars: [(f32, f32, Color32); 4] = [
        (0.24, 0.34, ACCENT),
        (0.41, 0.62, ACCENT),
        (0.58, 0.46, VIOLET),
        (0.75, 0.28, VIOLET),
    ];
    for (fx, fh, color) in bars {
        let cx = rect.left() + rect.width() * fx;
        let h = rect.height() * fh;
        let bar = Rect::from_center_size(pos2(cx, rect.center().y), vec2(rect.width() * 0.085, h));
        p.rect_filled(bar, CornerRadius::same(2), color);
    }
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

pub fn fmt_gain(gain: f32) -> String {
    if gain <= 0.0005 {
        "−∞ dB".to_string()
    } else {
        fmt_db(20.0 * gain.log10())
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

pub fn fmt_time(frames: u64) -> String {
    let secs = frames / SAMPLE_RATE as u64;
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
