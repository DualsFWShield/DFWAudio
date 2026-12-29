//! Filtres biquad (RBJ Audio EQ Cookbook) et chaîne stéréo par sortie.
//!
//! La chaîne est : passe-haut (12/24 dB/oct) -> EQ 5 bandes -> passe-bas (12/24 dB/oct).
//! Les coefficients sont recalculés uniquement lorsque les réglages changent.

use serde::{Deserialize, Serialize};
use std::f32::consts::PI;

pub const INTERNAL_SR: u32 = 48_000;
pub const HPF_MIN_HZ: f32 = 20.0;
pub const HPF_MAX_HZ: f32 = 2_000.0;
pub const LPF_MIN_HZ: f32 = 20.0;
pub const LPF_MAX_HZ: f32 = 20_000.0;
pub const EQ_MIN_DB: f32 = -12.0;
pub const EQ_MAX_DB: f32 = 12.0;
pub const EQ_MIN_HZ: f32 = 20.0;
pub const EQ_MAX_HZ: f32 = 20_000.0;
pub const EQ_MIN_Q: f32 = 0.25;
pub const EQ_MAX_Q: f32 = 10.0;
pub const NOTCH_MIN_HZ: f32 = 30.0;
pub const NOTCH_MAX_HZ: f32 = 1_500.0;
pub const NOTCH_MIN_DB: f32 = -24.0;
pub const NOTCH_MAX_DB: f32 = 0.0;
pub const NOTCH_MIN_Q: f32 = 1.0;
pub const NOTCH_MAX_Q: f32 = 20.0;
pub const DEFAULT_NOTCH_HZ: f32 = 140.0;
pub const DEFAULT_NOTCH_DB: f32 = -12.0;
pub const DEFAULT_NOTCH_Q: f32 = 8.0;
pub const FILTER_Q: f32 = 0.707_106_77;
pub const EQ_BANDS: usize = 5;

pub const DEFAULT_BAND_FREQS: [f32; EQ_BANDS] = [80.0, 250.0, 1_000.0, 4_000.0, 10_000.0];
pub const DEFAULT_BAND_QS: [f32; EQ_BANDS] = [FILTER_Q, 1.0, 1.0, 1.0, FILTER_Q];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterSlope {
    /// 12 dB/oct (1 étage biquad Butterworth).
    #[default]
    Db12,
    /// 24 dB/oct (2 étages biquad Butterworth en cascade = Linkwitz-Riley LR4).
    Db24,
}

impl FilterSlope {
    pub fn label(self) -> &'static str {
        match self {
            FilterSlope::Db12 => "12 dB/oct",
            FilterSlope::Db24 => "24 dB/oct",
        }
    }

    pub fn from_u8(v: u8) -> Self {
        if v == 1 {
            FilterSlope::Db24
        } else {
            FilterSlope::Db12
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            FilterSlope::Db12 => 0,
            FilterSlope::Db24 => 1,
        }
    }
}

/// Une bande d'égalisation paramétrique (bande 0 = low-shelf, 1..=3 = cloche, 4 = high-shelf).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EqBand {
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: f32,
}

impl EqBand {
    pub fn clamp(self) -> Self {
        Self {
            freq_hz: if self.freq_hz.is_finite() {
                self.freq_hz.clamp(EQ_MIN_HZ, EQ_MAX_HZ)
            } else {
                1_000.0
            },
            gain_db: if self.gain_db.is_finite() {
                self.gain_db.clamp(EQ_MIN_DB, EQ_MAX_DB)
            } else {
                0.0
            },
            q: if self.q.is_finite() {
                self.q.clamp(EQ_MIN_Q, EQ_MAX_Q)
            } else {
                1.0
            },
        }
    }
}

