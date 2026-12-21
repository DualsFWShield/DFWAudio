//! Tampon circulaire stéréo 48 kHz (live uniquement) avec pré-buffering,
//! interpolation cubique Catmull-Rom, récupération douce sur underrun et
//! contrôleur PI de dérive d'horloge (clock drift) entre cartes son indépendantes.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub const SAMPLE_RATE: u32 = 48_000;
pub const RING_SECONDS: usize = 2;
pub const RING_FRAMES: usize = SAMPLE_RATE as usize * RING_SECONDS;

/// Seuil au-delà duquel on recale brutalement (avec fondu) : +200 ms.
const RESYNC_EXCESS_FRAMES: f64 = 9_600.0;
/// Variation maximale de vitesse : ±0,15 % (±1500 ppm, couvre toute dérive USB/HDAudio).
const MAX_RATE_DELTA: f64 = 0.0015;
/// Constante de temps de la moyenne mobile lissant la dent de scie des paquets WASAPI.
const DRIFT_EMA_TAU_SEC: f64 = 0.5;
/// Gains PI amortissement critique (ζ = 1.0, ωn = 0.05 rad/s).
const DRIFT_KP: f64 = 0.10;
const DRIFT_KI: f64 = 0.0025;
/// Durée du fondu d'entrée après resynchronisation / reprise : 5 ms.
const FADE_IN_FRAMES: u32 = 240;
/// Durée du fondu de sortie anti-clic en cas d'underrun : ~1,3 ms.
const FADE_OUT_FRAMES: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BufferPhase {
    #[default]
    Prebuffering,
    Streaming,
}

#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let a = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let b = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c = -0.5 * y0 + 0.5 * y2;
    ((a * t + b) * t + c) * t + y1
}

struct Ring {
    data: Box<[[f32; 2]]>,
    cap: usize,
    base: u64,
    write: u64,
    generation: u64,
}

pub struct Hub {
    ring: Mutex<Ring>,
    generation: AtomicU64,
    write_frame: AtomicU64,
    base_frame: AtomicU64,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    pub fn new() -> Self {
        Self {
            ring: Mutex::new(Ring {
                data: vec![[0.0; 2]; RING_FRAMES].into_boxed_slice(),
                cap: RING_FRAMES,
                base: 0,
                write: 0,
                generation: 1,
            }),
            generation: AtomicU64::new(1),
            write_frame: AtomicU64::new(0),
            base_frame: AtomicU64::new(0),
        }
    }

