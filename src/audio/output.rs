//! Thread de rendu WASAPI pour une sortie : EQ, filtres, volume, délai et
//! polarité sont appliqués ici, à 48 kHz, avant l'écriture vers le périphérique.

use super::devices::open_device;
use super::format::{stereo_48k, write_stereo_frames, SampleFormat};
use super::ComGuard;
use crate::engine::EngineEvent;
use crate::filter::{ChainParams, StereoChain};
use crate::hub::{Hub, ReadState, SAMPLE_RATE};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioClient, IAudioClient3, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    CreateEventW, WaitForSingleObject, AVRT_PRIORITY_HIGH,
};

pub const MAX_DELAY_MS: f32 = 200.0;
pub const MAX_GAIN: f32 = 1.5;
const MAX_CALLBACK_FRAMES: usize = 4096;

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
            LatencyMode::Low => "Période WASAPI minimale, tampon interne 24 ms. Idéal si le PC suit.",
            LatencyMode::Balanced => "Période par défaut, tampon interne 48 ms. Bon compromis.",
            LatencyMode::Safe => "Période par défaut, tampon interne 96 ms. Résiste aux charges CPU.",
        }
    }

    /// Marge du tampon circulaire pour l'entrée live (et pré-tampon fichier).
    pub fn target_frames(self) -> usize {
        let ms = match self {
            LatencyMode::Low => 24,
            LatencyMode::Balanced => 48,
            LatencyMode::Safe => 96,
        };
        ms * SAMPLE_RATE as usize / 1000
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
            StreamMode::Shared => "Passe par le mixeur Windows, plusieurs apps peuvent jouer. Faible latence via IAudioClient3.",
            StreamMode::Exclusive => "Accès direct à la carte en 48 kHz stéréo (f32 ou PCM 16 bits). Latence réduite, la sortie est réservée.",
        }
    }
}

#[derive(Clone, Debug)]
pub struct OutputInfo {
    pub mode_label: String,
    pub format_label: String,
    pub period_frames: u32,
    pub buffer_frames: u32,
    pub target_lag_ms: f32,
}

impl OutputInfo {
    pub fn period_ms(&self) -> f32 {
        self.period_frames as f32 / (SAMPLE_RATE as f32 / 1000.0)
    }

    pub fn buffer_ms(&self) -> f32 {
        self.buffer_frames as f32 / (SAMPLE_RATE as f32 / 1000.0)
    }

