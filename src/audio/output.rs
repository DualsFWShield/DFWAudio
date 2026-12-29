//! Thread de rendu WASAPI pour une sortie : mixe les sources assignées (taps),
//! puis applique EQ 5 bandes, filtres HPF/LPF (12/24 dB/oct LR4), mono,
//! délai lissé, polarité, balance, gain perceptif lissé, volume master et
//! limiteur doux anti-écrêtage.

use super::devices::open_device;
use super::format::{
    extensible_format, parse_wave_format, pcm_simple, write_stereo_frames_encoded, OutputEncoding,
};
use super::volume::output_slider_to_gain;
use super::ComGuard;
use crate::engine::EngineEvent;
use crate::filter::{
    default_eq_bands, ChainParams, EqBand, FilterSlope, StereoChain, DEFAULT_NOTCH_DB,
    DEFAULT_NOTCH_HZ, DEFAULT_NOTCH_Q, EQ_BANDS, HPF_MAX_HZ, HPF_MIN_HZ, LPF_MAX_HZ, LPF_MIN_HZ,
    NOTCH_MAX_DB, NOTCH_MAX_HZ, NOTCH_MAX_Q, NOTCH_MIN_DB, NOTCH_MIN_HZ, NOTCH_MIN_Q,
};
use crate::hub::{Hub, ReadState, SAMPLE_RATE};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioClient, IAudioClient3, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    CreateEventW, CreateWaitableTimerExW, ResetEvent, SetWaitableTimer, WaitForSingleObject,
    AVRT_PRIORITY_HIGH, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};

pub const MAX_DELAY_MS: f32 = 200.0;
pub const MAX_GAIN: f32 = super::volume::MAX_OUTPUT_SLIDER;
const MAX_CALLBACK_FRAMES: usize = 4096;

/// Une source audio live raccordée à une sortie (chaque route active produit 1..N taps).
#[derive(Clone)]
pub struct SourceTap {
    pub tap_id: String,
    pub hub: Arc<Hub>,
    pub gain_db: Arc<AtomicU32>,
    pub mute: Arc<AtomicBool>,
}

pub type TapList = Arc<RwLock<Vec<SourceTap>>>;

/// Générateur de signal de test intégré pour calibrer crossover, délai et phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum TestSignal {
    #[default]
    Off = 0,
    PinkNoise = 1,
    Sine100 = 2,
    Sine440 = 3,
    Sine1k = 4,
    LeftTest = 5,
    RightTest = 6,
    ResonanceSweep = 7,
}

impl TestSignal {
    pub const ALL: [TestSignal; 8] = [
        TestSignal::Off,
        TestSignal::PinkNoise,
        TestSignal::Sine100,
        TestSignal::Sine440,
        TestSignal::Sine1k,
        TestSignal::LeftTest,
        TestSignal::RightTest,
        TestSignal::ResonanceSweep,
    ];

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => TestSignal::PinkNoise,
            2 => TestSignal::Sine100,
            3 => TestSignal::Sine440,
            4 => TestSignal::Sine1k,
            5 => TestSignal::LeftTest,
            6 => TestSignal::RightTest,
            7 => TestSignal::ResonanceSweep,
            _ => TestSignal::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TestSignal::Off => "Off",
            TestSignal::PinkNoise => "Bruit rose",
            TestSignal::Sine100 => "100 Hz",
            TestSignal::Sine440 => "440 Hz",
            TestSignal::Sine1k => "1 kHz",
            TestSignal::LeftTest => "Gauche",
            TestSignal::RightTest => "Droite",
            TestSignal::ResonanceSweep => "Résonance",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencyMode {
    Low,
    Balanced,
    Safe,
}

impl LatencyMode {
    pub fn label(self) -> &'static str {
        match self {
            LatencyMode::Low => "Basse latence",
            LatencyMode::Balanced => "Équilibré",
            LatencyMode::Safe => "Stable",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            LatencyMode::Low => "Période WASAPI minimale, tampon interne 30 ms. Idéal si le PC suit.",
            LatencyMode::Balanced => "Période par défaut, tampon interne 48 ms. Bon compromis.",
            LatencyMode::Safe => "Période par défaut, tampon interne 96 ms. Résiste aux charges CPU.",
        }
    }

    /// Marge cible du tampon circulaire (en ms) pour les entrées live.
    pub fn target_ms(self) -> f64 {
        match self {
            LatencyMode::Low => 30.0,
            LatencyMode::Balanced => 48.0,
            LatencyMode::Safe => 96.0,
        }
    }

    /// Marge du tampon circulaire en frames (référence 48 kHz).
    pub fn target_frames(self) -> usize {
        (self.target_ms() * SAMPLE_RATE as f64 / 1000.0).round() as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    Shared,
    Exclusive,
}

impl StreamMode {
    pub fn label(self) -> &'static str {
        match self {
            StreamMode::Shared => "Partagé",
            StreamMode::Exclusive => "Exclusif",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            StreamMode::Shared => "Passe par le mixeur Windows à la fréquence native du périphérique (32 bits float). Plusieurs apps peuvent jouer.",
            StreamMode::Exclusive => "Accès direct à la qualité maximale matérielle (jusqu'à 384 kHz · 32f / 32 / 24 / 16 bits). Latence réduite, sortie réservée.",
        }
    }
}

#[derive(Clone, Debug)]
pub struct OutputInfo {
    pub mode_label: String,
    pub format_label: String,
    pub compact_format_label: String,
    pub sample_rate: u32,
    pub period_frames: u32,
    pub buffer_frames: u32,
    pub target_lag_ms: f32,
}

impl OutputInfo {
    pub fn period_ms(&self) -> f32 {
        self.period_frames as f32 / (self.sample_rate.max(1) as f32 / 1000.0)
    }

    pub fn buffer_ms(&self) -> f32 {
        self.buffer_frames as f32 / (self.sample_rate.max(1) as f32 / 1000.0)
    }

    pub fn latency_label(&self) -> String {
        format!(
            "{} · période {:.1} ms · tampon sortie {:.1} ms · marge {:.0} ms",
            self.format_label,
            self.period_ms(),
            self.buffer_ms(),
            self.target_lag_ms
        )
    }
}

