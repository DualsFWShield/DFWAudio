//! Rééchantillonneur stéréo Cubique (Catmull-Rom) à état.
//!
//! Utilisé pour ramener les fichiers et les entrées live vers le format
//! interne 48 kHz stéréo. Aucune allocation n'est faite par `process` une fois
//! que la capacité du tampon interne est suffisante.

pub struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    step: f64,
    t: f64,
    /// Deux échantillons d'historique suivis des échantillons non consommés.
    pending: Vec<[f32; 2]>,
    passthrough: bool,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let in_rate = in_rate.max(1);
        let out_rate = out_rate.max(1);
        Self {
            in_rate,
            out_rate,
            step: in_rate as f64 / out_rate as f64,
            t: 0.0,
            pending: vec![[0.0; 2]; 2],
            passthrough: in_rate == out_rate,
        }
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.pending.extend_from_slice(&[[0.0; 2]; 2]);
        self.t = 0.0;
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Produit le maximum de frames de sortie à partir du bloc d'entrée.
    /// `out` n'est pas vidé : les nouvelles frames sont ajoutées à la suite.
    pub fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<[f32; 2]>) {
        if input.is_empty() {
            return;
        }
        if self.passthrough {
            out.extend_from_slice(input);
            return;
        }
        self.pending.extend_from_slice(input);
        let plen = self.pending.len();
        loop {
            let pos = self.t + 2.0;
            let idx = pos.floor() as usize;
            if idx < 1 || idx + 2 >= plen {
                break;
            }
            let frac = (pos - idx as f64) as f32;
            let y0 = self.pending[idx - 1];
            let y1 = self.pending[idx];
            let y2 = self.pending[idx + 1];
            let y3 = self.pending[idx + 2];
            out.push([
                catmull_rom(y0[0], y1[0], y2[0], y3[0], frac),
                catmull_rom(y0[1], y1[1], y2[1], y3[1], frac),
            ]);
            self.t += self.step;
        }

        // Consomme les échantillons d'entrée entièrement dépassés.
        let input_len = self.pending.len() - 2;
        let k = (self.t.floor() as usize).min(input_len);
        if k > 0 {
            let new_h1 = self.pending[2 + k - 1];
            let new_h0 = if k >= 2 {
                self.pending[2 + k - 2]
            } else {
                self.pending[1]
            };
            self.pending.drain(0..2 + k);
            self.pending.insert(0, new_h1);
            self.pending.insert(0, new_h0);
            self.t -= k as f64;
        }
    }

    /// Nombre de frames de sortie attendues pour `frames` frames d'entrée (estimation).
    pub fn estimate_output_frames(&self, frames: usize) -> usize {
        if self.passthrough {
            frames
        } else {
            (frames as f64 / self.step).ceil() as usize
        }
    }
}

#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let a = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let b = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c = -0.5 * y0 + 0.5 * y2;
    ((a * t + b) * t + c) * t + y1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f32, frames: usize) -> Vec<[f32; 2]> {
        (0..frames)
            .map(|i| {
                let v = (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin();
                [v, v]
            })
            .collect()
    }

    fn process_all(r: &mut StereoResampler, input: &[[f32; 2]], chunk: usize) -> Vec<[f32; 2]> {
        let mut out = Vec::new();
        for c in input.chunks(chunk) {
            r.process(c, &mut out);
        }
        out
    }

    #[test]
    fn passthrough_is_exact() {
        let mut r = StereoResampler::new(48_000, 48_000);
        let input = sine(48_000, 440.0, 100);
        let out = process_all(&mut r, &input, 37);
        assert_eq!(input, out);
    }

    #[test]
    fn upsample_44k1_to_48k_keeps_signal() {
        let input = sine(44_100, 440.0, 44_100);
        let mut r = StereoResampler::new(44_100, 48_000);
        let out = process_all(&mut r, &input, 1024);
        let expected = 48_000 - 4;
        assert!((out.len() as i64 - expected as i64).abs() < 8, "len={}", out.len());
        let tail = &out[out.len() / 2..];
        let rms = (tail.iter().map(|f| f[0] * f[0]).sum::<f32>() / tail.len() as f32).sqrt();
        assert!((rms - 0.707).abs() < 0.02, "rms={rms}");
    }

    #[test]
    fn downsample_96k_to_48k_keeps_frequency() {
        let input = sine(96_000, 1_000.0, 96_000);
        let mut r = StereoResampler::new(96_000, 48_000);
        let out = process_all(&mut r, &input, 480);
        assert!((out.len() as i64 - 48_000).abs() < 4, "len={}", out.len());
        // Compte les passages par zéro (front montant) sur la seconde.
        let mut crossings = 0;
        let mut prev = out[100][0];
        let mut max_abs = 0.0f32;
        for f in &out[100..out.len() - 10] {
            if prev <= 0.0 && f[0] > 0.0 {
                crossings += 1;
            }
            max_abs = max_abs.max(f[0].abs());
            prev = f[0];
        }
        // La fenêtre analysée fait `out.len() - 110` frames à 48 kHz : à 1 kHz
        // elle contient donc un peu moins de 1000 périodes.
        let window = (out.len() - 110) as f32;
        let expected = (window * 1_000.0 / 48_000.0).round() as i32;
        assert!(
            (crossings as i32 - expected).abs() <= 1,
            "crossings={crossings}, expected≈{expected}"
        );
        assert!(max_abs <= 1.01, "max_abs={max_abs}");
    }

    #[test]
    fn chunk_sizes_do_not_change_result_much() {
        let input = sine(44_100, 1_000.0, 8_000);
        let mut a = StereoResampler::new(44_100, 48_000);
        let mut b = StereoResampler::new(44_100, 48_000);
        let out_a = process_all(&mut a, &input, 64);
        let out_b = process_all(&mut b, &input, 1024);
        assert!((out_a.len() as i64 - out_b.len() as i64).abs() <= 1);
        let n = out_a.len().min(out_b.len());
        let mut max_diff = 0.0f32;
        for i in 0..n {
            max_diff = max_diff.max((out_a[i][0] - out_b[i][0]).abs());
        }
        assert!(max_diff < 1e-4, "max_diff={max_diff}");
    }
}