pub fn default_eq_bands() -> [EqBand; EQ_BANDS] {
    [
        EqBand {
            freq_hz: DEFAULT_BAND_FREQS[0],
            gain_db: 0.0,
            q: DEFAULT_BAND_QS[0],
        },
        EqBand {
            freq_hz: DEFAULT_BAND_FREQS[1],
            gain_db: 0.0,
            q: DEFAULT_BAND_QS[1],
        },
        EqBand {
            freq_hz: DEFAULT_BAND_FREQS[2],
            gain_db: 0.0,
            q: DEFAULT_BAND_QS[2],
        },
        EqBand {
            freq_hz: DEFAULT_BAND_FREQS[3],
            gain_db: 0.0,
            q: DEFAULT_BAND_QS[3],
        },
        EqBand {
            freq_hz: DEFAULT_BAND_FREQS[4],
            gain_db: 0.0,
            q: DEFAULT_BAND_QS[4],
        },
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqPreset {
    Flat,
    BassBoost,
    SubBass,
    Soundbar,
    AntiVibration,
    Subwoofer,
    GamingFps,
    Cinema,
    VoiceClarity,
    HiFi,
    Rock,
    PopElectro,
    Loudness,
    Night,
    AntiFatigue,
}

impl EqPreset {
    pub const ALL: [EqPreset; 15] = [
        EqPreset::Flat,
        EqPreset::BassBoost,
        EqPreset::SubBass,
        EqPreset::Soundbar,
        EqPreset::AntiVibration,
        EqPreset::Subwoofer,
        EqPreset::GamingFps,
        EqPreset::Cinema,
        EqPreset::VoiceClarity,
        EqPreset::HiFi,
        EqPreset::Rock,
        EqPreset::PopElectro,
        EqPreset::Loudness,
        EqPreset::Night,
        EqPreset::AntiFatigue,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EqPreset::Flat => "À plat",
            EqPreset::BassBoost => "Bass Booster",
            EqPreset::SubBass => "Basses profondes",
            EqPreset::Soundbar => "Barre de son",
            EqPreset::AntiVibration => "Anti-vibration",
            EqPreset::Subwoofer => "Caisson",
            EqPreset::GamingFps => "Gaming / FPS",
            EqPreset::Cinema => "Cinéma",
            EqPreset::VoiceClarity => "Voix / Podcast",
            EqPreset::HiFi => "Hi-Fi / Studio",
            EqPreset::Rock => "Rock",
            EqPreset::PopElectro => "Pop / Électro",
            EqPreset::Loudness => "Loudness",
            EqPreset::Night => "Nuit",
            EqPreset::AntiFatigue => "Anti-fatigue",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            EqPreset::Flat => "Neutralise les 5 bandes d'égalisation (0 dB).",
            EqPreset::BassBoost => "Renforce les basses et le punch sans écraser les voix.",
            EqPreset::SubBass => "Met l'accent sur l'infra-grave (55–180 Hz) avec douceur en haut.",
            EqPreset::Soundbar => "Optimise une barre de son : coupe le boum sous 55 Hz et clarifie les dialogues.",
            EqPreset::AntiVibration => "Réduit fortement les vibrations/résonances de meuble et châssis (HPF 68 Hz + creux 175 Hz).",
            EqPreset::Subwoofer => "Courbe dédiée caisson de basses (filtrage aigu et renfort grave).",
            EqPreset::GamingFps => "Allège le grave boomy et met en avant pas, rechargements et spatialisation.",
            EqPreset::Cinema => "Grave ample et dialogues/effets brillants façon salle de cinéma.",
            EqPreset::VoiceClarity => "Éclaircit voix, podcasts et appels Discord en nettoyant le bas-médium.",
            EqPreset::HiFi => "Correction musicale subtile, transparente et équilibrée.",
            EqPreset::Rock => "Plus de corps sur la basse/grosse caisse et de présence sur les guitares.",
            EqPreset::PopElectro => "Courbe en V moderne : grave percutant et aigus cristallins.",
            EqPreset::Loudness => "Compense la perte physiologique de grave/aigu à faible volume.",
            EqPreset::Night => "Coupe les basses envahissantes et adoucit les pics pour écouter tard.",
            EqPreset::AntiFatigue => "Adoucit les hauts-médiums agressifs (2,5–10 kHz) pour de longues sessions.",
        }
    }

    pub fn bands(self) -> [EqBand; EQ_BANDS] {
        let mk = |f: f32, g: f32, q: f32| EqBand {
            freq_hz: f,
            gain_db: g,
            q,
        };
        match self {
            EqPreset::Flat => default_eq_bands(),
            EqPreset::BassBoost => [
                mk(85.0, 5.5, FILTER_Q),
                mk(180.0, 3.0, 1.1),
                mk(1_000.0, 0.0, 1.0),
                mk(3_800.0, -0.5, 1.0),
                mk(10_000.0, 1.0, FILTER_Q),
            ],
            EqPreset::SubBass => [
                mk(60.0, 7.5, FILTER_Q),
                mk(130.0, 3.5, 1.4),
                mk(900.0, -0.5, 1.0),
                mk(3_500.0, 0.5, 1.0),
                mk(9_500.0, 1.5, FILTER_Q),
            ],
            EqPreset::Soundbar => [
                mk(85.0, 1.5, FILTER_Q),
                mk(200.0, -2.5, 1.8),
                mk(1_200.0, 1.0, 1.2),
                mk(3_800.0, 2.5, 1.1),
                mk(10_000.0, 1.5, FILTER_Q),
            ],
            EqPreset::AntiVibration => [
                mk(95.0, -1.5, FILTER_Q),
                mk(175.0, -4.0, 2.2),
                mk(1_000.0, 0.5, 1.0),
                mk(3_500.0, 2.0, 1.2),
                mk(10_000.0, 0.5, FILTER_Q),
            ],
            EqPreset::Subwoofer => [
                mk(65.0, 4.0, FILTER_Q),
                mk(180.0, 0.0, 1.2),
                mk(800.0, -3.5, 1.0),
                mk(3_000.0, -6.0, 1.0),
                mk(9_000.0, -6.0, FILTER_Q),
            ],
            EqPreset::GamingFps => [
                mk(80.0, -3.0, FILTER_Q),
                mk(220.0, -1.5, 1.4),
                mk(1_600.0, 2.5, 1.2),
                mk(4_200.0, 4.5, 1.3),
                mk(10_000.0, 2.0, FILTER_Q),
            ],
            EqPreset::Cinema => [
                mk(75.0, 4.5, FILTER_Q),
                mk(220.0, 1.5, 1.1),
                mk(1_000.0, -0.5, 1.0),
                mk(3_600.0, 2.5, 1.1),
                mk(10_500.0, 3.0, FILTER_Q),
            ],
            EqPreset::VoiceClarity => [
                mk(90.0, -4.0, FILTER_Q),
                mk(240.0, -1.5, 1.3),
                mk(1_400.0, 2.5, 1.2),
                mk(3_500.0, 4.0, 1.3),
                mk(9_500.0, 1.5, FILTER_Q),
            ],
            EqPreset::HiFi => [
                mk(75.0, 1.5, FILTER_Q),
                mk(240.0, -0.5, 1.2),
                mk(1_000.0, 0.0, 1.0),
                mk(4_200.0, 1.0, 1.2),
                mk(12_000.0, 1.5, FILTER_Q),
            ],
            EqPreset::Rock => [
                mk(80.0, 3.5, FILTER_Q),
                mk(240.0, 1.5, 1.1),
                mk(1_000.0, -1.0, 1.2),
                mk(3_800.0, 3.0, 1.1),
                mk(10_000.0, 2.5, FILTER_Q),
            ],
            EqPreset::PopElectro => [
                mk(75.0, 5.0, FILTER_Q),
                mk(210.0, 1.0, 1.2),
                mk(950.0, -1.5, 1.1),
                mk(4_200.0, 2.5, 1.1),
                mk(11_000.0, 4.0, FILTER_Q),
            ],
            EqPreset::Loudness => [
                mk(80.0, 5.5, FILTER_Q),
                mk(250.0, 1.5, 1.0),
                mk(1_000.0, 0.0, 1.0),
                mk(4_000.0, 1.5, 1.0),
                mk(10_500.0, 4.0, FILTER_Q),
            ],
            EqPreset::Night => [
                mk(85.0, -5.0, FILTER_Q),
                mk(250.0, -1.5, 1.2),
                mk(1_200.0, 2.5, 1.2),
                mk(3_500.0, 2.0, 1.2),
                mk(9_500.0, -3.0, FILTER_Q),
            ],
            EqPreset::AntiFatigue => [
                mk(85.0, 1.5, FILTER_Q),
                mk(280.0, 0.5, 1.0),
                mk(1_200.0, -0.5, 1.0),
                mk(3_200.0, -3.0, 1.3),
                mk(9_000.0, -3.5, FILTER_Q),
            ],
        }
    }

    pub fn gains(self) -> [f32; EQ_BANDS] {
        let b = self.bands();
        [b[0].gain_db, b[1].gain_db, b[2].gain_db, b[3].gain_db, b[4].gain_db]
    }

    /// Filtre passe-haut optionnel appliqué par les presets orientés barre de son.
    pub fn hpf_override(self) -> Option<(bool, f32, FilterSlope)> {
        match self {
            EqPreset::Soundbar => Some((true, 55.0, FilterSlope::Db24)),
            EqPreset::AntiVibration => Some((true, 68.0, FilterSlope::Db24)),
            _ => None,
        }
    }
}

/// Réglages DSP d'une sortie (indépendants du volume, balance et polarité).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChainParams {
    pub hpf_on: bool,
    pub hpf_hz: f32,
    pub hpf_slope: FilterSlope,
    pub lpf_on: bool,
    pub lpf_hz: f32,
    pub lpf_slope: FilterSlope,
    pub notch_on: bool,
    pub notch_hz: f32,
    pub notch_gain_db: f32,
    pub notch_q: f32,
    pub eq_on: bool,
    pub bands: [EqBand; EQ_BANDS],
}