#[inline]
fn load_f32(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

#[inline]
fn store_f32(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

struct BandAtomics {
    freq_hz: AtomicU32,
    gain_db: AtomicU32,
    q: AtomicU32,
}

impl BandAtomics {
    fn new(b: EqBand) -> Self {
        Self {
            freq_hz: AtomicU32::new(b.freq_hz.to_bits()),
            gain_db: AtomicU32::new(b.gain_db.to_bits()),
            q: AtomicU32::new(b.q.to_bits()),
        }
    }

    fn get(&self) -> EqBand {
        EqBand {
            freq_hz: load_f32(&self.freq_hz),
            gain_db: load_f32(&self.gain_db),
            q: load_f32(&self.q),
        }
        .clamp()
    }

    fn set(&self, b: EqBand) {
        let b = b.clamp();
        store_f32(&self.freq_hz, b.freq_hz);
        store_f32(&self.gain_db, b.gain_db);
        store_f32(&self.q, b.q);
    }
}

/// Réglages modifiables en direct par l'interface, lus sans verrou par le thread audio.
pub struct OutputControl {
    /// Position du curseur de volume (0..=1.75), passée par courbe perceptive puis boost dB.
    gain: AtomicU32,
    balance: AtomicU32,
    mono: AtomicBool,
    limiter: AtomicBool,
    mute: AtomicBool,
    eq_enabled: AtomicBool,
    bands: [BandAtomics; EQ_BANDS],
    hpf_enabled: AtomicBool,
    hpf_hz: AtomicU32,
    hpf_slope: AtomicU8,
    lpf_enabled: AtomicBool,
    lpf_hz: AtomicU32,
    lpf_slope: AtomicU8,
    notch_enabled: AtomicBool,
    notch_hz: AtomicU32,
    notch_gain_db: AtomicU32,
    notch_q: AtomicU32,
    invert: AtomicBool,
    delay_ms: AtomicU32,
    test_signal: AtomicU8,
    peak: AtomicU32,
    alias: Mutex<Option<String>>,
    info: Mutex<Option<OutputInfo>>,
}

impl Default for OutputControl {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputControl {
    pub fn new() -> Self {
        let d = default_eq_bands();
        Self {
            gain: AtomicU32::new(1.0f32.to_bits()),
            balance: AtomicU32::new(0.0f32.to_bits()),
            mono: AtomicBool::new(false),
            limiter: AtomicBool::new(true),
            mute: AtomicBool::new(false),
            eq_enabled: AtomicBool::new(true),
            bands: [
                BandAtomics::new(d[0]),
                BandAtomics::new(d[1]),
                BandAtomics::new(d[2]),
                BandAtomics::new(d[3]),
                BandAtomics::new(d[4]),
            ],
            hpf_enabled: AtomicBool::new(false),
            hpf_hz: AtomicU32::new(80.0f32.to_bits()),
            hpf_slope: AtomicU8::new(FilterSlope::Db12.to_u8()),
            lpf_enabled: AtomicBool::new(false),
            lpf_hz: AtomicU32::new(16_000.0f32.to_bits()),
            lpf_slope: AtomicU8::new(FilterSlope::Db12.to_u8()),
            notch_enabled: AtomicBool::new(false),
            notch_hz: AtomicU32::new(DEFAULT_NOTCH_HZ.to_bits()),
            notch_gain_db: AtomicU32::new(DEFAULT_NOTCH_DB.to_bits()),
            notch_q: AtomicU32::new(DEFAULT_NOTCH_Q.to_bits()),
            invert: AtomicBool::new(false),
            delay_ms: AtomicU32::new(0.0f32.to_bits()),
            test_signal: AtomicU8::new(TestSignal::Off as u8),
            peak: AtomicU32::new(0.0f32.to_bits()),
            alias: Mutex::new(None),
            info: Mutex::new(None),
        }
    }

    pub fn alias(&self) -> Option<String> {
        self.alias.lock().clone()
    }
    pub fn set_alias(&self, name: Option<String>) {
        let cleaned = name.and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
        *self.alias.lock() = cleaned;
    }

    pub fn gain(&self) -> f32 {
        load_f32(&self.gain)
    }
    pub fn set_gain(&self, v: f32) {
        let v = if v.is_finite() { v } else { 1.0 };
        store_f32(&self.gain, v.clamp(0.0, MAX_GAIN));
    }

    pub fn balance(&self) -> f32 {
        load_f32(&self.balance)
    }
    pub fn set_balance(&self, v: f32) {
        let v = if v.is_finite() { v } else { 0.0 };
        store_f32(&self.balance, v.clamp(-1.0, 1.0));
    }

    pub fn mono(&self) -> bool {
        self.mono.load(Ordering::Relaxed)
    }
    pub fn set_mono(&self, v: bool) {
        self.mono.store(v, Ordering::Relaxed);
    }

    pub fn limiter(&self) -> bool {
        self.limiter.load(Ordering::Relaxed)
    }
    pub fn set_limiter(&self, v: bool) {
        self.limiter.store(v, Ordering::Relaxed);
    }

    pub fn mute(&self) -> bool {
        self.mute.load(Ordering::Relaxed)
    }
    pub fn set_mute(&self, v: bool) {
        self.mute.store(v, Ordering::Relaxed);
    }

    pub fn eq_enabled(&self) -> bool {
        self.eq_enabled.load(Ordering::Relaxed)
    }
    pub fn set_eq_enabled(&self, v: bool) {
        self.eq_enabled.store(v, Ordering::Relaxed);
    }

    pub fn band(&self, idx: usize) -> EqBand {
        self.bands[idx.min(EQ_BANDS - 1)].get()
    }
    pub fn set_band(&self, idx: usize, band: EqBand) {
        if idx < EQ_BANDS {
            self.bands[idx].set(band);
        }
    }
    pub fn bands(&self) -> [EqBand; EQ_BANDS] {
        [
            self.bands[0].get(),
            self.bands[1].get(),
            self.bands[2].get(),
            self.bands[3].get(),
            self.bands[4].get(),
        ]
    }
    pub fn set_bands(&self, bands: [EqBand; EQ_BANDS]) {
        for (i, b) in bands.into_iter().enumerate() {
            self.bands[i].set(b);
        }
    }

    pub fn hpf_enabled(&self) -> bool {
        self.hpf_enabled.load(Ordering::Relaxed)
    }
    pub fn set_hpf_enabled(&self, v: bool) {
        self.hpf_enabled.store(v, Ordering::Relaxed);
    }
    pub fn hpf_hz(&self) -> f32 {
        load_f32(&self.hpf_hz)
    }
    pub fn set_hpf_hz(&self, v: f32) {
        let v = if v.is_finite() { v } else { 80.0 };
        store_f32(&self.hpf_hz, v.clamp(HPF_MIN_HZ, HPF_MAX_HZ));
    }
    pub fn hpf_slope(&self) -> FilterSlope {
        FilterSlope::from_u8(self.hpf_slope.load(Ordering::Relaxed))
    }
    pub fn set_hpf_slope(&self, s: FilterSlope) {
        self.hpf_slope.store(s.to_u8(), Ordering::Relaxed);
    }

    pub fn lpf_enabled(&self) -> bool {
        self.lpf_enabled.load(Ordering::Relaxed)
    }
    pub fn set_lpf_enabled(&self, v: bool) {
        self.lpf_enabled.store(v, Ordering::Relaxed);
    }
    pub fn lpf_hz(&self) -> f32 {
        load_f32(&self.lpf_hz)
    }
    pub fn set_lpf_hz(&self, v: f32) {
        let v = if v.is_finite() { v } else { 16_000.0 };
        store_f32(&self.lpf_hz, v.clamp(LPF_MIN_HZ, LPF_MAX_HZ));
    }
    pub fn lpf_slope(&self) -> FilterSlope {
        FilterSlope::from_u8(self.lpf_slope.load(Ordering::Relaxed))
    }
    pub fn set_lpf_slope(&self, s: FilterSlope) {
        self.lpf_slope.store(s.to_u8(), Ordering::Relaxed);
    }

    pub fn notch_enabled(&self) -> bool {
        self.notch_enabled.load(Ordering::Relaxed)
    }
    pub fn set_notch_enabled(&self, v: bool) {
        self.notch_enabled.store(v, Ordering::Relaxed);
    }
    pub fn notch_hz(&self) -> f32 {
        load_f32(&self.notch_hz)
    }
    pub fn set_notch_hz(&self, v: f32) {
        let v = if v.is_finite() { v } else { DEFAULT_NOTCH_HZ };
        store_f32(&self.notch_hz, v.clamp(NOTCH_MIN_HZ, NOTCH_MAX_HZ));
    }
    pub fn notch_gain_db(&self) -> f32 {
        load_f32(&self.notch_gain_db)
    }
    pub fn set_notch_gain_db(&self, v: f32) {
        let v = if v.is_finite() { v } else { DEFAULT_NOTCH_DB };
        store_f32(&self.notch_gain_db, v.clamp(NOTCH_MIN_DB, NOTCH_MAX_DB));
    }
    pub fn notch_q(&self) -> f32 {
        load_f32(&self.notch_q)
    }
    pub fn set_notch_q(&self, v: f32) {
        let v = if v.is_finite() { v } else { DEFAULT_NOTCH_Q };
        store_f32(&self.notch_q, v.clamp(NOTCH_MIN_Q, NOTCH_MAX_Q));
    }

    pub fn invert(&self) -> bool {
        self.invert.load(Ordering::Relaxed)
    }
    pub fn set_invert(&self, v: bool) {
        self.invert.store(v, Ordering::Relaxed);
    }
    pub fn delay_ms(&self) -> f32 {
        load_f32(&self.delay_ms)
    }
    pub fn set_delay_ms(&self, v: f32) {
        let v = if v.is_finite() { v } else { 0.0 };
        store_f32(&self.delay_ms, v.clamp(0.0, MAX_DELAY_MS));
    }

    pub fn test_signal(&self) -> TestSignal {
        TestSignal::from_u8(self.test_signal.load(Ordering::Relaxed))
    }
    pub fn set_test_signal(&self, s: TestSignal) {
        self.test_signal.store(s as u8, Ordering::Relaxed);
    }

    pub fn peak(&self) -> f32 {
        load_f32(&self.peak)
    }
    fn set_peak(&self, v: f32) {
        store_f32(&self.peak, v.clamp(0.0, 16.0));
    }
    pub fn info(&self) -> Option<OutputInfo> {
        self.info.lock().clone()
    }
    pub fn set_info(&self, info: OutputInfo) {
        *self.info.lock() = Some(info);
    }
    pub fn clear_info(&self) {
        *self.info.lock() = None;
    }

    pub fn chain_params(&self) -> ChainParams {
        ChainParams {
            hpf_on: self.hpf_enabled(),
            hpf_hz: self.hpf_hz(),
            hpf_slope: self.hpf_slope(),
            lpf_on: self.lpf_enabled(),
            lpf_hz: self.lpf_hz(),
            lpf_slope: self.lpf_slope(),
            notch_on: self.notch_enabled(),
            notch_hz: self.notch_hz(),
            notch_gain_db: self.notch_gain_db(),
            notch_q: self.notch_q(),
            eq_on: self.eq_enabled(),
            bands: self.bands(),
        }
    }

    /// Remet EQ, filtres, anti-résonance, délai, balance, mono et polarité à plat
    /// (volume, mute et limiteur conservés).
    pub fn reset_processing(&self) {
        self.set_eq_enabled(true);
        self.set_bands(default_eq_bands());
        self.set_hpf_enabled(false);
        self.set_hpf_hz(80.0);
        self.set_hpf_slope(FilterSlope::Db12);
        self.set_lpf_enabled(false);
        self.set_lpf_hz(16_000.0);
        self.set_lpf_slope(FilterSlope::Db12);
        self.set_notch_enabled(false);
        self.set_notch_hz(DEFAULT_NOTCH_HZ);
        self.set_notch_gain_db(DEFAULT_NOTCH_DB);
        self.set_notch_q(DEFAULT_NOTCH_Q);
        self.set_invert(false);
        self.set_mono(false);
        self.set_balance(0.0);
        self.set_delay_ms(0.0);
    }
}

/// Générateur de signaux de calibration léger (bruit rose de Paul Kellet + sinus).
struct TestGen {
    rng: u32,
    b0: f32,
    b1: f32,
    b2: f32,
    b3: f32,
    b4: f32,
    b5: f32,
    b6: f32,
    phase: f32,
    sample_rate: f32,
}

impl TestGen {
    fn new(sample_rate: u32) -> Self {
        Self {
            rng: 0x1234_5678,
            b0: 0.0,
            b1: 0.0,
            b2: 0.0,
            b3: 0.0,
            b4: 0.0,
            b5: 0.0,
            b6: 0.0,
            phase: 0.0,
            sample_rate: sample_rate.max(1) as f32,
        }
    }

    #[inline]
    fn next_white(&mut self) -> f32 {
        // xorshift32
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }

    #[inline]
    fn next_pink(&mut self) -> f32 {
        let white = self.next_white();
        self.b0 = 0.99886 * self.b0 + white * 0.0555179;
        self.b1 = 0.99332 * self.b1 + white * 0.0750759;
        self.b2 = 0.96900 * self.b2 + white * 0.1538520;
        self.b3 = 0.86650 * self.b3 + white * 0.3104856;
        self.b4 = 0.55000 * self.b4 + white * 0.5329522;
        self.b5 = -0.7616 * self.b5 - white * 0.0168980;
        let out = self.b0 + self.b1 + self.b2 + self.b3 + self.b4 + self.b5 + self.b6 + white * 0.5362;
        self.b6 = white * 0.115926;
        out * 0.045
    }

    #[inline]
    fn next_sine(&mut self, freq_hz: f32) -> f32 {
        let v = (self.phase * 2.0 * PI).sin() * 0.18;
        self.phase += freq_hz / self.sample_rate;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        v
    }

    fn fill(&mut self, signal: TestSignal, resonance_hz: f32, out: &mut [[f32; 2]]) {
        match signal {
            TestSignal::Off => {}
            TestSignal::PinkNoise => {
                for dst in out.iter_mut() {
                    let v = self.next_pink();
                    *dst = [v, v];
                }
            }
            TestSignal::Sine100 => {
                for dst in out.iter_mut() {
                    let v = self.next_sine(100.0);
                    *dst = [v, v];
                }
            }
            TestSignal::Sine440 => {
                for dst in out.iter_mut() {
                    let v = self.next_sine(440.0);
                    *dst = [v, v];
                }
            }
            TestSignal::Sine1k => {
                for dst in out.iter_mut() {
                    let v = self.next_sine(1_000.0);
                    *dst = [v, v];
                }
            }
            TestSignal::LeftTest => {
                for dst in out.iter_mut() {
                    let v = self.next_sine(440.0);
                    *dst = [v, 0.0];
                }
            }
            TestSignal::RightTest => {
                for dst in out.iter_mut() {
                    let v = self.next_sine(440.0);
                    *dst = [0.0, v];
                }
            }
            TestSignal::ResonanceSweep => {
                let f = resonance_hz.clamp(NOTCH_MIN_HZ, NOTCH_MAX_HZ);
                for dst in out.iter_mut() {
                    // Sinus doux (amplitude 0,14) pour repérer une résonance sans brutaliser l'enceinte.
                    let v = self.next_sine(f) * (0.14 / 0.18);
                    *dst = [v, v];
                }
            }
        }
    }
}

/// Limiteur doux transparent jusqu'à ~−1 dBFS (0.89), puis saturation `tanh` vers 0.995.
#[inline]
pub fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.89;
    const CEIL: f32 = 0.995;
    const HEADROOM: f32 = CEIL - KNEE;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let compressed = KNEE + HEADROOM * ((ax - KNEE) / HEADROOM).tanh();
        compressed.copysign(x)
    }
}

/// Traitement par sortie : chaîne de filtres + mono + délai lissé + balance/polarité/gain lissés + limiteur.
struct OutputProcessor {
    chain: StereoChain,
    delay_line: Vec<[f32; 2]>,
    delay_write: usize,
    smooth_delay: f32,
    smooth_gain_l: f32,
    smooth_gain_r: f32,
    smooth_coeff: f32,
    peak_smooth: f32,
    sample_rate: u32,
    test_gen: TestGen,
    master_gain: Arc<AtomicU32>,
}

impl OutputProcessor {
    fn new(master_gain: Arc<AtomicU32>, sample_rate: u32) -> Self {
        let sr = sample_rate.max(1);
        let frames = (MAX_DELAY_MS * sr as f32 / 1000.0).ceil() as usize + 2;
        // Constante de lissage ~8 ms à la fréquence réelle (évite tout clic).
        let smooth_coeff = 1.0 - (-1.0 / (0.008 * sr as f32)).exp();
        Self {
            chain: StereoChain::new_with_sample_rate(sr),
            delay_line: vec![[0.0; 2]; frames],
            delay_write: 0,
            smooth_delay: 0.0,
            smooth_gain_l: 0.0,
            smooth_gain_r: 0.0,
            smooth_coeff,
            peak_smooth: 0.0,
            sample_rate: sr,
            test_gen: TestGen::new(sr),
            master_gain,
        }
    }

    fn process_block(
        &mut self,
        ctl: &OutputControl,
        input: &mut [[f32; 2]],
        out: &mut [[f32; 2]],
    ) -> f32 {
        let test = ctl.test_signal();
        if test != TestSignal::Off {
            self.test_gen.fill(test, ctl.notch_hz(), input);
        }

        self.chain.update(&ctl.chain_params());
        let mute = ctl.mute();
        let mono = ctl.mono();
        let limiter = ctl.limiter();
        let master = f32::from_bits(self.master_gain.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let out_gain = output_slider_to_gain(ctl.gain());
        let bal = ctl.balance().clamp(-1.0, 1.0);
        // Balance simple : atténue le canal opposé sans booster au-delà de 1.0.
        let bal_l = if bal > 0.0 { 1.0 - bal } else { 1.0 };
        let bal_r = if bal < 0.0 { 1.0 + bal } else { 1.0 };
        let sign = if ctl.invert() { -1.0 } else { 1.0 };

        let target_l = if mute { 0.0 } else { out_gain * master * bal_l * sign };
        let target_r = if mute { 0.0 } else { out_gain * master * bal_r * sign };
        let target_delay = (ctl.delay_ms() * 0.001 * self.sample_rate as f32)
            .clamp(0.0, (self.delay_line.len() - 2) as f32);
        let cap = self.delay_line.len();
        let alpha = self.smooth_coeff;
        let mut peak = 0.0f32;

        for (i, dst) in out.iter_mut().enumerate().take(input.len()) {
            let mut s = self.chain.process(input[i]);
            if mono {
                let m = 0.5 * (s[0] + s[1]);
                s = [m, m];
            }

            // Lissage de la ligne à retard (max ±0.25 frame/échantillon).
            let dd = target_delay - self.smooth_delay;
            if dd.abs() > 0.25 {
                self.smooth_delay += dd.clamp(-0.25, 0.25);
            } else {
                self.smooth_delay = target_delay;
            }

            if self.smooth_delay > 0.001 || target_delay > 0.001 {
                let w = self.delay_write;
                self.delay_line[w] = s;
                let d_int = self.smooth_delay.floor() as usize;
                let frac = self.smooth_delay - d_int as f32;
                let r0 = (w + cap - d_int) % cap;
                let r1 = (w + cap - (d_int + 1)) % cap;
                let a = self.delay_line[r0];
                let b = self.delay_line[r1];
                s = [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac];
                self.delay_write = (w + 1) % cap;
            }

            // Lissage sans clic des gains L/R (mute, volume, balance, polarité).
            self.smooth_gain_l += (target_l - self.smooth_gain_l) * alpha;
            self.smooth_gain_r += (target_r - self.smooth_gain_r) * alpha;
            if (target_l - self.smooth_gain_l).abs() < 1e-5 {
                self.smooth_gain_l = target_l;
            }
            if (target_r - self.smooth_gain_r).abs() < 1e-5 {
                self.smooth_gain_r = target_r;
            }

            s[0] *= self.smooth_gain_l;
            s[1] *= self.smooth_gain_r;
            if limiter {
                s[0] = soft_limit(s[0]);
                s[1] = soft_limit(s[1]);
            }
            peak = peak.max(s[0].abs()).max(s[1].abs());
            *dst = s;
        }

        if peak >= self.peak_smooth {
            self.peak_smooth = peak;
        } else {
            self.peak_smooth *= 0.90;
        }
        self.peak_smooth.min(16.0)
    }
}

struct EventHandle(HANDLE);
impl Drop for EventHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct MmcssGuard(HANDLE);
impl Drop for MmcssGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

fn boost_audio_thread() -> Option<MmcssGuard> {
    let mut index = 0u32;
    let handle =
        unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut index) }.ok()?;
    let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) };
    Some(MmcssGuard(handle))
}