    pub fn latency_label(&self) -> String {
        format!(
            "période {:.1} ms · tampon sortie {:.1} ms · marge {:.0} ms",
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

/// Réglages modifiables en direct par l'interface, lus sans verrou par le thread audio.
pub struct OutputControl {
    gain: AtomicU32,
    mute: AtomicBool,
    eq_enabled: AtomicBool,
    low_gain_db: AtomicU32,
    mid_gain_db: AtomicU32,
    high_gain_db: AtomicU32,
    hpf_enabled: AtomicBool,
    hpf_hz: AtomicU32,
    lpf_enabled: AtomicBool,
    lpf_hz: AtomicU32,
    invert: AtomicBool,
    delay_ms: AtomicU32,
    peak: AtomicU32,
    info: Mutex<Option<OutputInfo>>,
}

impl Default for OutputControl {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputControl {
    pub fn new() -> Self {
        Self {
            gain: AtomicU32::new(1.0f32.to_bits()),
            mute: AtomicBool::new(false),
            eq_enabled: AtomicBool::new(true),
            low_gain_db: AtomicU32::new(0.0f32.to_bits()),
            mid_gain_db: AtomicU32::new(0.0f32.to_bits()),
            high_gain_db: AtomicU32::new(0.0f32.to_bits()),
            hpf_enabled: AtomicBool::new(false),
            hpf_hz: AtomicU32::new(80.0f32.to_bits()),
            lpf_enabled: AtomicBool::new(false),
            lpf_hz: AtomicU32::new(16_000.0f32.to_bits()),
            invert: AtomicBool::new(false),
            delay_ms: AtomicU32::new(0.0f32.to_bits()),
            peak: AtomicU32::new(0.0f32.to_bits()),
            info: Mutex::new(None),
        }
    }

    pub fn gain(&self) -> f32 {
        load_f32(&self.gain)
    }
    pub fn set_gain(&self, v: f32) {
        store_f32(&self.gain, v.clamp(0.0, MAX_GAIN));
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
    pub fn low_gain_db(&self) -> f32 {
        load_f32(&self.low_gain_db)
    }
    pub fn set_low_gain_db(&self, v: f32) {
        store_f32(&self.low_gain_db, v.clamp(-12.0, 12.0));
    }
    pub fn mid_gain_db(&self) -> f32 {
        load_f32(&self.mid_gain_db)
    }
    pub fn set_mid_gain_db(&self, v: f32) {
        store_f32(&self.mid_gain_db, v.clamp(-12.0, 12.0));
    }
    pub fn high_gain_db(&self) -> f32 {
        load_f32(&self.high_gain_db)
    }
    pub fn set_high_gain_db(&self, v: f32) {
        store_f32(&self.high_gain_db, v.clamp(-12.0, 12.0));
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
        store_f32(&self.hpf_hz, v.clamp(20.0, 2_000.0));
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
        store_f32(&self.lpf_hz, v.clamp(2_000.0, 20_000.0));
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
        store_f32(&self.delay_ms, v.clamp(0.0, MAX_DELAY_MS));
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
            lpf_on: self.lpf_enabled(),
            lpf_hz: self.lpf_hz(),
            eq_on: self.eq_enabled(),
            low_gain_db: self.low_gain_db(),
            mid_gain_db: self.mid_gain_db(),
            high_gain_db: self.high_gain_db(),
        }
    }

    /// Remet EQ, filtres, délai et polarité à plat. Le volume et le mute sont conservés.
    pub fn reset_processing(&self) {
        self.set_eq_enabled(true);
        self.set_low_gain_db(0.0);
        self.set_mid_gain_db(0.0);
        self.set_high_gain_db(0.0);
        self.set_hpf_enabled(false);
        self.set_hpf_hz(80.0);
        self.set_lpf_enabled(false);
        self.set_lpf_hz(16_000.0);
        self.set_invert(false);
        self.set_delay_ms(0.0);
    }
}

/// Traitement par sortie : chaîne de filtres + délai + polarité + gain.
struct OutputProcessor {
    chain: StereoChain,
    delay_line: Vec<[f32; 2]>,
    delay_write: usize,
    peak_smooth: f32,
    /// Gain master linéaire 0..1 partagé par toutes les sorties (0 = muet).
    master_gain: Arc<AtomicU32>,
}

impl OutputProcessor {
    fn new(master_gain: Arc<AtomicU32>) -> Self {
        let frames = (MAX_DELAY_MS * SAMPLE_RATE as f32 / 1000.0).ceil() as usize + 1;
        Self {
            chain: StereoChain::new(),
            delay_line: vec![[0.0; 2]; frames],
            delay_write: 0,
            peak_smooth: 0.0,
            master_gain,
        }
    }

    fn process_block(&mut self, ctl: &OutputControl, input: &[[f32; 2]], out: &mut [[f32; 2]]) -> f32 {
        self.chain.update(&ctl.chain_params());
        let mute = ctl.mute();
        let master = f32::from_bits(self.master_gain.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let gain = if mute { 0.0 } else { ctl.gain() * master };
        let sign = if ctl.invert() { -1.0 } else { 1.0 };
        let gain_signed = gain * sign;
        let delay_frames = ((ctl.delay_ms() * 0.001 * SAMPLE_RATE as f32).round() as usize)
            .min(self.delay_line.len() - 1);
        let cap = self.delay_line.len();
        let mut peak = 0.0f32;

        for (i, dst) in out.iter_mut().enumerate().take(input.len()) {
            let mut s = if mute {
                [0.0f32; 2]
            } else {
                self.chain.process(input[i])
            };
            if delay_frames > 0 {
                let w = self.delay_write;
                self.delay_line[w] = s;
                let r = (w + cap - delay_frames) % cap;
                s = self.delay_line[r];
                self.delay_write = (w + 1) % cap;
            }
            s[0] *= gain_signed;
            s[1] *= gain_signed;
            peak = peak.max(s[0].abs()).max(s[1].abs());
            *dst = s;
        }
        // Crête avec décroissance douce : lisible par l'interface sans clignoter.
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
    let handle = unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut index) }.ok()?;
    let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) };
    Some(MmcssGuard(handle))
}

struct StreamSetup {
    sample_format: SampleFormat,
    buffer_frames: u32,
    info: OutputInfo,
}

fn init_shared(client: &IAudioClient, latency: LatencyMode) -> Result<StreamSetup, String> {
    let fmt = stereo_48k(SampleFormat::F32);
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let mut period_frames = 0u32;
    let mut low_latency_ok = false;

    if let Ok(c3) = client.cast::<IAudioClient3>() {
        let mut default_period = 0u32;
        let mut fundamental = 0u32;
        let mut min_period = 0u32;
        let mut max_period = 0u32;
        let got = unsafe {
            c3.GetSharedModeEnginePeriod(
                &fmt,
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
            if want > 0 {
                let init = unsafe { c3.InitializeSharedAudioStream(flags, want, &fmt, None) };
                if init.is_ok() {
                    period_frames = want;
                    low_latency_ok = latency == LatencyMode::Low && want <= min_period.max(1);
                }
            }
        }
    }

    if period_frames == 0 {
        let ms: i64 = match latency {
            LatencyMode::Low => 20,
            LatencyMode::Balanced => 40,
            LatencyMode::Safe => 80,
        };
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    ms * 10_000,
                    0,
                    &fmt,
                    None,
                )
                .map_err(|e| format!("initialisation WASAPI partagée impossible : {e}"))?;
        }
        let mut default_period = 0i64;
        let mut min_period = 0i64;
        let _ = unsafe { client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) };
        period_frames = ((default_period.max(1) as f64 / 10_000_000.0) * SAMPLE_RATE as f64)
            .round()
            .max(1.0) as u32;
        low_latency_ok = latency == LatencyMode::Low;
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
        format_label: "48 kHz · f32 · 2 can.".into(),
        period_frames,
        buffer_frames,
        target_lag_ms: latency.target_frames() as f32 / (SAMPLE_RATE as f32 / 1000.0),
    };
    Ok(StreamSetup {
        sample_format: SampleFormat::F32,
        buffer_frames,
        info,
    })
}