impl Default for ChainParams {
    fn default() -> Self {
        Self {
            hpf_on: false,
            hpf_hz: 80.0,
            hpf_slope: FilterSlope::Db12,
            lpf_on: false,
            lpf_hz: 16_000.0,
            lpf_slope: FilterSlope::Db12,
            notch_on: false,
            notch_hz: DEFAULT_NOTCH_HZ,
            notch_gain_db: DEFAULT_NOTCH_DB,
            notch_q: DEFAULT_NOTCH_Q,
            eq_on: true,
            bands: default_eq_bands(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl Coeffs {
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    fn normalized(b0: f32, b1: f32, b2: f32, a0: f32, a1: f32, a2: f32) -> Self {
        let inv = 1.0 / a0;
        Self {
            b0: b0 * inv,
            b1: b1 * inv,
            b2: b2 * inv,
            a1: a1 * inv,
            a2: a2 * inv,
        }
    }

    /// Réponse en amplitude (dB) à une fréquence donnée.
    pub fn magnitude_db(&self, freq: f32, sample_rate: f32) -> f32 {
        let w = 2.0 * PI * freq.clamp(1.0, sample_rate * 0.49) / sample_rate;
        let (c1, s1) = (w.cos(), w.sin());
        let (c2, s2) = ((2.0 * w).cos(), (2.0 * w).sin());
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = -(self.b1 * s1 + self.b2 * s2);
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = -(self.a1 * s1 + self.a2 * s2);
        let num = nr * nr + ni * ni;
        let den = (dr * dr + di * di).max(1e-20);
        10.0 * (num / den).max(1e-20).log10()
    }
}

pub fn highpass(freq: f32, sample_rate: f32, q: f32) -> Coeffs {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let w0 = 2.0 * PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q.max(0.05));
    Coeffs::normalized(
        (1.0 + cos) * 0.5,
        -(1.0 + cos),
        (1.0 + cos) * 0.5,
        1.0 + alpha,
        -2.0 * cos,
        1.0 - alpha,
    )
}

pub fn lowpass(freq: f32, sample_rate: f32, q: f32) -> Coeffs {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let w0 = 2.0 * PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q.max(0.05));
    Coeffs::normalized(
        (1.0 - cos) * 0.5,
        1.0 - cos,
        (1.0 - cos) * 0.5,
        1.0 + alpha,
        -2.0 * cos,
        1.0 - alpha,
    )
}

pub fn low_shelf(freq: f32, gain_db: f32, sample_rate: f32) -> Coeffs {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let a = 10f32.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin * 0.5 * std::f32::consts::SQRT_2;
    let beta = 2.0 * a.sqrt() * alpha;
    Coeffs::normalized(
        a * ((a + 1.0) - (a - 1.0) * cos + beta),
        2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
        a * ((a + 1.0) - (a - 1.0) * cos - beta),
        (a + 1.0) + (a - 1.0) * cos + beta,
        -2.0 * ((a - 1.0) + (a + 1.0) * cos),
        (a + 1.0) + (a - 1.0) * cos - beta,
    )
}

pub fn high_shelf(freq: f32, gain_db: f32, sample_rate: f32) -> Coeffs {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let a = 10f32.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin * 0.5 * std::f32::consts::SQRT_2;
    let beta = 2.0 * a.sqrt() * alpha;
    Coeffs::normalized(
        a * ((a + 1.0) + (a - 1.0) * cos + beta),
        -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
        a * ((a + 1.0) + (a - 1.0) * cos - beta),
        (a + 1.0) - (a - 1.0) * cos + beta,
        2.0 * ((a - 1.0) - (a + 1.0) * cos),
        (a + 1.0) - (a - 1.0) * cos - beta,
    )
}

pub fn peaking(freq: f32, gain_db: f32, q: f32, sample_rate: f32) -> Coeffs {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let a = 10f32.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q.max(0.05));
    Coeffs::normalized(
        1.0 + alpha * a,
        -2.0 * cos,
        1.0 - alpha * a,
        1.0 + alpha / a,
        -2.0 * cos,
        1.0 - alpha / a,
    )
}

fn band_coeffs(idx: usize, band: EqBand, sample_rate: f32) -> Coeffs {
    let b = band.clamp();
    if b.gain_db.abs() < 1e-4 {
        return Coeffs::IDENTITY;
    }
    match idx {
        0 => low_shelf(b.freq_hz, b.gain_db, sample_rate),
        4 => high_shelf(b.freq_hz, b.gain_db, sample_rate),
        _ => peaking(b.freq_hz, b.gain_db, b.q, sample_rate),
    }
}

/// Coefficients de la chaîne complète, utiles pour tracer la courbe de réponse.
pub fn chain_coeffs(p: &ChainParams, sample_rate: f32) -> Vec<Coeffs> {
    let mut out = Vec::with_capacity(10);
    if p.hpf_on {
        let hp = highpass(p.hpf_hz.clamp(HPF_MIN_HZ, HPF_MAX_HZ), sample_rate, FILTER_Q);
        out.push(hp);
        if p.hpf_slope == FilterSlope::Db24 {
            out.push(hp);
        }
    }
    if p.notch_on && p.notch_gain_db < -0.01 {
        let f = p.notch_hz.clamp(NOTCH_MIN_HZ, NOTCH_MAX_HZ);
        let db = p.notch_gain_db.clamp(NOTCH_MIN_DB, NOTCH_MAX_DB);
        let q = p.notch_q.clamp(NOTCH_MIN_Q, NOTCH_MAX_Q);
        out.push(peaking(f, db, q, sample_rate));
    }
    if p.eq_on {
        for (i, &band) in p.bands.iter().enumerate() {
            out.push(band_coeffs(i, band, sample_rate));
        }
    }
    if p.lpf_on {
        let lp = lowpass(p.lpf_hz.clamp(LPF_MIN_HZ, LPF_MAX_HZ), sample_rate, FILTER_Q);
        out.push(lp);
        if p.lpf_slope == FilterSlope::Db24 {
            out.push(lp);
        }
    }
    out
}

/// Courbe de réponse de 20 Hz à 20 kHz, en dB.
pub fn response_curve(p: &ChainParams, sample_rate: f32, points: usize) -> Vec<(f32, f32)> {
    let coeffs = chain_coeffs(p, sample_rate);
    let points = points.max(2);
    (0..points)
        .map(|i| {
            let t = i as f32 / (points - 1) as f32;
            let freq = 20.0 * (1000.0f32).powf(t); // 20 Hz -> 20 kHz
            let db = coeffs.iter().map(|c| c.magnitude_db(freq, sample_rate)).sum();
            (freq, db)
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: [f64; 2],
    z2: [f64; 2],
}

#[derive(Clone, Copy, Debug)]
struct CoeffsF64 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl CoeffsF64 {
    const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    fn normalized(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        let inv = 1.0 / a0;
        Self {
            b0: b0 * inv,
            b1: b1 * inv,
            b2: b2 * inv,
            a1: a1 * inv,
            a2: a2 * inv,
        }
    }
}

fn highpass_f64(freq: f64, sample_rate: f64, q: f64) -> CoeffsF64 {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let w0 = 2.0 * std::f64::consts::PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q.max(0.05));
    CoeffsF64::normalized(
        (1.0 + cos) * 0.5,
        -(1.0 + cos),
        (1.0 + cos) * 0.5,
        1.0 + alpha,
        -2.0 * cos,
        1.0 - alpha,
    )
}

fn lowpass_f64(freq: f64, sample_rate: f64, q: f64) -> CoeffsF64 {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let w0 = 2.0 * std::f64::consts::PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q.max(0.05));
    CoeffsF64::normalized(
        (1.0 - cos) * 0.5,
        1.0 - cos,
        (1.0 - cos) * 0.5,
        1.0 + alpha,
        -2.0 * cos,
        1.0 - alpha,
    )
}

fn low_shelf_f64(freq: f64, gain_db: f64, sample_rate: f64) -> CoeffsF64 {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin * 0.5 * std::f64::consts::SQRT_2;
    let beta = 2.0 * a.sqrt() * alpha;
    CoeffsF64::normalized(
        a * ((a + 1.0) - (a - 1.0) * cos + beta),
        2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
        a * ((a + 1.0) - (a - 1.0) * cos - beta),
        (a + 1.0) + (a - 1.0) * cos + beta,
        -2.0 * ((a - 1.0) + (a + 1.0) * cos),
        (a + 1.0) + (a - 1.0) * cos - beta,
    )
}

fn high_shelf_f64(freq: f64, gain_db: f64, sample_rate: f64) -> CoeffsF64 {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin * 0.5 * std::f64::consts::SQRT_2;
    let beta = 2.0 * a.sqrt() * alpha;
    CoeffsF64::normalized(
        a * ((a + 1.0) + (a - 1.0) * cos + beta),
        -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
        a * ((a + 1.0) + (a - 1.0) * cos - beta),
        (a + 1.0) - (a - 1.0) * cos + beta,
        2.0 * ((a - 1.0) - (a + 1.0) * cos),
        (a + 1.0) - (a - 1.0) * cos - beta,
    )
}

fn peaking_f64(freq: f64, gain_db: f64, q: f64, sample_rate: f64) -> CoeffsF64 {
    let f = freq.clamp(5.0, sample_rate * 0.45);
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f / sample_rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q.max(0.05));
    CoeffsF64::normalized(
        1.0 + alpha * a,
        -2.0 * cos,
        1.0 - alpha * a,
        1.0 + alpha / a,
        -2.0 * cos,
        1.0 - alpha / a,
    )
}