fn create_high_res_timer() -> Option<EventHandle> {
    let h = unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    }
    .or_else(|_| unsafe {
        CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0)
    })
    .ok()?;
    Some(EventHandle(h))
}

fn wait_high_res(timer: Option<&EventHandle>, wait_us: u64) {
    if let Some(t) = timer {
        let due_100ns: i64 = -((wait_us as i64).saturating_mul(10));
        // lperiod = 0 obligatoire avec CREATE_WAITABLE_TIMER_HIGH_RESOLUTION.
        if unsafe { SetWaitableTimer(t.0, &due_100ns, 0, None, None, false) }.is_ok() {
            let _ = unsafe { WaitForSingleObject(t.0, 25) };
            return;
        }
    }
    std::thread::sleep(std::time::Duration::from_micros(wait_us));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamDelivery {
    SharedEvent,
    ExclusivePush,
    ExclusiveEvent,
}

struct StreamSetup {
    delivery: StreamDelivery,
    encoding: OutputEncoding,
    sample_rate: u32,
    buffer_frames: u32,
    info: OutputInfo,
}

fn init_shared(client: &IAudioClient, latency: LatencyMode) -> Result<StreamSetup, String> {
    // Ouvre à la fréquence native Windows (évite le rééchantillonneur système vers 48 kHz).
    let mix_rate = unsafe { client.GetMixFormat() }
        .ok()
        .map(|ptr| {
            let parsed = parse_wave_format(ptr).ok().map(|f| f.sample_rate);
            unsafe { CoTaskMemFree(Some(ptr as _)) };
            parsed
        })
        .flatten()
        .filter(|&r| (44_100..=384_000).contains(&r))
        .unwrap_or(SAMPLE_RATE);

    let rates: Vec<u32> = if mix_rate != SAMPLE_RATE {
        vec![mix_rate, SAMPLE_RATE]
    } else {
        vec![SAMPLE_RATE]
    };

    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let mut last_err = String::new();

    for rate in rates {
        let ext = extensible_format(rate, 2, 32, 32, true);
        let simple = pcm_simple(rate, 2, 32, true);
        let wf_candidates: [*const WAVEFORMATEX; 2] = [
            &ext as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX,
            &simple as *const WAVEFORMATEX,
        ];

        for wf in wf_candidates {
            let mut period_frames = 0u32;
            let mut low_latency_ok = false;

            if let Ok(c3) = client.cast::<IAudioClient3>() {
                let mut default_period = 0u32;
                let mut fundamental = 0u32;
                let mut min_period = 0u32;
                let mut max_period = 0u32;
                let got = unsafe {
                    c3.GetSharedModeEnginePeriod(
                        wf,
                        &mut default_period,
                        &mut fundamental,
                        &mut min_period,
                        &mut max_period,
                    )
                };
                if got.is_ok() {
                    let want = match latency {
                        LatencyMode::Low => min_period,
                        _ => default_period,
                    };
                    if want > 0 && unsafe { c3.InitializeSharedAudioStream(flags, want, wf, None) }.is_ok() {
                        period_frames = want;
                        low_latency_ok = latency == LatencyMode::Low && want <= min_period.max(1);
                    }
                }
            }

            if period_frames == 0 {
                let ms: i64 = match latency {
                    LatencyMode::Low => 20,
                    LatencyMode::Balanced => 40,
                    LatencyMode::Safe => 80,
                };
                match unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, ms * 10_000, 0, wf, None) } {
                    Ok(()) => {
                        let mut default_period = 0i64;
                        let mut min_period = 0i64;
                        let _ = unsafe {
                            client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period))
                        };
                        period_frames = ((default_period.max(1) as f64 / 10_000_000.0) * rate as f64)
                            .round()
                            .max(1.0) as u32;
                        low_latency_ok = latency == LatencyMode::Low;
                    }
                    Err(e) => {
                        last_err = e.to_string();
                        continue;
                    }
                }
            }

            let buffer_frames = unsafe { client.GetBufferSize() }
                .map_err(|e| format!("taille de tampon WASAPI inconnue : {e}"))?;
            let mode_label = if low_latency_ok {
                "Partagé · basse latence"
            } else {
                "Partagé"
            }
            .to_string();
            let info = OutputInfo {
                mode_label,
                format_label: OutputEncoding::F32.quality_label(rate),
                compact_format_label: OutputEncoding::F32.compact_label(rate),
                sample_rate: rate,
                period_frames,
                buffer_frames,
                target_lag_ms: latency.target_ms() as f32,
            };
            return Ok(StreamSetup {
                delivery: StreamDelivery::SharedEvent,
                encoding: OutputEncoding::F32,
                sample_rate: rate,
                buffer_frames,
                info,
            });
        }
    }

    Err(format!("initialisation WASAPI partagée impossible : {last_err}"))
}