fn init_exclusive(client: &IAudioClient, latency: LatencyMode) -> Result<StreamSetup, String> {
    let mut default_period = 0i64;
    let mut min_period = 0i64;
    unsafe { client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) }
        .map_err(|e| format!("période du périphérique inconnue : {e}"))?;
    let min_period = min_period.max(1);
    let default_period = default_period.max(min_period);
    // Périodes essayées dans l'ordre de préférence. En exclusif événementiel,
    // WASAPI exige que la durée du tampon soit un multiple entier de la période ;
    // certains pilotes (câbles virtuels, HDMI) n'acceptent qu'une seule période.
    let periods: Vec<i64> = if latency == LatencyMode::Low {
        let mut v = vec![min_period];
        if default_period != min_period {
            v.push(default_period);
        }
        v
    } else {
        if default_period == min_period {
            vec![default_period]
        } else {
            vec![default_period, min_period]
        }
    };
    let factors: [i64; 4] = [1, 2, 4, 8];
    let mut last_err = String::new();

    for sample_format in [SampleFormat::F32, SampleFormat::I16] {
        let fmt = stereo_48k(sample_format);
        let hr = unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &fmt, None) };
        if hr.0 != 0 {
            continue; // seul un support exact (S_OK) est accepté en exclusif
        }
        for &hns_period in &periods {
            for factor in factors {
                let hns_buffer = hns_period.saturating_mul(factor);
                let init = unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        hns_buffer,
                        hns_period,
                        &fmt,
                        None,
                    )
                };
                match init {
                    Ok(()) => {
                        let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|e| {
                            format!("taille de tampon exclusif inconnue : {e}")
                        })?;
                        let period_frames = ((hns_period as f64 / 10_000_000.0)
                            * SAMPLE_RATE as f64)
                            .round()
                            .max(1.0) as u32;
                        let info = OutputInfo {
                            mode_label: "Exclusif".into(),
                            format_label: format!("48 kHz · {} · 2 can.", sample_format.label()),
                            period_frames,
                            buffer_frames,
                            target_lag_ms: latency.target_frames() as f32
                                / (SAMPLE_RATE as f32 / 1000.0),
                        };
                        return Ok(StreamSetup {
                            sample_format,
                            buffer_frames,
                            info,
                        });
                    }
                    Err(e) => last_err = e.to_string(),
                }
            }
        }
    }

    Err(format!(
        "mode exclusif refusé par le périphérique en 48 kHz stéréo ({}). Utilisez le mode partagé.{}",
        if last_err.is_empty() { "format non supporté" } else { "initialisation impossible" },
        if last_err.is_empty() { String::new() } else { format!(" Détail : {last_err}") }
    ))
}