fn band_coeffs_f64(idx: usize, band: EqBand, sample_rate: f64) -> CoeffsF64 {
    let b = band.clamp();
    if b.gain_db.abs() < 1e-4 {
        return CoeffsF64::IDENTITY;
    }
    match idx {
        0 => low_shelf_f64(b.freq_hz as f64, b.gain_db as f64, sample_rate),
        4 => high_shelf_f64(b.freq_hz as f64, b.gain_db as f64, sample_rate),
        _ => peaking_f64(b.freq_hz as f64, b.gain_db as f64, b.q as f64, sample_rate),
    }
}

impl Biquad {
    fn new(c: CoeffsF64) -> Self {
        Self {
            b0: c.b0,
            b1: c.b1,
            b2: c.b2,
            a1: c.a1,
            a2: c.a2,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    #[inline]
    fn set(&mut self, c: CoeffsF64) {
        self.b0 = c.b0;
        self.b1 = c.b1;
        self.b2 = c.b2;
        self.a1 = c.a1;
        self.a2 = c.a2;
    }

    #[inline]
    fn process(&mut self, x: [f32; 2]) -> [f32; 2] {
        let mut y = [0.0f32; 2];
        for ch in 0..2 {
            let v = x[ch] as f64;
            let out = self.b0 * v + self.z1[ch];
            let z1 = self.b1 * v - self.a1 * out + self.z2[ch];
            let z2 = self.b2 * v - self.a2 * out;
            self.z1[ch] = if z1.abs() < 1e-30 { 0.0 } else { z1 };
            self.z2[ch] = if z2.abs() < 1e-30 { 0.0 } else { z2 };
            y[ch] = out as f32;
        }
        y
    }
}

/// Chaîne de traitement stéréo double précision (`f64`), utilisée dans le thread
/// audio de chaque sortie à sa fréquence matérielle native.
pub struct StereoChain {
    sample_rate: f64,
    last: Option<ChainParams>,
    hpf1: Biquad,
    hpf2: Biquad,
    notch: Biquad,
    eq: [Biquad; EQ_BANDS],
    lpf1: Biquad,
    lpf2: Biquad,
}

impl Default for StereoChain {
    fn default() -> Self {
        Self::new()
    }
}

impl StereoChain {
    pub fn new() -> Self {
        Self::new_with_sample_rate(INTERNAL_SR)
    }

    pub fn new_with_sample_rate(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate.max(1) as f64,
            last: None,
            hpf1: Biquad::new(CoeffsF64::IDENTITY),
            hpf2: Biquad::new(CoeffsF64::IDENTITY),
            notch: Biquad::new(CoeffsF64::IDENTITY),
            eq: [Biquad::new(CoeffsF64::IDENTITY); EQ_BANDS],
            lpf1: Biquad::new(CoeffsF64::IDENTITY),
            lpf2: Biquad::new(CoeffsF64::IDENTITY),
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.max(1) as f64;
        if (sr - self.sample_rate).abs() > 0.5 {
            self.sample_rate = sr;
            self.last = None;
        }
    }

    /// Met à jour les coefficients si nécessaire. Retourne `true` si changé.
    pub fn update(&mut self, p: &ChainParams) -> bool {
        let mut bands = p.bands;
        for b in &mut bands {
            *b = b.clamp();
        }
        let notch_hz = if p.notch_hz.is_finite() {
            p.notch_hz.clamp(NOTCH_MIN_HZ, NOTCH_MAX_HZ)
        } else {
            DEFAULT_NOTCH_HZ
        };
        let notch_gain_db = if p.notch_gain_db.is_finite() {
            p.notch_gain_db.clamp(NOTCH_MIN_DB, NOTCH_MAX_DB)
        } else {
            DEFAULT_NOTCH_DB
        };
        let notch_q = if p.notch_q.is_finite() {
            p.notch_q.clamp(NOTCH_MIN_Q, NOTCH_MAX_Q)
        } else {
            DEFAULT_NOTCH_Q
        };
        let p = ChainParams {
            hpf_hz: p.hpf_hz.clamp(HPF_MIN_HZ, HPF_MAX_HZ),
            lpf_hz: p.lpf_hz.clamp(LPF_MIN_HZ, LPF_MAX_HZ),
            notch_hz,
            notch_gain_db,
            notch_q,
            bands,
            ..*p
        };
        if self.last == Some(p) {
            return false;
        }
        let sr = self.sample_rate;
        let q = std::f64::consts::FRAC_1_SQRT_2;
        if p.hpf_on {
            let hp = highpass_f64(p.hpf_hz as f64, sr, q);
            self.hpf1.set(hp);
            self.hpf2.set(if p.hpf_slope == FilterSlope::Db24 {
                hp
            } else {
                CoeffsF64::IDENTITY
            });
        } else {
            self.hpf1.set(CoeffsF64::IDENTITY);
            self.hpf2.set(CoeffsF64::IDENTITY);
        }
        if p.notch_on && p.notch_gain_db < -0.01 {
            self.notch.set(peaking_f64(
                p.notch_hz as f64,
                p.notch_gain_db as f64,
                p.notch_q as f64,
                sr,
            ));
        } else {
            self.notch.set(CoeffsF64::IDENTITY);
        }
        if p.eq_on {
            for i in 0..EQ_BANDS {
                self.eq[i].set(band_coeffs_f64(i, p.bands[i], sr));
            }
        } else {
            for i in 0..EQ_BANDS {
                self.eq[i].set(CoeffsF64::IDENTITY);
            }
        }
        if p.lpf_on {
            let lp = lowpass_f64(p.lpf_hz as f64, sr, q);
            self.lpf1.set(lp);
            self.lpf2.set(if p.lpf_slope == FilterSlope::Db24 {
                lp
            } else {
                CoeffsF64::IDENTITY
            });
        } else {
            self.lpf1.set(CoeffsF64::IDENTITY);
            self.lpf2.set(CoeffsF64::IDENTITY);
        }
        self.last = Some(p);
        true
    }

    #[inline]
    pub fn process(&mut self, x: [f32; 2]) -> [f32; 2] {
        let mut y = self.hpf1.process(x);
        y = self.hpf2.process(y);
        y = self.notch.process(y);
        for bq in &mut self.eq {
            y = bq.process(y);
        }
        y = self.lpf1.process(y);
        self.lpf2.process(y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_chain_is_transparent() {
        let p = ChainParams {
            eq_on: false,
            ..Default::default()
        };
        let mut chain = StereoChain::new();
        chain.update(&p);
        let input = [0.37f32, -0.21];
        let out = chain.process(input);
        assert!((out[0] - input[0]).abs() < 1e-6);
        assert!((out[1] - input[1]).abs() < 1e-6);
    }

    #[test]
    fn lpf_works_down_to_subwoofer_frequencies() {
        let mut p = ChainParams::default();
        p.eq_on = false;
        p.lpf_on = true;
        p.lpf_hz = 80.0;
        p.lpf_slope = FilterSlope::Db24;
        let coeffs = chain_coeffs(&p, 48_000.0);
        let pass: f32 = coeffs.iter().map(|c| c.magnitude_db(30.0, 48_000.0)).sum();
        let cutoff: f32 = coeffs.iter().map(|c| c.magnitude_db(80.0, 48_000.0)).sum();
        let stop: f32 = coeffs.iter().map(|c| c.magnitude_db(320.0, 48_000.0)).sum();
        assert!(pass.abs() < 0.5, "pass={pass}");
        assert!((cutoff + 6.0).abs() < 0.3, "cutoff={cutoff}");
        assert!(stop < -40.0, "stop={stop}");
    }

    #[test]
    fn slope_24_is_twice_as_steep_as_12() {
        let mut p12 = ChainParams::default();
        p12.eq_on = false;
        p12.hpf_on = true;
        p12.hpf_hz = 200.0;
        p12.hpf_slope = FilterSlope::Db12;
        let mut p24 = p12;
        p24.hpf_slope = FilterSlope::Db24;

        let db12: f32 = chain_coeffs(&p12, 48_000.0)
            .iter()
            .map(|c| c.magnitude_db(50.0, 48_000.0))
            .sum();
        let db24: f32 = chain_coeffs(&p24, 48_000.0)
            .iter()
            .map(|c| c.magnitude_db(50.0, 48_000.0))
            .sum();
        assert!((db24 - db12 * 2.0).abs() < 0.2, "db12={db12} db24={db24}");
    }

    #[test]
    fn five_band_eq_boosts_expected_frequency() {
        let mut p = ChainParams::default();
        p.bands[2] = EqBand {
            freq_hz: 1_500.0,
            gain_db: 6.0,
            q: 2.0,
        };
        let db_at: f32 = chain_coeffs(&p, 48_000.0)
            .iter()
            .map(|c| c.magnitude_db(1_500.0, 48_000.0))
            .sum();
        assert!((db_at - 6.0).abs() < 0.1, "db_at={db_at}");
    }

    #[test]
    fn response_curve_has_expected_bounds() {
        let p = ChainParams::default();
        let curve = response_curve(&p, 48_000.0, 64);
        assert_eq!(curve.len(), 64);
        assert!((curve[0].0 - 20.0).abs() < 0.1);
        assert!((curve[63].0 - 20_000.0).abs() < 1.0);
        assert!(curve.iter().all(|(_, db)| db.abs() < 0.01));
    }

    #[test]
    fn lpf_min_hz_is_20() {
        assert_eq!(LPF_MIN_HZ, 20.0);
    }

    #[test]
    fn anti_resonance_notch_is_narrow_and_accurate() {
        let p = ChainParams {
            eq_on: false,
            notch_on: true,
            notch_hz: 160.0,
            notch_gain_db: -15.0,
            notch_q: 10.0,
            ..Default::default()
        };
        let coeffs = chain_coeffs(&p, 48_000.0);
        let at_target: f32 = coeffs.iter().map(|c| c.magnitude_db(160.0, 48_000.0)).sum();
        let low_side: f32 = coeffs.iter().map(|c| c.magnitude_db(80.0, 48_000.0)).sum();
        let high_side: f32 = coeffs.iter().map(|c| c.magnitude_db(400.0, 48_000.0)).sum();
        assert!((at_target + 15.0).abs() < 0.2, "at_target={at_target}");
        assert!(low_side.abs() < 0.5, "low_side={low_side}");
        assert!(high_side.abs() < 0.5, "high_side={high_side}");
    }

    #[test]
    fn all_eq_presets_are_valid_and_in_bounds() {
        assert_eq!(EqPreset::ALL.len(), 15);
        for preset in EqPreset::ALL {
            let bands = preset.bands();
            for b in bands {
                assert!(b.freq_hz.is_finite() && (EQ_MIN_HZ..=EQ_MAX_HZ).contains(&b.freq_hz));
                assert!(b.gain_db.is_finite() && (EQ_MIN_DB..=EQ_MAX_DB).contains(&b.gain_db));
                assert!(b.q.is_finite() && (EQ_MIN_Q..=EQ_MAX_Q).contains(&b.q));
            }
            if let Some((_, hz, _)) = preset.hpf_override() {
                assert!((HPF_MIN_HZ..=HPF_MAX_HZ).contains(&hz));
            }
        }
    }

    #[test]
    fn low_freq_crossover_is_accurate_at_192khz() {
        let mut p = ChainParams::default();
        p.eq_on = false;
        p.lpf_on = true;
        p.lpf_hz = 80.0;
        p.lpf_slope = FilterSlope::Db24;
        let sr = 192_000u32;

        let measure_rms = |hz: f32| -> f32 {
            let mut chain = StereoChain::new_with_sample_rate(sr);
            chain.update(&p);
            let total = sr as usize; // 1 s
            let mut sum_sq = 0.0f64;
            let mut count = 0usize;
            for i in 0..total {
                let s = (2.0 * PI * hz * i as f32 / sr as f32).sin();
                let y = chain.process([s, s])[0];
                assert!(y.is_finite(), "instabilité filtre à 192 kHz ({hz} Hz)");
                if i >= total / 2 {
                    sum_sq += (y as f64) * (y as f64);
                    count += 1;
                }
            }
            (sum_sq / count as f64).sqrt() as f32
        };

        let rms_in = std::f32::consts::FRAC_1_SQRT_2;
        let pass_db = 20.0 * (measure_rms(30.0) / rms_in).log10();
        let stop_db = 20.0 * (measure_rms(320.0).max(1e-6) / rms_in).log10();
        assert!(pass_db.abs() < 0.6, "pass_db={pass_db}");
        assert!(stop_db < -40.0, "stop_db={stop_db}");
    }
}