#[derive(Clone, Copy)]
enum ExclusiveWaveFmt {
    Extensible(WAVEFORMATEXTENSIBLE),
    Simple(WAVEFORMATEX),
}

impl ExclusiveWaveFmt {
    fn as_ptr(&self) -> *const WAVEFORMATEX {
        match self {
            ExclusiveWaveFmt::Extensible(e) => e as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX,
            ExclusiveWaveFmt::Simple(s) => s as *const WAVEFORMATEX,
        }
    }
}

const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_HR: i32 = 0x8889_0019_u32 as i32;

fn exclusive_push_buffer_candidates(latency: LatencyMode, default_period: i64) -> Vec<i64> {
    let def_p = default_period.max(10_000);
    let raw: Vec<i64> = match latency {
        LatencyMode::Low => vec![
            def_p.saturating_mul(3).max(300_000),
            def_p.saturating_mul(4).max(400_000),
            def_p.saturating_mul(2).max(200_000),
        ],
        LatencyMode::Balanced => vec![
            def_p.saturating_mul(5).max(500_000),
            def_p.saturating_mul(4).max(400_000),
            def_p.saturating_mul(6).max(600_000),
            def_p.saturating_mul(3).max(300_000),
        ],
        LatencyMode::Safe => vec![
            def_p.saturating_mul(8).max(800_000),
            def_p.saturating_mul(6).max(600_000),
            def_p.saturating_mul(10).max(1_000_000),
            def_p.saturating_mul(4).max(400_000),
        ],
    };
    let mut out = Vec::with_capacity(raw.len());
    for b in raw {
        if !out.contains(&b) {
            out.push(b);
        }
    }
    out
}

