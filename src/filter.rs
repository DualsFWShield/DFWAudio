//! Filtres biquad (RBJ Audio EQ Cookbook) et chaîne stéréo par sortie.
//!
//! La chaîne est : passe-haut -> EQ 3 bandes -> passe-bas.
//! Les coefficients sont recalculés uniquement lorsque les réglages changent.

use std::f32::consts::PI;

pub const INTERNAL_SR: u32 = 48_000;
pub const HPF_MIN_HZ: f32 = 20.0;
pub const HPF_MAX_HZ: f32 = 2_000.0;
pub const LPF_MIN_HZ: f32 = 2_000.0;
pub const LPF_MAX_HZ: f32 = 20_000.0;
pub const EQ_MIN_DB: f32 = -12.0;
pub const EQ_MAX_DB: f32 = 12.0;
pub const LOW_SHELF_HZ: f32 = 120.0;
pub const MID_PEAK_HZ: f32 = 1_000.0;
pub const HIGH_SHELF_HZ: f32 = 8_000.0;
pub const FILTER_Q: f32 = 0.707_106_77;

/// Réglages DSP d'une sortie (indépendants du volume et de la polarité).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChainParams {
    pub hpf_on: bool,
    pub hpf_hz: f32,
    pub lpf_on: bool,
    pub lpf_hz: f32,
    pub eq_on: bool,
    pub low_gain_db: f32,
    pub mid_gain_db: f32,
    pub high_gain_db: f32,
}

