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
    Subwoofer,
    VoiceClarity,
    BassBoost,
    Night,
    Cinema,
}

impl EqPreset {
    pub const ALL: [EqPreset; 6] = [
        EqPreset::Flat,
        EqPreset::Subwoofer,
        EqPreset::VoiceClarity,
        EqPreset::BassBoost,
        EqPreset::Night,
        EqPreset::Cinema,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EqPreset::Flat => "À plat",
            EqPreset::Subwoofer => "Caisson",
            EqPreset::VoiceClarity => "Voix claire",
            EqPreset::BassBoost => "Basses",
            EqPreset::Night => "Nuit",
            EqPreset::Cinema => "Cinéma",
        }
    }

    pub fn gains(self) -> [f32; EQ_BANDS] {
        match self {
            EqPreset::Flat => [0.0, 0.0, 0.0, 0.0, 0.0],
            EqPreset::Subwoofer => [3.5, 0.0, -3.0, -6.0, -6.0],
            EqPreset::VoiceClarity => [-3.0, -1.0, 2.0, 3.5, 1.5],
            EqPreset::BassBoost => [5.0, 2.5, 0.0, -0.5, 0.5],
            EqPreset::Night => [-4.5, -1.0, 2.5, 2.0, -2.5],
            EqPreset::Cinema => [4.0, 1.5, 0.0, 2.5, 3.0],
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
    let mut out = Vec::with_capacity(9);
    if p.hpf_on {
        let hp = highpass(p.hpf_hz.clamp(HPF_MIN_HZ, HPF_MAX_HZ), sample_rate, FILTER_Q);
        out.push(hp);
        if p.hpf_slope == FilterSlope::Db24 {
            out.push(hp);
        }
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
        let p = ChainParams {
            hpf_hz: p.hpf_hz.clamp(HPF_MIN_HZ, HPF_MAX_HZ),
            lpf_hz: p.lpf_hz.clamp(LPF_MIN_HZ, LPF_MAX_HZ),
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