fn exclusive_push_wait_us(buffer_frames: u32, sample_rate: u32) -> u64 {
    let buffer_us = (buffer_frames as u64).saturating_mul(1_000_000) / sample_rate.max(1) as u64;
    (buffer_us / 5).clamp(3_000, 8_000)
}

fn exclusive_period_candidates(latency: LatencyMode, default_period: i64, min_period: i64) -> Vec<i64> {
    let min_p = min_period.max(1);
    let def_p = default_period.max(min_p);
    let raw: Vec<i64> = match latency {
        // Utilise d'abord la période par défaut du pilote (~10 ms, zéro mixeur Windows)
        // plutôt que min_period (ex. 2,7 ms) qui sature au moindre pic DPC.
        LatencyMode::Low => vec![def_p, def_p.saturating_mul(2), min_p],
        LatencyMode::Balanced => vec![def_p.max(100_000), def_p.saturating_mul(2), def_p, min_p],
        LatencyMode::Safe => vec![
            def_p.saturating_mul(2).max(200_000),
            def_p.max(100_000),
            def_p,
            min_p,
        ],
    };
    let mut out = Vec::with_capacity(raw.len());
    for p in raw {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn init_exclusive(
    device: &IMMDevice,
    latency: LatencyMode,
) -> Result<(IAudioClient, StreamSetup), String> {
    let probe_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("activation de la sortie impossible : {e}"))?;

    const RATES: [u32; 8] = [
        384_000, 352_800, 192_000, 176_400, 96_000, 88_200, 48_000, 44_100,
    ];
    // Priorité qualité maximale : d'abord les formats ≥ 24 bits (meilleur taux en tête),
    // puis seulement le 16 bits si le matériel ne supporte rien de supérieur.
    const HIRES_ENCODINGS: [OutputEncoding; 4] = [
        OutputEncoding::F32,
        OutputEncoding::I32,
        OutputEncoding::I24In32,
        OutputEncoding::I24Packed,
    ];
    const FALLBACK_ENCODINGS: [OutputEncoding; 1] = [OutputEncoding::I16];

    let mut candidates: Vec<(u32, OutputEncoding, ExclusiveWaveFmt)> = Vec::new();
    for tier in [HIRES_ENCODINGS.as_slice(), FALLBACK_ENCODINGS.as_slice()] {
        for &rate in &RATES {
            for &enc in tier {
                let (vb, cb, is_float) = enc.spec();
                let ext = ExclusiveWaveFmt::Extensible(extensible_format(rate, 2, vb, cb, is_float));
                if unsafe {
                    probe_client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, ext.as_ptr(), None)
                }
                .0 == 0
                {
                    candidates.push((rate, enc, ext));
                    continue;
                }
                if matches!(enc, OutputEncoding::F32 | OutputEncoding::I32 | OutputEncoding::I16) {
                    let simple = ExclusiveWaveFmt::Simple(pcm_simple(rate, 2, cb, is_float));
                    if unsafe {
                        probe_client.IsFormatSupported(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            simple.as_ptr(),
                            None,
                        )
                    }
                    .0 == 0
                    {
                        candidates.push((rate, enc, simple));
                    }
                }
            }
        }
    }

    let mut default_period = 0i64;
    let mut min_period = 0i64;
    unsafe { probe_client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) }
        .map_err(|e| format!("période du périphérique inconnue : {e}"))?;
    drop(probe_client);

    let push_buffers = exclusive_push_buffer_candidates(latency, default_period);
    let event_periods = exclusive_period_candidates(latency, default_period, min_period);
    let mut last_err = String::new();

    for (rate, encoding, wf) in candidates {
        // Essai 1 : WASAPI Exclusif Push (timer-driven, flags=0, hnsPeriodicity=0).
        // Tampon circulaire matériel 30–80 ms immunisé contre l'inversion ping-pong DMA.
        for &hns_buf in &push_buffers {
            let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
                continue;
            };
            let init = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    0,
                    hns_buf,
                    0,
                    wf.as_ptr(),
                    None,
                )
            };
            match init {
                Ok(()) => {
                    let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|e| {
                        format!("taille de tampon exclusif inconnue : {e}")
                    })?;
                    let period_frames = ((default_period.max(1) as f64 / 10_000_000.0)
                        * rate as f64)
                        .round()
                        .max(1.0) as u32;
                    let info = OutputInfo {
                        mode_label: "Exclusif · push".into(),
                        format_label: encoding.quality_label(rate),
                        compact_format_label: encoding.compact_label(rate),
                        sample_rate: rate,
                        period_frames,
                        buffer_frames,
                        target_lag_ms: latency.target_ms() as f32,
                    };
                    return Ok((
                        client,
                        StreamSetup {
                            delivery: StreamDelivery::ExclusivePush,
                            encoding,
                            sample_rate: rate,
                            buffer_frames,
                            info,
                        },
                    ));
                }
                Err(e) if e.code().0 == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_HR => {
                    if let Ok(aligned_frames) = unsafe { client.GetBufferSize() } {
                        let aligned_hns =
                            ((aligned_frames as f64 * 10_000_000.0 / rate as f64) + 0.5) as i64;
                        drop(client);
                        if let Ok(client2) =
                            unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
                        {
                            let retry = unsafe {
                                client2.Initialize(
                                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                                    0,
                                    aligned_hns,
                                    0,
                                    wf.as_ptr(),
                                    None,
                                )
                            };
                            if retry.is_ok() {
                                let buffer_frames = unsafe { client2.GetBufferSize() }
                                    .unwrap_or(aligned_frames);
                                let period_frames = ((default_period.max(1) as f64 / 10_000_000.0)
                                    * rate as f64)
                                    .round()
                                    .max(1.0) as u32;
                                let info = OutputInfo {
                                    mode_label: "Exclusif · push".into(),
                                    format_label: encoding.quality_label(rate),
                                    compact_format_label: encoding.compact_label(rate),
                                    sample_rate: rate,
                                    period_frames,
                                    buffer_frames,
                                    target_lag_ms: latency.target_ms() as f32,
                                };
                                return Ok((
                                    client2,
                                    StreamSetup {
                                        delivery: StreamDelivery::ExclusivePush,
                                        encoding,
                                        sample_rate: rate,
                                        buffer_frames,
                                        info,
                                    },
                                ));
                            } else if let Err(e2) = retry {
                                last_err = e2.to_string();
                            }
                        }
                    }
                }
                Err(e) => last_err = e.to_string(),
            }
        }

        // Essai 2 (repli sur le même format) : Exclusif Event-Driven (hnsBufferDuration == hnsPeriodicity).
        for &hns_period in &event_periods {
            let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
                continue;
            };
            // Contrat WASAPI Exclusif Event-Driven : hnsBufferDuration == hnsPeriodicity.
            let init = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    hns_period,
                    hns_period,
                    wf.as_ptr(),
                    None,
                )
            };
            match init {
                Ok(()) => {
                    let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|e| {
                        format!("taille de tampon exclusif inconnue : {e}")
                    })?;
                    let info = OutputInfo {
                        mode_label: "Exclusif · event".into(),
                        format_label: encoding.quality_label(rate),
                        compact_format_label: encoding.compact_label(rate),
                        sample_rate: rate,
                        // Nombre exact de frames DMA (jamais un arrondi flottant).
                        period_frames: buffer_frames,
                        buffer_frames,
                        target_lag_ms: latency.target_ms() as f32,
                    };
                    return Ok((
                        client,
                        StreamSetup {
                            delivery: StreamDelivery::ExclusiveEvent,
                            encoding,
                            sample_rate: rate,
                            buffer_frames,
                            info,
                        },
                    ));
                }
                Err(e) if e.code().0 == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_HR => {
                    // Réalignement obligatoire Windows pour certains DAC USB / HDAudio.
                    if let Ok(aligned_frames) = unsafe { client.GetBufferSize() } {
                        let aligned_hns =
                            ((aligned_frames as f64 * 10_000_000.0 / rate as f64) + 0.5) as i64;
                        drop(client);
                        if let Ok(client2) =
                            unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
                        {
                            let retry = unsafe {
                                client2.Initialize(
                                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                    aligned_hns,
                                    aligned_hns,
                                    wf.as_ptr(),
                                    None,
                                )
                            };
                            if retry.is_ok() {
                                let buffer_frames = unsafe { client2.GetBufferSize() }
                                    .unwrap_or(aligned_frames);
                                let info = OutputInfo {
                                    mode_label: "Exclusif · event".into(),
                                    format_label: encoding.quality_label(rate),
                                    compact_format_label: encoding.compact_label(rate),
                                    sample_rate: rate,
                                    period_frames: buffer_frames,
                                    buffer_frames,
                                    target_lag_ms: latency.target_ms() as f32,
                                };
                                return Ok((
                                    client2,
                                    StreamSetup {
                                        delivery: StreamDelivery::ExclusiveEvent,
                                        encoding,
                                        sample_rate: rate,
                                        buffer_frames,
                                        info,
                                    },
                                ));
                            } else if let Err(e2) = retry {
                                last_err = e2.to_string();
                            }
                        }
                    }
                }
                Err(e) => last_err = e.to_string(),
            }
        }
    }

    Err(format!(
        "mode exclusif refusé par le périphérique ({}). Utilisez le mode partagé.{}",
        if last_err.is_empty() {
            "aucun format supporté"
        } else {
            "initialisation impossible"
        },
        if last_err.is_empty() {
            String::new()
        } else {
            format!(" Détail : {last_err}")
        }
    ))
}