impl Default for ChainParams {
    fn default() -> Self {
        Self {
            hpf_on: false,
            hpf_hz: 80.0,
            lpf_on: false,
            lpf_hz: 16_000.0,
            eq_on: true,
            low_gain_db: 0.0,
            mid_gain_db: 0.0,
            high_gain_db: 0.0,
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

/// Coefficients de la chaîne complète, utiles pour tracer la courbe de réponse.
pub fn chain_coeffs(p: &ChainParams, sample_rate: f32) -> Vec<Coeffs> {
    let mut out = Vec::with_capacity(5);
    if p.hpf_on {
        out.push(highpass(p.hpf_hz, sample_rate, FILTER_Q));
    }
    if p.eq_on {
        out.push(low_shelf(LOW_SHELF_HZ, p.low_gain_db, sample_rate));
        out.push(peaking(MID_PEAK_HZ, p.mid_gain_db, 1.0, sample_rate));
        out.push(high_shelf(HIGH_SHELF_HZ, p.high_gain_db, sample_rate));
    }
    if p.lpf_on {
        out.push(lowpass(p.lpf_hz, sample_rate, FILTER_Q));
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
    c: Coeffs,
    z1: [f32; 2],
    z2: [f32; 2],
}

impl Biquad {
    fn new(c: Coeffs) -> Self {
        Self {
            c,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    #[inline]
    fn set(&mut self, c: Coeffs) {
        self.c = c;
    }

    #[inline]
    fn process(&mut self, x: [f32; 2]) -> [f32; 2] {
        let c = self.c;
        let mut y = [0.0f32; 2];
        for ch in 0..2 {
            let v = x[ch];
            let out = c.b0 * v + self.z1[ch];
            let z1 = c.b1 * v - c.a1 * out + self.z2[ch];
            let z2 = c.b2 * v - c.a2 * out;
            // Évite les dénormaux dans les queues de résonance.
            self.z1[ch] = if z1.abs() < 1e-20 { 0.0 } else { z1 };
            self.z2[ch] = if z2.abs() < 1e-20 { 0.0 } else { z2 };
            y[ch] = out;
        }
        y
    }
}

/// Chaîne de traitement stéréo à état, utilisée dans le thread audio d'une sortie.
pub struct StereoChain {
    last: Option<ChainParams>,
    hpf: Biquad,
    low: Biquad,
    mid: Biquad,
    high: Biquad,
    lpf: Biquad,
}

impl Default for StereoChain {
    fn default() -> Self {
        Self::new()
    }
}

impl StereoChain {
    pub fn new() -> Self {
        Self {
            last: None,
            hpf: Biquad::new(Coeffs::IDENTITY),
            low: Biquad::new(Coeffs::IDENTITY),
            mid: Biquad::new(Coeffs::IDENTITY),
            high: Biquad::new(Coeffs::IDENTITY),
            lpf: Biquad::new(Coeffs::IDENTITY),
        }
    }

    /// Met à jour les coefficients si nécessaire. Retourne `true` si changé.
    pub fn update(&mut self, p: &ChainParams) -> bool {
        let p = ChainParams {
            hpf_hz: p.hpf_hz.clamp(HPF_MIN_HZ, HPF_MAX_HZ),
            lpf_hz: p.lpf_hz.clamp(LPF_MIN_HZ, LPF_MAX_HZ),
            low_gain_db: p.low_gain_db.clamp(EQ_MIN_DB, EQ_MAX_DB),
            mid_gain_db: p.mid_gain_db.clamp(EQ_MIN_DB, EQ_MAX_DB),
            high_gain_db: p.high_gain_db.clamp(EQ_MIN_DB, EQ_MAX_DB),
            ..*p
        };
        if self.last == Some(p) {
            return false;
        }
        let sr = INTERNAL_SR as f32;
        self.hpf.set(if p.hpf_on {
            highpass(p.hpf_hz, sr, FILTER_Q)
        } else {
            Coeffs::IDENTITY
        });
        if p.eq_on {
            self.low.set(low_shelf(LOW_SHELF_HZ, p.low_gain_db, sr));
            self.mid.set(peaking(MID_PEAK_HZ, p.mid_gain_db, 1.0, sr));
            self.high
                .set(high_shelf(HIGH_SHELF_HZ, p.high_gain_db, sr));
        } else {
            self.low.set(Coeffs::IDENTITY);
            self.mid.set(Coeffs::IDENTITY);
            self.high.set(Coeffs::IDENTITY);
        }
        self.lpf.set(if p.lpf_on {
            lowpass(p.lpf_hz, sr, FILTER_Q)
        } else {
            Coeffs::IDENTITY
        });
        self.last = Some(p);
        true
    }

    #[inline]
    pub fn process(&mut self, x: [f32; 2]) -> [f32; 2] {
        let y = self.hpf.process(x);
        let y = self.low.process(y);
        let y = self.mid.process(y);
        let y = self.high.process(y);
        self.lpf.process(y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
    }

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
    fn low_shelf_boosts_lows_more_than_highs() {
        let low = low_shelf(120.0, 9.0, 48_000.0);
        let db_low = low.magnitude_db(50.0, 48_000.0);
        let db_high = low.magnitude_db(5_000.0, 48_000.0);
        assert!(db_low > 8.0, "db_low={db_low}");
        assert!(db_high.abs() < 0.5, "db_high={db_high}");
    }

    #[test]
    fn lowpass_attenuates_high_frequency() {
        let lp = lowpass(2_000.0, 48_000.0, FILTER_Q);
        assert!(lp.magnitude_db(100.0, 48_000.0).abs() < 0.2);
        assert!(lp.magnitude_db(8_000.0, 48_000.0) < -20.0);
    }

    #[test]
    fn highpass_attenuates_low_frequency() {
        let hp = highpass(500.0, 48_000.0, FILTER_Q);
        assert!(hp.magnitude_db(20_000.0, 48_000.0).abs() < 0.2);
        assert!(hp.magnitude_db(50.0, 48_000.0) < -30.0);
    }

    #[test]
    fn peak_filter_boosts_center_only() {
        let pk = peaking(1_000.0, 6.0, 1.0, 48_000.0);
        assert!((pk.magnitude_db(1_000.0, 48_000.0) - 6.0).abs() < 0.05);
        assert!(pk.magnitude_db(20_000.0, 48_000.0).abs() < 0.3);
    }

    #[test]
    fn biquad_matches_expected_gain_on_sine() {
        let c = low_shelf(120.0, 6.0, 48_000.0);
        let mut bq = Biquad::new(c);
        let mut out_peak = 0.0f32;
        let n = 48_000;
        for i in 0..n {
            let x = (2.0 * PI * 50.0 * i as f32 / 48_000.0).sin();
            let y = bq.process([x, x]);
            if i > n / 2 {
                out_peak = out_peak.max(y[0].abs());
            }
        }
        let expected = 10f32.powf(c.magnitude_db(50.0, 48_000.0) / 20.0);
        assert!((out_peak - expected).abs() < 0.05, "peak={out_peak} expected={expected}");
        // Sanity : le filtre ne diverge pas.
        assert!(out_peak.is_finite());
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
    fn rms_helper_sanity() {
        assert!((rms(&[1.0, -1.0, 1.0, -1.0]) - 1.0).abs() < 1e-6);
    }
}