/// Lit `n` frames depuis le hub, applique la chaîne de traitement de la sortie
/// et les écrit dans le tampon WASAPI.
#[allow(clippy::too_many_arguments)]
fn write_block(
    render: &IAudioRenderClient,
    ctl: &OutputControl,
    hub: &Hub,
    tracker: &Arc<AtomicU64>,
    read_state: &mut ReadState,
    processor: &mut OutputProcessor,
    sample_format: SampleFormat,
    target_lag: usize,
    scratch_in: &mut [[f32; 2]],
    scratch_out: &mut [[f32; 2]],
    n: usize,
) -> Result<usize, String> {
    hub.read_frames(read_state, target_lag, &mut scratch_in[..n]);
    if read_state.initialized {
        tracker.store(read_state.pos, Ordering::Relaxed);
    }
    let peak = processor.process_block(ctl, &scratch_in[..n], &mut scratch_out[..n]);
    ctl.set_peak(peak);
    let data = unsafe { render.GetBuffer(n as u32) }
        .map_err(|e| format!("GetBuffer WASAPI impossible : {e}"))?;
    unsafe { write_stereo_frames(data, &scratch_out[..n], sample_format) };
    unsafe { render.ReleaseBuffer(n as u32, 0) }
        .map_err(|e| format!("ReleaseBuffer WASAPI impossible : {e}"))?;
    Ok(n)
}

/// Mode partagé : remplit tout l'espace libre signalé par `GetCurrentPadding`.
#[allow(clippy::too_many_arguments)]
fn fill_available(
    client: &IAudioClient,
    render: &IAudioRenderClient,
    ctl: &OutputControl,
    hub: &Hub,
    tracker: &Arc<AtomicU64>,
    read_state: &mut ReadState,
    processor: &mut OutputProcessor,
    sample_format: SampleFormat,
    buffer_frames: u32,
    target_lag: usize,
    scratch_in: &mut [[f32; 2]],
    scratch_out: &mut [[f32; 2]],
) -> Result<usize, String> {
    let mut written_total = 0usize;
    loop {
        let padding = unsafe { client.GetCurrentPadding() }
            .map_err(|e| format!("lecture du padding WASAPI impossible : {e}"))?;
        let available = buffer_frames.saturating_sub(padding);
        if available == 0 {
            break;
        }
        // On limite chaque lot pour garder des tampons de travail fixes.
        let n = available.min(MAX_CALLBACK_FRAMES as u32) as usize;
        written_total += write_block(
            render,
            ctl,
            hub,
            tracker,
            read_state,
            processor,
            sample_format,
            target_lag,
            scratch_in,
            scratch_out,
            n,
        )?;
    }
    Ok(written_total)
}