/// Mixe tous les taps assignés à cette sortie dans `mix_buf` (au taux de la sortie).
fn mix_taps(
    taps: &TapList,
    states: &mut HashMap<String, ReadState>,
    target_lag_ms: f64,
    out_sample_rate: u32,
    mix_buf: &mut [[f32; 2]],
    tmp_buf: &mut [[f32; 2]],
) {
    mix_buf.fill([0.0; 2]);
    let list = taps.read();
    if list.is_empty() {
        states.clear();
        return;
    }
    // Nettoie les curseurs des taps supprimés.
    if states.len() > list.len() {
        states.retain(|id, _| list.iter().any(|t| &t.tap_id == id));
    }
    for tap in list.iter() {
        let state = if let Some(s) = states.get_mut(&tap.tap_id) {
            s
        } else {
            states.entry(tap.tap_id.clone()).or_default()
        };
        if tap.mute.load(Ordering::Relaxed) {
            // Avance quand même le curseur pour éviter une désynchronisation au démute.
            let _ = tap
                .hub
                .read_live_frames_at_rate(state, target_lag_ms, out_sample_rate, tmp_buf);
            continue;
        }
        let n = tap
            .hub
            .read_live_frames_at_rate(state, target_lag_ms, out_sample_rate, tmp_buf);
        if n == 0 {
            continue;
        }
        let db = f32::from_bits(tap.gain_db.load(Ordering::Relaxed));
        let g = 10f32.powf(db.clamp(-24.0, 24.0) / 20.0);
        for (dst, src) in mix_buf.iter_mut().zip(tmp_buf.iter()).take(n) {
            dst[0] += src[0] * g;
            dst[1] += src[1] * g;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_block(
    render: &IAudioRenderClient,
    ctl: &OutputControl,
    taps: &TapList,
    tap_states: &mut HashMap<String, ReadState>,
    processor: &mut OutputProcessor,
    encoding: OutputEncoding,
    out_sample_rate: u32,
    target_lag_ms: f64,
    scratch_in: &mut [[f32; 2]],
    scratch_tmp: &mut [[f32; 2]],
    scratch_out: &mut [[f32; 2]],
    n: usize,
) -> Result<usize, String> {
    mix_taps(
        taps,
        tap_states,
        target_lag_ms,
        out_sample_rate,
        &mut scratch_in[..n],
        &mut scratch_tmp[..n],
    );
    let peak = processor.process_block(ctl, &mut scratch_in[..n], &mut scratch_out[..n]);
    ctl.set_peak(peak);
    let data = unsafe { render.GetBuffer(n as u32) }
        .map_err(|e| format!("GetBuffer WASAPI impossible : {e}"))?;
    unsafe { write_stereo_frames_encoded(data, &scratch_out[..n], encoding) };
    unsafe { render.ReleaseBuffer(n as u32, 0) }
        .map_err(|e| format!("ReleaseBuffer WASAPI impossible : {e}"))?;
    Ok(n)
}

#[allow(clippy::too_many_arguments)]
fn fill_available(
    client: &IAudioClient,
    render: &IAudioRenderClient,
    ctl: &OutputControl,
    taps: &TapList,
    tap_states: &mut HashMap<String, ReadState>,
    processor: &mut OutputProcessor,
    encoding: OutputEncoding,
    out_sample_rate: u32,
    buffer_frames: u32,
    target_lag_ms: f64,
    scratch_in: &mut [[f32; 2]],
    scratch_tmp: &mut [[f32; 2]],
    scratch_out: &mut [[f32; 2]],
) -> Result<usize, String> {
    let padding = unsafe { client.GetCurrentPadding() }
        .map_err(|e| format!("lecture du padding WASAPI impossible : {e}"))?;
    let mut remaining = buffer_frames.saturating_sub(padding) as usize;
    let block_cap = scratch_in.len();
    let mut written_total = 0usize;
    while remaining > 0 {
        let n = remaining.min(block_cap);
        written_total += write_block(
            render,
            ctl,
            taps,
            tap_states,
            processor,
            encoding,
            out_sample_rate,
            target_lag_ms,
            scratch_in,
            scratch_tmp,
            scratch_out,
            n,
        )?;
        remaining -= n;
    }
    Ok(written_total)
}

fn write_exclusive_silence(
    render: &IAudioRenderClient,
    frames: u32,
    encoding: OutputEncoding,
) -> Result<(), String> {
    let data = unsafe { render.GetBuffer(frames) }
        .map_err(|e| format!("GetBuffer (silence exclusif) impossible : {e}"))?;
    let bytes = frames as usize * encoding.frame_bytes();
    unsafe { std::ptr::write_bytes(data, 0, bytes) };
    unsafe { render.ReleaseBuffer(frames, 0) }
        .map_err(|e| format!("ReleaseBuffer (silence exclusif) impossible : {e}"))?;
    Ok(())
}

/// Corps du thread de sortie. Retourne une erreur fatale ou `Ok(())` après un arrêt demandé.
pub fn run_output(
    device_id: &str,
    ctl: &Arc<OutputControl>,
    taps: &TapList,
    mode: StreamMode,
    latency: LatencyMode,
    stop: &Arc<AtomicBool>,
    master_gain: &Arc<AtomicU32>,
) -> Result<(), String> {
    run_output_inner(device_id, ctl, taps, mode, latency, stop, master_gain, None)
}

#[allow(clippy::too_many_arguments)]
fn run_output_inner(
    device_id: &str,
    ctl: &Arc<OutputControl>,
    taps: &TapList,
    mode: StreamMode,
    latency: LatencyMode,
    stop: &Arc<AtomicBool>,
    master_gain: &Arc<AtomicU32>,
    wake: Option<&Arc<dyn Fn() + Send + Sync>>,
) -> Result<(), String> {
    let _com = ComGuard::new();
    let _mmcss = boost_audio_thread();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur WASAPI indisponible : {e}"))?;
    let device = open_device(&enumerator, device_id)?;

    let (client, setup) = match mode {
        StreamMode::Shared => {
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(|e| format!("activation de la sortie impossible : {e}"))?;
            let setup = init_shared(&client, latency)?;
            (client, setup)
        }
        StreamMode::Exclusive => init_exclusive(&device, latency)?,
    };

    let event = if setup.delivery != StreamDelivery::ExclusivePush {
        let ev = EventHandle(
            unsafe { CreateEventW(None, false, false, None) }
                .map_err(|e| format!("création de l'événement audio impossible : {e}"))?,
        );
        unsafe { client.SetEventHandle(ev.0) }
            .map_err(|e| format!("SetEventHandle WASAPI impossible : {e}"))?;
        Some(ev)
    } else {
        None
    };
    let render: IAudioRenderClient = unsafe { client.GetService() }
        .map_err(|e| format!("service de rendu WASAPI indisponible : {e}"))?;

    ctl.set_info(setup.info.clone());
    let target_lag_ms = latency.target_ms();
    let scratch_len = MAX_CALLBACK_FRAMES.max(setup.buffer_frames as usize);
    let mut tap_states: HashMap<String, ReadState> = HashMap::new();
    let mut processor = OutputProcessor::new(master_gain.clone(), setup.sample_rate);
    let mut scratch_in = vec![[0.0f32; 2]; scratch_len];
    let mut scratch_tmp = vec![[0.0f32; 2]; scratch_len];
    let mut scratch_out = vec![[0.0f32; 2]; scratch_len];

    let result = (|| -> Result<(), String> {
        match setup.delivery {
            StreamDelivery::ExclusivePush => {
                write_exclusive_silence(&render, setup.buffer_frames, setup.encoding)?;
                unsafe { client.Start() }
                    .map_err(|e| format!("démarrage du flux impossible : {e}"))?;
                if let Some(cb) = wake {
                    cb();
                }

                let timer = create_high_res_timer();
                let wait_us = exclusive_push_wait_us(setup.buffer_frames, setup.sample_rate);
                let mut idle_ticks = 0u32;

                while !stop.load(Ordering::Acquire) {
                    wait_high_res(timer.as_ref(), wait_us);
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let written = fill_available(
                        &client,
                        &render,
                        ctl,
                        taps,
                        &mut tap_states,
                        &mut processor,
                        setup.encoding,
                        setup.sample_rate,
                        setup.buffer_frames,
                        target_lag_ms,
                        &mut scratch_in,
                        &mut scratch_tmp,
                        &mut scratch_out,
                    )?;
                    if written == 0 {
                        idle_ticks = idle_ticks.saturating_add(1);
                        if (idle_ticks as u64).saturating_mul(wait_us) > 600_000 {
                            return Err(
                                "flux exclusif push figé (tampon matériel immobile)".into(),
                            );
                        }
                    } else {
                        idle_ticks = 0;
                    }
                }
            }
            StreamDelivery::ExclusiveEvent => {
                let ev = event.as_ref().expect("event requis en mode exclusif event");
                write_exclusive_silence(&render, setup.buffer_frames, setup.encoding)?;
                unsafe { client.Start() }
                    .map_err(|e| format!("démarrage du flux impossible : {e}"))?;
                if let Some(cb) = wake {
                    cb();
                }

                let period_dur = std::time::Duration::from_secs_f64(
                    setup.buffer_frames as f64 / setup.sample_rate.max(1) as f64,
                );
                let stall_threshold = (period_dur * 2 + std::time::Duration::from_millis(5))
                    .max(std::time::Duration::from_millis(22));
                let mut last_wake = std::time::Instant::now();
                let mut consecutive_timeouts = 0u32;

                while !stop.load(Ordering::Acquire) {
                    let wait = unsafe { WaitForSingleObject(ev.0, 25) };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if wait == WAIT_OBJECT_0 {
                        consecutive_timeouts = 0;
                        let now = std::time::Instant::now();
                        let gap = now.saturating_duration_since(last_wake);
                        last_wake = now;
                        if gap > stall_threshold {
                            crate::logger::warn(format!(
                                "Délai DMA exclusif dépassé ({} ms) : réinitialisation propre du tampon.",
                                gap.as_millis()
                            ));
                            let _ = unsafe { client.Stop() };
                            let _ = unsafe { client.Reset() };
                            let _ = unsafe { ResetEvent(ev.0) };
                            write_exclusive_silence(&render, setup.buffer_frames, setup.encoding)?;
                            unsafe { client.Start() }.map_err(|e| {
                                format!("redémarrage du flux exclusif impossible : {e}")
                            })?;
                            last_wake = std::time::Instant::now();
                            continue;
                        }
                        let write_started = std::time::Instant::now();
                        // Toujours 1 seul GetBuffer/ReleaseBuffer de exactement buffer_frames.
                        write_block(
                            &render,
                            ctl,
                            taps,
                            &mut tap_states,
                            &mut processor,
                            setup.encoding,
                            setup.sample_rate,
                            target_lag_ms,
                            &mut scratch_in,
                            &mut scratch_tmp,
                            &mut scratch_out,
                            setup.buffer_frames as usize,
                        )?;
                        let write_elapsed = write_started.elapsed();
                        if write_elapsed > period_dur {
                            crate::logger::warn(format!(
                                "Écriture DMA exclusive préemptée ({} ms) : réinitialisation propre du tampon.",
                                write_elapsed.as_millis()
                            ));
                            let _ = unsafe { client.Stop() };
                            let _ = unsafe { client.Reset() };
                            let _ = unsafe { ResetEvent(ev.0) };
                            write_exclusive_silence(&render, setup.buffer_frames, setup.encoding)?;
                            unsafe { client.Start() }.map_err(|e| {
                                format!("redémarrage du flux exclusif impossible : {e}")
                            })?;
                            last_wake = std::time::Instant::now();
                        }
                    } else {
                        consecutive_timeouts += 1;
                        if consecutive_timeouts >= 20 {
                            return Err("flux exclusif figé (aucun signal DMA)".into());
                        }
                    }
                }
            }
            StreamDelivery::SharedEvent => {
                let ev = event.as_ref().expect("event requis en mode partagé");
                fill_available(
                    &client,
                    &render,
                    ctl,
                    taps,
                    &mut tap_states,
                    &mut processor,
                    setup.encoding,
                    setup.sample_rate,
                    setup.buffer_frames,
                    target_lag_ms,
                    &mut scratch_in,
                    &mut scratch_tmp,
                    &mut scratch_out,
                )?;
                unsafe { client.Start() }
                    .map_err(|e| format!("démarrage du flux impossible : {e}"))?;
                if let Some(cb) = wake {
                    cb();
                }

                while !stop.load(Ordering::Acquire) {
                    let _ = unsafe { WaitForSingleObject(ev.0, 25) };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    fill_available(
                        &client,
                        &render,
                        ctl,
                        taps,
                        &mut tap_states,
                        &mut processor,
                        setup.encoding,
                        setup.sample_rate,
                        setup.buffer_frames,
                        target_lag_ms,
                        &mut scratch_in,
                        &mut scratch_tmp,
                        &mut scratch_out,
                    )?;
                }
            }
        }
        Ok(())
    })();

    let _ = unsafe { client.Stop() };
    ctl.set_peak(0.0);
    result
}

fn sleep_interruptible(stop: &AtomicBool, total: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + total;
    loop {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(std::time::Duration::from_millis(20));
        std::thread::sleep(step);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn output_thread_main(
    device_id: String,
    ctl: Arc<OutputControl>,
    taps: TapList,
    mode: StreamMode,
    latency: LatencyMode,
    stop: Arc<AtomicBool>,
    events: crossbeam_channel::Sender<EngineEvent>,
    master_gain: Arc<AtomicU32>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    const QUICK_RETRY_DELAYS_MS: [u64; 2] = [200, 400];
    let mut quick_retries = 0u32;

    let final_err = loop {
        ctl.clear_info();
        let attempt_started = std::time::Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_output_inner(
                &device_id,
                &ctl,
                &taps,
                mode,
                latency,
                &stop,
                &master_gain,
                wake.as_ref(),
            )
        }));
        let had_started = ctl.info().is_some();
        ctl.set_peak(0.0);

        let err = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_) => Some("le thread audio a planté (panique interne)".to_string()),
        };

        let Some(e) = err else {
            break None;
        };
        if stop.load(Ordering::Acquire) {
            break None;
        }

        // Si le flux avait tourné de façon stable (>5 s), repart de zéro sur le quota rapide.
        if had_started && attempt_started.elapsed() >= std::time::Duration::from_secs(5) {
            quick_retries = 0;
        }

        if had_started && (quick_retries as usize) < QUICK_RETRY_DELAYS_MS.len() {
            let delay_ms = QUICK_RETRY_DELAYS_MS[quick_retries as usize];
            quick_retries += 1;
            crate::logger::warn(format!(
                "Sortie interrompue ({e}) : reconnexion automatique immédiate dans {delay_ms} ms…"
            ));
            if sleep_interruptible(&stop, std::time::Duration::from_millis(delay_ms)) {
                break None;
            }
            continue;
        }

        break Some(e);
    };

    ctl.clear_info();
    if let Some(e) = final_err {
        if !stop.load(Ordering::Acquire) {
            let _ = events.send(EngineEvent::OutputStopped {
                id: device_id,
                error: Some(e),
            });
            if let Some(cb) = wake {
                cb();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_settled(ctl: &OutputControl, master: f32, input_val: [f32; 2]) -> [f32; 2] {
        let master_gain = Arc::new(AtomicU32::new(master.to_bits()));
        let mut proc = OutputProcessor::new(master_gain, SAMPLE_RATE);
        let mut input = vec![input_val; 2048];
        let mut out = vec![[0.0f32; 2]; 2048];
        proc.process_block(ctl, &mut input, &mut out);
        out[2047]
    }

    #[test]
    fn perceptual_master_and_output_gain_work() {
        let ctl = OutputControl::new();
        ctl.set_eq_enabled(false);
        ctl.set_limiter(false);
        ctl.set_gain(1.0);
        let full = render_settled(&ctl, 1.0, [0.8, 0.8])[0];
        let half_master = render_settled(&ctl, super::super::volume::master_slider_to_gain(0.5), [0.8, 0.8])[0];
        assert!(
            (half_master / full - 0.5f32.powf(2.4)).abs() < 0.02,
            "half={half_master} full={full}"
        );
    }

    #[test]
    fn mono_and_balance_behave_correctly() {
        let ctl = OutputControl::new();
        ctl.set_eq_enabled(false);
        ctl.set_mono(true);
        let m = render_settled(&ctl, 1.0, [0.8, 0.0]);
        assert!((m[0] - 0.4).abs() < 0.02);
        assert!((m[1] - 0.4).abs() < 0.02);

        ctl.set_mono(false);
        ctl.set_balance(1.0); // tout à droite
        let r = render_settled(&ctl, 1.0, [0.6, 0.6]);
        assert!(r[0].abs() < 0.01);
        assert!((r[1] - 0.6).abs() < 0.02);
    }

    #[test]
    fn soft_limiter_preserves_below_knee_and_caps_above() {
        assert_eq!(soft_limit(0.5), 0.5);
        assert_eq!(soft_limit(-0.85), -0.85);
        let hot = soft_limit(5.0);
        assert!(hot > 0.89 && hot < 1.0, "hot={hot}");
        assert!(soft_limit(-5.0) > -1.0);
    }

    #[test]
    fn lpf_accepts_20hz_subwoofer_range() {
        let ctl = OutputControl::new();
        ctl.set_lpf_hz(20.0);
        assert_eq!(ctl.lpf_hz(), 20.0);
        ctl.set_lpf_hz(80.0);
        assert_eq!(ctl.lpf_hz(), 80.0);
    }

    #[test]
    fn test_signal_generator_emits_audio() {
        let ctl = OutputControl::new();
        ctl.set_eq_enabled(false);
        ctl.set_test_signal(TestSignal::Sine440);
        let master_gain = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let mut proc = OutputProcessor::new(master_gain, SAMPLE_RATE);
        let mut input = vec![[0.0f32; 2]; 2048];
        let mut out = vec![[0.0f32; 2]; 2048];
        let peak = proc.process_block(&ctl, &mut input, &mut out);
        assert!(peak > 0.1 && peak < 0.25, "peak={peak}");
    }

    #[test]
    fn output_processor_works_at_192khz() {
        let ctl = OutputControl::new();
        ctl.set_eq_enabled(false);
        ctl.set_lpf_enabled(true);
        ctl.set_lpf_hz(80.0);
        ctl.set_lpf_slope(FilterSlope::Db24);
        ctl.set_test_signal(TestSignal::Sine440);
        let master_gain = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let mut proc = OutputProcessor::new(master_gain, 192_000);
        let mut input = vec![[0.0f32; 2]; 8192];
        let mut out = vec![[0.0f32; 2]; 8192];
        let peak = proc.process_block(&ctl, &mut input, &mut out);
        // Un sinus 440 Hz (amplitude 0.18) après LPF 80 Hz LR4 à 192 kHz doit être très atténué.
        assert!(peak.is_finite() && peak < 0.01, "peak={peak}");
    }

    #[test]
    fn exclusive_periods_prefer_stable_default_and_dedup() {
        let low = exclusive_period_candidates(LatencyMode::Low, 100_000, 26_667);
        assert_eq!(low, vec![100_000, 200_000, 26_667]);

        let bal = exclusive_period_candidates(LatencyMode::Balanced, 100_000, 26_667);
        assert_eq!(bal, vec![100_000, 200_000, 26_667]);

        let safe = exclusive_period_candidates(LatencyMode::Safe, 100_000, 26_667);
        assert_eq!(safe, vec![200_000, 100_000, 26_667]);

        let equal = exclusive_period_candidates(LatencyMode::Low, 100_000, 100_000);
        assert_eq!(equal, vec![100_000, 200_000]);
    }

    #[test]
    fn exclusive_push_buffers_scale_with_latency_and_dedup() {
        let low = exclusive_push_buffer_candidates(LatencyMode::Low, 100_000);
        assert_eq!(low, vec![300_000, 400_000, 200_000]);

        let bal = exclusive_push_buffer_candidates(LatencyMode::Balanced, 100_000);
        assert_eq!(bal, vec![500_000, 400_000, 600_000, 300_000]);

        let safe = exclusive_push_buffer_candidates(LatencyMode::Safe, 100_000);
        assert_eq!(safe, vec![800_000, 600_000, 1_000_000, 400_000]);
    }

    #[test]
    fn exclusive_push_wait_stays_within_safe_bounds() {
        assert_eq!(exclusive_push_wait_us(480, 48_000), 3_000);
        assert_eq!(exclusive_push_wait_us(1_440, 48_000), 6_000);
        assert_eq!(exclusive_push_wait_us(3_840, 48_000), 8_000);
        assert_eq!(exclusive_push_wait_us(1_920, 192_000), 3_000);
        assert_eq!(exclusive_push_wait_us(5_760, 192_000), 6_000);
        assert_eq!(exclusive_push_wait_us(15_360, 192_000), 8_000);
    }
}