    /// Vide le tampon et démarre une nouvelle génération de flux.
    pub fn reset(&self) -> u64 {
        let mut ring = self.ring.lock();
        ring.data.fill([0.0; 2]);
        ring.base = 0;
        ring.write = 0;
        ring.generation = ring.generation.wrapping_add(1);
        if ring.generation == 0 {
            ring.generation = 1;
        }
        let gen = ring.generation;
        self.generation.store(gen, Ordering::Release);
        self.write_frame.store(0, Ordering::Release);
        self.base_frame.store(0, Ordering::Release);
        gen
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn write_frame(&self) -> u64 {
        self.write_frame.load(Ordering::Acquire)
    }

    pub fn fill_frames(&self) -> u64 {
        let write = self.write_frame.load(Ordering::Acquire);
        let base = self.base_frame.load(Ordering::Acquire);
        write.saturating_sub(base)
    }

    /// Écrit des frames 48 kHz stéréo. Les dépassements écrasent les plus anciennes.
    pub fn write_frames(&self, frames: &[[f32; 2]]) {
        if frames.is_empty() {
            return;
        }
        let (w, base) = {
            let mut ring = self.ring.lock();
            let cap = ring.cap;
            let mut w = ring.write;
            let data = &mut *ring.data;
            for f in frames {
                let slot = (w % cap as u64) as usize;
                data[slot] = *f;
                w += 1;
            }
            let base = if w > cap as u64 { w - cap as u64 } else { 0 };
            ring.write = w;
            ring.base = base;
            (w, base)
        };
        self.write_frame.store(w, Ordering::Release);
        self.base_frame.store(base, Ordering::Release);
    }

    /// Lit des frames live avec pré-buffering, interpolation cubique et
    /// compensation PI de dérive d'horloge.
    /// `out` est entièrement rempli (silence tant que la marge cible n'est pas atteinte).
    /// Retourne le nombre de frames valides écrites.
    pub fn read_live_frames(
        &self,
        state: &mut ReadState,
        target_lag: usize,
        out: &mut [[f32; 2]],
    ) -> usize {
        out.fill([0.0; 2]);
        if out.is_empty() {
            return 0;
        }
        let ring = self.ring.lock();
        let target = target_lag as f64;
        let prebuffer_need = target_lag.max(out.len() + 4);

        if !state.initialized || state.generation != ring.generation {
            state.initialized = true;
            state.generation = ring.generation;
            state.phase = BufferPhase::Prebuffering;
            state.prebuffer_start_write = 0;
            state.rate = 1.0;
            state.drift_ema = 0.0;
            state.drift_integral = 0.0;
            state.fade_in = 0;
            state.has_streamed = false;
        }

        if state.phase == BufferPhase::Prebuffering {
            let buffered = ring
                .write
                .saturating_sub(state.prebuffer_start_write.max(ring.base))
                as usize;
            if buffered < prebuffer_need {
                return 0;
            }
            let start_lag = (prebuffer_need as f64).min(buffered as f64);
            state.pos_f = (ring.write as f64 - start_lag).max(ring.base as f64 + 1.0);
            state.phase = BufferPhase::Streaming;
            state.rate = 1.0;
            state.drift_ema = 0.0;
            state.drift_integral = 0.0;
            state.fade_in = if state.has_streamed {
                FADE_IN_FRAMES
            } else {
                0
            };
            state.has_streamed = true;
        }

        // Débordement ou sortie de veille : resynchronisation douce avec fondu d'entrée.
        if state.pos_f < (ring.base as f64 + 1.0)
            || (ring.write as f64 - state.pos_f) > target + RESYNC_EXCESS_FRAMES
        {
            state.pos_f = (ring.write as f64 - target).max(ring.base as f64 + 1.0);
            state.fade_in = FADE_IN_FRAMES;
            state.drift_ema = 0.0;
            state.drift_integral = 0.0;
            state.rate = 1.0;
        }

        let avail = ring.write as f64 - state.pos_f;
        if avail <= 3.0 {
            state.phase = BufferPhase::Prebuffering;
            state.prebuffer_start_write = ring.write;
            state.drift_ema = 0.0;
            state.drift_integral = 0.0;
            state.rate = 1.0;
            return 0;
        }

        // Contrôleur PI de dérive d'horloge (invariant à la taille de bloc).
        let dt = out.len() as f64 / SAMPLE_RATE as f64;
        let err = avail - target;
        let ema_alpha = (dt / DRIFT_EMA_TAU_SEC).clamp(0.005, 0.25);
        state.drift_ema += (err - state.drift_ema) * ema_alpha;
        let err_sec = state.drift_ema / SAMPLE_RATE as f64;
        state.drift_integral =
            (state.drift_integral + err_sec * DRIFT_KI * dt).clamp(-MAX_RATE_DELTA, MAX_RATE_DELTA);
        let raw_delta =
            (err_sec * DRIFT_KP + state.drift_integral).clamp(-MAX_RATE_DELTA, MAX_RATE_DELTA);
        let delta = if raw_delta.abs() < 1e-6 {
            0.0
        } else {
            raw_delta
        };
        state.rate = 1.0 + delta;

        let cap = ring.cap as u64;
        let base = ring.base;
        let last_valid = ring.write.saturating_sub(1);
        let max_pos = (ring.write as f64) - 2.0;
        let mut copied = 0usize;

        for dst in out.iter_mut() {
            if state.pos_f > max_pos {
                break;
            }
            let idx = state.pos_f.floor() as u64;
            let frac = (state.pos_f - idx as f64) as f32;
            let s1 = ring.data[(idx % cap) as usize];
            let mut sample = if frac < 1e-5 {
                s1
            } else {
                let s0 = ring.data[(idx.saturating_sub(1).max(base) % cap) as usize];
                let s2 = ring.data[((idx + 1).min(last_valid) % cap) as usize];
                let s3 = ring.data[((idx + 2).min(last_valid) % cap) as usize];
                [
                    catmull_rom(s0[0], s1[0], s2[0], s3[0], frac),
                    catmull_rom(s0[1], s1[1], s2[1], s3[1], frac),
                ]
            };
            if state.fade_in > 0 {
                let g = 1.0 - (state.fade_in as f32 / FADE_IN_FRAMES as f32);
                sample[0] *= g;
                sample[1] *= g;
                state.fade_in -= 1;
            }
            *dst = sample;
            state.pos_f += state.rate;
            copied += 1;
        }

        // Récupération propre en cas d'underrun en milieu de bloc :
        // fondu de sortie anti-clic puis reconstruction complète de la marge cible.
        if copied < out.len() {
            let fade_len = copied.min(FADE_OUT_FRAMES);
            let start = copied - fade_len;
            for i in 0..fade_len {
                let g = 1.0 - (i as f32 + 1.0) / fade_len as f32;
                out[start + i][0] *= g;
                out[start + i][1] *= g;
            }
            state.phase = BufferPhase::Prebuffering;
            state.prebuffer_start_write = ring.write;
            state.drift_ema = 0.0;
            state.drift_integral = 0.0;
            state.rate = 1.0;
        }
        copied
    }
}

/// Curseur de lecture propre à une paire (sortie, tap source).
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadState {
    pub generation: u64,
    pub pos_f: f64,
    pub rate: f64,
    pub drift_ema: f64,
    pub drift_integral: f64,
    pub fade_in: u32,
    pub phase: BufferPhase,
    pub initialized: bool,
    prebuffer_start_write: u64,
    has_streamed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(n: usize, start: f32) -> Vec<[f32; 2]> {
        (0..n)
            .map(|i| {
                let v = start + i as f32;
                [v, -v]
            })
            .collect()
    }

    #[test]
    fn live_reads_from_target_lag_and_handles_underrun() {
        let hub = Hub::new();
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 100];
        // Tampon vide : silence.
        assert_eq!(hub.read_live_frames(&mut state, 50, &mut out), 0);
        // Écriture de 200 frames, lecture en avance.
        hub.write_frames(&ramp(200, 1.0));
        let n = hub.read_live_frames(&mut state, 50, &mut out);
        assert_eq!(n, 100);
        assert!(out[0][0] >= 1.0);
    }