/// Mode exclusif : en événementiel, `GetCurrentPadding` renvoie toujours la
/// taille du tampon (cf. documentation WASAPI) et n'est donc pas exploitable.
/// On écrit un nombre fixe de frames : tout le tampon avant `Start`, puis une
/// période à chaque événement (le moteur audio vient d'en libérer autant).
#[allow(clippy::too_many_arguments)]
fn fill_fixed(
    render: &IAudioRenderClient,
    ctl: &OutputControl,
    hub: &Hub,
    tracker: &Arc<AtomicU64>,
    read_state: &mut ReadState,
    processor: &mut OutputProcessor,
    sample_format: SampleFormat,
    target_lag: usize,
    scratch_in: &mut [[f32; 2]],
    scratch_out: &mut [[f32; 2]],
    mut frames: usize,
) -> Result<usize, String> {
    let mut written_total = 0usize;
    while frames > 0 {
        let n = frames.min(MAX_CALLBACK_FRAMES);
        written_total += write_block(
            render,
            ctl,
            hub,
            tracker,
            read_state,
            processor,
            sample_format,
            target_lag,
            scratch_in,
            scratch_out,
            n,
        )?;
        frames -= n;
    }
    Ok(written_total)
}

/// Corps du thread de sortie. Retourne une erreur fatale ou `Ok(())` après un arrêt demandé.
pub fn run_output(
    device_id: &str,
    ctl: &Arc<OutputControl>,
    hub: &Arc<Hub>,
    mode: StreamMode,
    latency: LatencyMode,
    stop: &Arc<AtomicBool>,
    master_gain: &Arc<AtomicU32>,
) -> Result<(), String> {
    let _com = ComGuard::new();
    let _mmcss = boost_audio_thread();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur WASAPI indisponible : {e}"))?;
    let device = open_device(&enumerator, device_id)?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("activation de la sortie impossible : {e}"))?;

    let setup = match mode {
        StreamMode::Shared => init_shared(&client, latency)?,
        StreamMode::Exclusive => init_exclusive(&client, latency)?,
    };

    let event = EventHandle(
        unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("création de l'événement audio impossible : {e}"))?,
    );
    unsafe { client.SetEventHandle(event.0) }
        .map_err(|e| format!("SetEventHandle WASAPI impossible : {e}"))?;
    let render: IAudioRenderClient = unsafe { client.GetService() }
        .map_err(|e| format!("service de rendu WASAPI indisponible : {e}"))?;

    ctl.set_info(setup.info.clone());
    let tracker = hub.register_reader();
    let target_lag = latency.target_frames();
    let mut read_state = ReadState::default();
    let mut processor = OutputProcessor::new(master_gain.clone());
    let mut scratch_in = vec![[0.0f32; 2]; MAX_CALLBACK_FRAMES];
    let mut scratch_out = vec![[0.0f32; 2]; MAX_CALLBACK_FRAMES];

    let result = (|| -> Result<(), String> {
        let exclusive = mode == StreamMode::Exclusive;
        // Pré-remplit le tampon avant le démarrage pour éviter un premier blanc.
        // En partagé on remplit l'espace libre ; en exclusif on écrit tout le
        // tampon (voir `fill_fixed`).
        if exclusive {
            fill_fixed(
                &render,
                ctl,
                hub,
                &tracker,
                &mut read_state,
                &mut processor,
                setup.sample_format,
                target_lag,
                &mut scratch_in,
                &mut scratch_out,
                setup.buffer_frames as usize,
            )?;
        } else {
            fill_available(
                &client,
                &render,
                ctl,
                hub,
                &tracker,
                &mut read_state,
                &mut processor,
                setup.sample_format,
                setup.buffer_frames,
                target_lag,
                &mut scratch_in,
                &mut scratch_out,
            )?;
        }
        unsafe { client.Start() }.map_err(|e| format!("démarrage du flux impossible : {e}"))?;

        while !stop.load(Ordering::Acquire) {
            // WAIT_OBJECT_0 (événement) ou WAIT_TIMEOUT (réveil périodique pour vérifier stop).
            let wait = unsafe { WaitForSingleObject(event.0, 25) };
            if stop.load(Ordering::Acquire) {
                break;
            }
            if exclusive {
                // Chaque événement signale qu'une période vient d'être jouée :
                // on réécrit exactement une période pour garder le tampon plein.
                if wait == WAIT_OBJECT_0 {
                    fill_fixed(
                        &render,
                        ctl,
                        hub,
                        &tracker,
                        &mut read_state,
                        &mut processor,
                        setup.sample_format,
                        target_lag,
                        &mut scratch_in,
                        &mut scratch_out,
                        setup.info.period_frames as usize,
                    )?;
                }
            } else {
                fill_available(
                    &client,
                    &render,
                    ctl,
                    hub,
                    &tracker,
                    &mut read_state,
                    &mut processor,
                    setup.sample_format,
                    setup.buffer_frames,
                    target_lag,
                    &mut scratch_in,
                    &mut scratch_out,
                )?;
            }
        }
        Ok(())
    })();

    let _ = unsafe { client.Stop() };
    hub.unregister_reader(&tracker);
    ctl.set_peak(0.0);
    result
}

