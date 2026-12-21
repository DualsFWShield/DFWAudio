//! Tampon circulaire stéréo 48 kHz (live uniquement) avec compensation
//! douce de dérive d'horloge (clock drift) entre cartes son indépendantes.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub const SAMPLE_RATE: u32 = 48_000;
pub const RING_SECONDS: usize = 2;
pub const RING_FRAMES: usize = SAMPLE_RATE as usize * RING_SECONDS;

/// Seuil au-delà duquel on recale brutalement (avec fondu) : +200 ms.
const RESYNC_EXCESS_FRAMES: f64 = 9_600.0;
/// Zone morte pour éviter de moduler le taux en régime normal : ±4 ms.
const DRIFT_DEADZONE_FRAMES: f64 = 192.0;
/// Variation maximale de vitesse : ±0,05 % (totalement inaudible).
const MAX_RATE_DELTA: f64 = 0.0005;
/// Durée du fondu après resynchronisation : 5 ms.
const FADE_IN_FRAMES: u32 = 240;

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

    /// Lit des frames live avec compensation douce de dérive d'horloge.
    /// `out` est entièrement rempli (silence si la source n'a pas encore assez d'avance).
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

        if !state.initialized || state.generation != ring.generation {
            state.initialized = true;
            state.generation = ring.generation;
            state.pos_f = (ring.write as f64 - target).max(ring.base as f64);
            state.rate = 1.0;
            state.drift_ema = 0.0;
            state.fade_in = 0;
        }

        // Si le producteur a écrasé le curseur (sous-lecture prolongée / veille).
        if state.pos_f < ring.base as f64 {
            state.pos_f = (ring.write as f64 - target).max(ring.base as f64);
            state.fade_in = FADE_IN_FRAMES;
            state.drift_ema = 0.0;
            state.rate = 1.0;
        }

        let avail = ring.write as f64 - state.pos_f;

        // Saut important (sortie de veille, burst capture) : resynchronisation douce.
        if avail > target + RESYNC_EXCESS_FRAMES {
            state.pos_f = (ring.write as f64 - target).max(ring.base as f64);
            state.fade_in = FADE_IN_FRAMES;
            state.drift_ema = 0.0;
            state.rate = 1.0;
        }

        let avail = ring.write as f64 - state.pos_f;
        if avail <= 2.0 {
            return 0;
        }

        // Compensation douce de dérive d'horloge (filtre lent sur l'écart au tampon cible).
        let err = avail - target;
        state.drift_ema = state.drift_ema * 0.96 + err * 0.04;
        if state.drift_ema.abs() > DRIFT_DEADZONE_FRAMES {
            let excess = if state.drift_ema > 0.0 {
                state.drift_ema - DRIFT_DEADZONE_FRAMES
            } else {
                state.drift_ema + DRIFT_DEADZONE_FRAMES
            };
            let delta = (excess / 24_000.0 * MAX_RATE_DELTA).clamp(-MAX_RATE_DELTA, MAX_RATE_DELTA);
            state.rate = 1.0 + delta;
        } else {
            state.rate = 1.0;
        }

        let cap = ring.cap;
        let max_pos = (ring.write as f64) - 2.0;
        let mut copied = 0usize;

        for dst in out.iter_mut() {
            if state.pos_f > max_pos {
                break;
            }
            let idx = state.pos_f.floor() as u64;
            let frac = (state.pos_f - idx as f64) as f32;
            let s0 = ring.data[(idx % cap as u64) as usize];
            let mut sample = if frac < 1e-5 {
                s0
            } else {
                let s1 = ring.data[((idx + 1) % cap as u64) as usize];
                [
                    s0[0] + (s1[0] - s0[0]) * frac,
                    s0[1] + (s1[1] - s0[1]) * frac,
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
    pub fade_in: u32,
    pub initialized: bool,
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
}
