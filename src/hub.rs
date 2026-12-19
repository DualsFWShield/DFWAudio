//! Tampon circulaire stéréo 48 kHz partagé entre la source et les sorties.
//!
//! Chaque sortie possède son propre curseur de lecture (`ReadState`) : les
//! horloges légèrement différentes des cartes son ne se bloquent donc jamais
//! entre elles. Le décodeur de fichier se cale sur la sortie la plus lente.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

pub const SAMPLE_RATE: u32 = 48_000;
pub const RING_SECONDS: usize = 2;
pub const RING_FRAMES: usize = SAMPLE_RATE as usize * RING_SECONDS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SourceMode {
    Idle = 0,
    File = 1,
    Live = 2,
}

impl SourceMode {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::File,
            2 => Self::Live,
            _ => Self::Idle,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HubSnapshot {
    pub mode: SourceMode,
    pub write_frame: u64,
    pub base_frame: u64,
    pub playhead_frame: u64,
    pub playback_frame: u64,
    pub total_frames: u64,
    pub fill_frames: u64,
    pub paused: bool,
    pub eof: bool,
}

struct Ring {
    data: Box<[[f32; 2]]>,
    cap: usize,
    base: u64,
    write: u64,
    generation: u64,
    mode: SourceMode,
    play_base: u64,
}

pub struct Hub {
    ring: Mutex<Ring>,
    readers: Mutex<Vec<Arc<AtomicU64>>>,
    mode: AtomicU8,
    generation: AtomicU64,
    write_frame: AtomicU64,
    base_frame: AtomicU64,
    play_base_frame: AtomicU64,
    playhead_frame: AtomicU64,
    total_frames: AtomicU64,
    eof: AtomicBool,
    paused: AtomicBool,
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
                mode: SourceMode::Idle,
                play_base: 0,
            }),
            readers: Mutex::new(Vec::new()),
            mode: AtomicU8::new(SourceMode::Idle as u8),
            generation: AtomicU64::new(1),
            write_frame: AtomicU64::new(0),
            base_frame: AtomicU64::new(0),
            play_base_frame: AtomicU64::new(0),
            playhead_frame: AtomicU64::new(0),
            total_frames: AtomicU64::new(0),
            eof: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        }
    }

    /// Vide le tampon et démarre une nouvelle génération de source.
    /// `play_base` est la position (en frames 48 kHz) correspondant au premier
    /// échantillon écrit ; utile après un déplacement dans un fichier.
    pub fn reset(&self, mode: SourceMode, play_base: u64) -> u64 {
        let mut ring = self.ring.lock();
        ring.data.fill([0.0; 2]);
        ring.base = 0;
        ring.write = 0;
        ring.generation = ring.generation.wrapping_add(1);
        if ring.generation == 0 {
            ring.generation = 1;
        }
        ring.mode = mode;
        ring.play_base = play_base;
        let gen = ring.generation;
        self.mode.store(mode as u8, Ordering::Release);
        self.generation.store(gen, Ordering::Release);
        self.write_frame.store(0, Ordering::Release);
        self.base_frame.store(0, Ordering::Release);
        self.play_base_frame.store(play_base, Ordering::Release);
        self.playhead_frame.store(play_base, Ordering::Release);
        self.eof.store(false, Ordering::Release);
        self.paused.store(false, Ordering::Release);
        gen
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn mode(&self) -> SourceMode {
        SourceMode::from_u8(self.mode.load(Ordering::Acquire))
    }

    pub fn set_total_frames(&self, frames: u64) {
        self.total_frames.store(frames, Ordering::Release);
    }

    pub fn total_frames(&self) -> u64 {
        self.total_frames.load(Ordering::Acquire)
    }

    pub fn set_eof(&self, eof: bool) {
        self.eof.store(eof, Ordering::Release);
    }

    pub fn eof(&self) -> bool {
        self.eof.load(Ordering::Acquire)
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn toggle_paused(&self) -> bool {
        let next = !self.paused();
        self.set_paused(next);
        next
    }

    /// Écrit des frames 48 kHz stéréo. Les éventuels dépassements écrasent les
    /// échantillons les plus anciens (utile pour une entrée live sans sortie).
    pub fn write_frames(&self, frames: &[[f32; 2]]) {
        if frames.is_empty() {
            return;
        }
        let (w, base, total) = {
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
            (w, base, ring.play_base.saturating_add(w))
        };
        self.write_frame.store(w, Ordering::Release);
        self.base_frame.store(base, Ordering::Release);
        if self.mode() == SourceMode::File {
            self.playhead_frame.store(total, Ordering::Release);
        }
    }

    /// Enregistre un lecteur (une sortie) et retourne son compteur de position.
    pub fn register_reader(&self) -> Arc<AtomicU64> {
        let tracker = Arc::new(AtomicU64::new(u64::MAX));
        self.readers.lock().push(tracker.clone());
        tracker
    }

    pub fn unregister_reader(&self, tracker: &Arc<AtomicU64>) {
        let mut readers = self.readers.lock();
        if let Some(pos) = readers.iter().position(|r| Arc::ptr_eq(r, tracker)) {
            readers.swap_remove(pos);
        }
    }

    /// Position du lecteur le plus en retard, ou `None` si aucune sortie n'est active.
    fn slowest_reader(&self) -> Option<u64> {
        let readers = self.readers.lock();
        let mut min: Option<u64> = None;
        for r in readers.iter() {
            let p = r.load(Ordering::Relaxed);
            if p == u64::MAX {
                continue;
            }
            min = Some(min.map_or(p, |m| m.min(p)));
        }
        min
    }

    /// Nombre de frames d'avance du producteur par rapport à la sortie la plus lente.
    /// Sans sortie active, retourne `target` pour que le producteur s'arrête au pré-tampon.
    pub fn lead_frames(&self, target: usize) -> u64 {
        let write = self.write_frame.load(Ordering::Acquire);
        match self.slowest_reader() {
            Some(min) => write.saturating_sub(min),
            None => target as u64,
        }
    }

    pub fn fill_frames(&self) -> u64 {
        let write = self.write_frame.load(Ordering::Acquire);
        let base = self.base_frame.load(Ordering::Acquire);
        write.saturating_sub(base)
    }

    /// Lit jusqu'à `out.len()` frames. Les frames manquantes sont remises à zéro.
    /// Retourne le nombre de frames réellement copiées depuis le tampon.
    ///
    /// - `File` : lecture immédiate de tout ce qui est disponible ;
    /// - `Live` : on conserve `target_lag` frames de marge pour absorber la gigue.
    pub fn read_frames(
        &self,
        state: &mut ReadState,
        target_lag: usize,
        out: &mut [[f32; 2]],
    ) -> usize {
        out.fill([0.0; 2]);
        let paused = self.paused.load(Ordering::Acquire);
        let ring = self.ring.lock();
        if !state.initialized || state.generation != ring.generation {
            state.initialized = true;
            state.generation = ring.generation;
            state.pos = match ring.mode {
                SourceMode::Live => ring.write.saturating_sub(target_lag as u64),
                _ => ring.base,
            };
        }
        if paused || ring.mode == SourceMode::Idle {
            return 0;
        }

        let requested = out.len() as u64;
        let mut pos = state.pos.clamp(ring.base, ring.write);
        let mut copied = 0usize;

        match ring.mode {
            SourceMode::File => {
                let avail = ring.write - pos;
                let n = avail.min(requested) as usize;
                for (i, dst) in out.iter_mut().take(n).enumerate() {
                    let slot = ((pos + i as u64) % ring.cap as u64) as usize;
                    *dst = ring.data[slot];
                }
                pos += n as u64;
                copied = n;
            }
            SourceMode::Live => {
                let avail = ring.write - pos;
                let cushion = target_lag as u64;
                if avail > cushion {
                    let n = (avail - cushion).min(requested) as usize;
                    for (i, dst) in out.iter_mut().take(n).enumerate() {
                        let slot = ((pos + i as u64) % ring.cap as u64) as usize;
                        *dst = ring.data[slot];
                    }
                    pos += n as u64;
                    copied = n;
                }
            }
            SourceMode::Idle => {}
        }
        state.pos = pos;
        copied
    }

    pub fn snapshot(&self) -> HubSnapshot {
        let ring = self.ring.lock();
        let write = ring.write;
        let base = ring.base;
        let mode = ring.mode;
        let play_base = ring.play_base;
        drop(ring);
        let slow = self.slowest_reader();
        let playback = match (mode, slow) {
            (SourceMode::File, Some(p)) => play_base + p.clamp(base, write),
            _ => self.playhead_frame.load(Ordering::Acquire),
        };
        HubSnapshot {
            mode,
            write_frame: write,
            base_frame: base,
            playhead_frame: self.playhead_frame.load(Ordering::Acquire),
            playback_frame: playback,
            total_frames: self.total_frames.load(Ordering::Acquire),
            fill_frames: write.saturating_sub(base),
            paused: self.paused.load(Ordering::Acquire),
            eof: self.eof.load(Ordering::Acquire),
        }
    }
}

/// Curseur de lecture propre à une sortie.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadState {
    pub generation: u64,
    pub pos: u64,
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
    fn file_read_returns_exact_frames_and_then_silence() {
        let hub = Hub::new();
        hub.reset(SourceMode::File, 0);
        hub.write_frames(&ramp(10, 1.0));
        let mut state = ReadState::default();
        let mut out = vec![[9.0f32; 2]; 6];
        assert_eq!(hub.read_frames(&mut state, 100, &mut out), 6);
        assert_eq!(out[0], [1.0, -1.0]);
        assert_eq!(out[5], [6.0, -6.0]);
        let mut out2 = vec![[9.0f32; 2]; 6];
        assert_eq!(hub.read_frames(&mut state, 100, &mut out2), 4);
        assert_eq!(out2[3], [10.0, -10.0]);
        assert_eq!(out2[4], [0.0, 0.0]);
        assert_eq!(out2[5], [0.0, 0.0]);
    }

    #[test]
    fn reset_invalidates_readers() {
        let hub = Hub::new();
        hub.reset(SourceMode::File, 0);
        hub.write_frames(&ramp(10, 1.0));
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 4];
        hub.read_frames(&mut state, 0, &mut out);
        hub.reset(SourceMode::File, 1000);
        hub.write_frames(&ramp(4, 50.0));
        hub.read_frames(&mut state, 0, &mut out);
        assert_eq!(out[0], [50.0, -50.0]);
        assert_eq!(out[3], [53.0, -53.0]);
    }

    #[test]
    fn pause_outputs_silence_without_losing_position() {
        let hub = Hub::new();
        hub.reset(SourceMode::File, 0);
        hub.write_frames(&ramp(8, 1.0));
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 4];
        hub.set_paused(true);
        assert_eq!(hub.read_frames(&mut state, 0, &mut out), 0);
        assert!(out.iter().all(|f| *f == [0.0, 0.0]));
        hub.set_paused(false);
        assert_eq!(hub.read_frames(&mut state, 0, &mut out), 4);
        assert_eq!(out[0], [1.0, -1.0]);
    }

    #[test]
    fn ring_wraps_and_keeps_latest_samples() {
        let hub = Hub::new();
        hub.reset(SourceMode::Live, 0);
        // Le lecteur existe avant l'écriture (cas réel : sortie active avant
        // l'arrivée du flux). La lecture sans marge suit le curseur d'écriture.
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 10];
        let mut warmup = Vec::new();
        hub.read_frames(&mut state, 0, &mut warmup);
        let total = RING_FRAMES + 123;
        hub.write_frames(&ramp(total, 0.0));
        assert_eq!(hub.fill_frames(), RING_FRAMES as u64);
        let written = hub.read_frames(&mut state, 0, &mut out);
        assert_eq!(written, 10);
        assert_eq!(out[0][0], 123.0);
    }

    #[test]
    fn live_reader_keeps_cushion() {
        let hub = Hub::new();
        hub.reset(SourceMode::Live, 0);
        let mut state = ReadState::default();
        let mut out = vec![[0.0f32; 2]; 100];
        hub.write_frames(&ramp(50, 0.0));
        assert_eq!(hub.read_frames(&mut state, 100, &mut out), 0);
        hub.write_frames(&ramp(150, 50.0));
        // 200 frames écrites, marge de 100 : 100 frames lisibles.
        assert_eq!(hub.read_frames(&mut state, 100, &mut out), 100);
        assert_eq!(out[0][0], 0.0);
        assert_eq!(out[99][0], 99.0);
    }

    #[test]
    fn decoder_lead_follows_slowest_reader() {
        let hub = Hub::new();
        hub.reset(SourceMode::File, 0);
        assert_eq!(hub.lead_frames(500), 500);
        let r1 = hub.register_reader();
        let r2 = hub.register_reader();
        hub.write_frames(&ramp(100, 0.0));
        r1.store(40, Ordering::Relaxed);
        r2.store(70, Ordering::Relaxed);
        assert_eq!(hub.lead_frames(500), 60);
        hub.unregister_reader(&r1);
        assert_eq!(hub.lead_frames(500), 30);
    }

    #[test]
    fn playback_position_uses_play_base() {
        let hub = Hub::new();
        hub.reset(SourceMode::File, 48_000);
        hub.write_frames(&ramp(1000, 0.0));
        let snap = hub.snapshot();
        assert_eq!(snap.playhead_frame, 49_000);
        let r = hub.register_reader();
        r.store(500, Ordering::Relaxed);
        assert_eq!(hub.snapshot().playback_frame, 48_500);
    }
}