/// Point d'entrée du thread : envoie un événement à l'interface en cas d'erreur
/// ou d'arrêt inattendu.
#[allow(clippy::too_many_arguments)]
pub fn output_thread_main(
    device_id: String,
    ctl: Arc<OutputControl>,
    hub: Arc<Hub>,
    mode: StreamMode,
    latency: LatencyMode,
    stop: Arc<AtomicBool>,
    events: crossbeam_channel::Sender<EngineEvent>,
    master_gain: Arc<AtomicU32>,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_output(&device_id, &ctl, &hub, mode, latency, &stop, &master_gain)
    }));
    ctl.set_peak(0.0);
    let err = match result {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(_) => Some("le thread audio a planté (panique interne)".to_string()),
    };
    if let Some(e) = err {
        if !stop.load(Ordering::Acquire) {
            let _ = events.send(EngineEvent::OutputStopped {
                id: device_id,
                error: Some(e),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rend un bloc constant et retourne la crête (l'EQ par défaut est neutre,
    /// le rapport entre deux rendus ne dépend pas du filtrage).
    fn peak_with(master: f32, ctl_gain: f32, ctl_mute: bool) -> f32 {
        let ctl = OutputControl::new();
        ctl.set_gain(ctl_gain);
        ctl.set_mute(ctl_mute);
        let master_gain = Arc::new(AtomicU32::new(master.to_bits()));
        let mut proc = OutputProcessor::new(master_gain);
        let input = vec![[0.8f32, -0.8f32]; 512];
        let mut out = vec![[0.0f32; 2]; 512];
        proc.process_block(&ctl, &input, &mut out);
        out.iter().fold(0.0f32, |m, s| m.max(s[0].abs()).max(s[1].abs()))
    }

    #[test]
    fn master_gain_attenuates_every_output_without_touching_output_gain() {
        let full = peak_with(1.0, 0.8, false);
        let half = peak_with(0.5, 0.8, false);
        let silent = peak_with(0.0, 0.8, false);
        assert!(full > 0.5, "crête attendue > 0.5, obtenu {full}");
        assert!((half - full * 0.5).abs() < 1e-4, "half={half} full={full}");
        assert_eq!(silent, 0.0);
    }

    #[test]
    fn master_gain_follows_shared_state_changes() {
        let ctl = OutputControl::new();
        let master_gain = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let mut proc = OutputProcessor::new(master_gain.clone());
        let input = vec![[0.6f32, 0.6f32]; 256];
        let mut out = vec![[0.0f32; 2]; 256];
        proc.process_block(&ctl, &input, &mut out);
        let full = out[255][0].abs();
        master_gain.store(0.25f32.to_bits(), Ordering::Relaxed);
        proc.process_block(&ctl, &input, &mut out);
        let quarter = out[255][0].abs();
        // Les filtres ont eu le temps de se stabiliser : le rapport vaut 0.25.
        assert!(
            (quarter - full * 0.25).abs() < 1e-3,
            "quarter={quarter} full={full}"
        );
        // Mute de sortie toujours prioritaire.
        ctl.set_mute(true);
        proc.process_block(&ctl, &input, &mut out);
        assert_eq!(out[255][0], 0.0);
    }
}