    #[test]
    fn ring_wraps_and_resyncs_cleanly() {
        let hub = Hub::new();
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 64];
        hub.write_frames(&ramp(500, 0.0));
        hub.read_live_frames(&mut state, 128, &mut out);
        // Débordement massif : le lecteur est recalé avec un fondu d'entrée.
        hub.write_frames(&ramp(RING_FRAMES + 500, 10.0));
        let n = hub.read_live_frames(&mut state, 128, &mut out);
        assert_eq!(n, 64);
        assert!(out[0][0].abs() < 50.0, "fade-in attendu, obtenu {}", out[0][0]);
    }

    #[test]
    fn drift_compensation_adjusts_rate_gently() {
        let hub = Hub::new();
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 64];
        // Établit l'état initial proche de la cible (lag = 1000).
        hub.write_frames(&ramp(1_000, 0.0));
        hub.read_live_frames(&mut state, 1_000, &mut out);
        // Simule une source qui avance trop vite (+2000 frames d'excès).
        for _ in 0..80 {
            hub.write_frames(&ramp(64, 0.0));
            if state.pos_f + 2_500.0 > hub.write_frame() as f64 {
                hub.write_frames(&ramp(2_500, 0.0));
            }
            hub.read_live_frames(&mut state, 1_000, &mut out);
        }
        assert!(state.rate > 1.0, "rate devrait accélérer : {}", state.rate);
        assert!(
            state.rate <= 1.0 + MAX_RATE_DELTA + 1e-9,
            "rate hors bornes : {}",
            state.rate
        );
    }

    #[test]
    fn prebuffers_to_target_lag_before_streaming() {
        let hub = Hub::new();
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 128];
        let target_lag = 1_440; // 30 ms
        hub.write_frames(&ramp(700, 1.0));
        assert_eq!(hub.read_live_frames(&mut state, target_lag, &mut out), 0);
        assert_eq!(state.phase, BufferPhase::Prebuffering);

        hub.write_frames(&ramp(800, 701.0));
        let n = hub.read_live_frames(&mut state, target_lag, &mut out);
        assert_eq!(n, 128);
        assert_eq!(state.phase, BufferPhase::Streaming);
    }

    #[test]
    fn pi_drift_controller_tracks_100ppm_clock_mismatch_without_underrun() {
        let hub = Hub::new();
        let mut state = ReadState::default();
        let target_lag = 1_440; // 30 ms
        let mut out = vec![[0.0f32; 2]; 480]; // 10 ms blocks
        let mut underruns = 0usize;
        let mut accum = 0.0f64;

        hub.write_frames(&ramp(target_lag, 0.0));
        // Simule 120 secondes de lecture où la source est 100 ppm plus lente (pire cas)
        // que la sortie : sans contrôleur PI, 120 s × 48 kHz × 1e-4 = 576 frames (12 ms)
        // et sur 300 s cela vide totalement le tampon.
        for _ in 0..30_000 {
            accum += 480.0 * (1.0 - 0.0001);
            let push = accum.floor() as usize;
            accum -= push as f64;
            if push > 0 {
                hub.write_frames(&ramp(push, 0.5));
            }
            let n = hub.read_live_frames(&mut state, target_lag, &mut out);
            if n < out.len() {
                underruns += 1;
            }
        }
        assert_eq!(underruns, 0, "underruns={underruns} rate={}", state.rate);
        assert!(
            (state.rate - 0.9999).abs() < 0.00005,
            "rate n'a pas convergé vers 0.9999 : {}",
            state.rate
        );
    }

    #[test]
    fn underrun_fades_out_smoothly_and_rebuffers_to_full_margin() {
        let hub = Hub::new();
        let mut state = ReadState::default();
        let target_lag = 480;
        let mut out = vec![[0.0f32; 2]; 256];

        // Remplit juste assez pour démarrer, puis lit jusqu'à l'underrun mid-block.
        hub.write_frames(&vec![[1.0f32, 1.0f32]; target_lag]);
        let n1 = hub.read_live_frames(&mut state, target_lag, &mut out);
        assert_eq!(n1, 256);
        let n2 = hub.read_live_frames(&mut state, target_lag, &mut out);
        assert!(n2 > 0 && n2 < out.len(), "underrun mid-block attendu: {n2}");
        assert!(
            out[n2 - 1][0].abs() < 0.05,
            "fondu de sortie attendu, dernier sample={}",
            out[n2 - 1][0]
        );
        assert_eq!(state.phase, BufferPhase::Prebuffering);

        // Ne redémarre pas tant que la marge cible complète n'est pas reconstruite.
        hub.write_frames(&vec![[1.0f32, 1.0f32]; 100]);
        assert_eq!(hub.read_live_frames(&mut state, target_lag, &mut out), 0);
        hub.write_frames(&vec![[1.0f32, 1.0f32]; target_lag]);
        let n3 = hub.read_live_frames(&mut state, target_lag, &mut out);
        assert_eq!(n3, 256);
        assert!(out[0][0].abs() < 0.05, "fondu d'entrée attendu après reprise");
    }
}
