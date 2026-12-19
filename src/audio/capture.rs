//! Capture WASAPI : micro / entrée virtuelle, loopback d'une sortie, ou
//! « Tout le PC » (loopback de la sortie par défaut, qui suit automatiquement
//! les changements de périphérique par défaut).
//! Le signal capté est ramené en 48 kHz stéréo puis poussé dans le `Hub`.

use super::devices::{
    default_render_endpoint, default_render_id, endpoint_name, open_device,
};
use super::format::{decode_stereo_frame, parse_wave_format, AudioFormat};
use super::output::LatencyMode;
use super::ComGuard;
use crate::hub::{Hub, SAMPLE_RATE};
use crate::resample::StereoResampler;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    CreateEventW, WaitForSingleObject, AVRT_PRIORITY_HIGH,
};

/// Source captée par l'entrée live.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    /// Micro ou bus / câble virtuel.
    Input { device_id: String },
    /// Loopback d'une sortie précise (ce que les applications jouent sur cette sortie).
    Loopback { device_id: String },
    /// Tout le PC : mix de la sortie par défaut de Windows (jeux, navigateur,
    /// Spotify, toutes les applications), en suivant les changements de défaut.
    System,
}

impl CaptureTarget {
    pub fn is_loopback(&self) -> bool {
        !matches!(self, CaptureTarget::Input { .. })
    }

    pub fn is_system(&self) -> bool {
        matches!(self, CaptureTarget::System)
    }

    pub fn device_id(&self) -> Option<&str> {
        match self {
            CaptureTarget::Input { device_id } | CaptureTarget::Loopback { device_id } => {
                Some(device_id)
            }
            CaptureTarget::System => None,
        }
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

/// Informations lisibles par l'interface après démarrage.
#[derive(Clone, Debug)]
pub struct CaptureInfo {
    pub format_label: String,
    pub buffer_ms: f32,
    pub is_loopback: bool,
    pub is_system: bool,
    /// Nom du périphérique réellement capté (utile pour « Tout le PC »).
    pub device_name: String,
}

struct Session {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: EventHandle,
    fmt: AudioFormat,
    buffer_frames: u32,
    resampler: StereoResampler,
}

fn open_session(
    enumerator: &IMMDeviceEnumerator,
    device_id: &str,
    is_loopback: bool,
    latency: LatencyMode,
) -> Result<Session, String> {
    let device = open_device(enumerator, device_id)?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("activation de l'entrée impossible : {e}"))?;

    let mix_ptr = unsafe { client.GetMixFormat() }
        .map_err(|e| format!("format de l'entrée inconnu : {e}"))?;
    let fmt = match parse_wave_format(mix_ptr) {
        Ok(f) => f,
        Err(e) => {
            unsafe { CoTaskMemFree(Some(mix_ptr as _)) };
            return Err(format!("entrée : {e}"));
        }
    };

    let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    if is_loopback {
        flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    }
    let wanted_ms: i64 = match latency {
        LatencyMode::Low => 20,
        LatencyMode::Balanced => 40,
        LatencyMode::Safe => 80,
    };
    let init = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            wanted_ms * 10_000,
            0,
            mix_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(mix_ptr as _)) };
    init.map_err(|e| format!("initialisation de l'entrée impossible : {e}"))?;

    let buffer_frames = unsafe { client.GetBufferSize() }
        .map_err(|e| format!("taille de tampon d'entrée inconnue : {e}"))?;
    let event = EventHandle(
        unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("création de l'événement d'entrée impossible : {e}"))?,
    );
    unsafe { client.SetEventHandle(event.0) }
        .map_err(|e| format!("SetEventHandle (entrée) impossible : {e}"))?;
    let capture: IAudioCaptureClient = unsafe { client.GetService() }
        .map_err(|e| format!("service de capture WASAPI indisponible : {e}"))?;

    Ok(Session {
        client,
        capture,
        event,
        fmt,
        buffer_frames,
        resampler: StereoResampler::new(fmt.sample_rate, SAMPLE_RATE),
    })
}

enum SessionEnd {
    Stopped,
    DefaultChanged,
}

/// Capture un endpoint jusqu'à `stop`. Si `follow_default` est vrai, s'arrête
/// proprement dès que la sortie par défaut de Windows change.
#[allow(clippy::too_many_arguments)]
fn run_endpoint(
    enumerator: &IMMDeviceEnumerator,
    device_id: &str,
    is_loopback: bool,
    follow_default: bool,
    system: bool,
    latency: LatencyMode,
    hub: &Arc<Hub>,
    gain_db: &Arc<AtomicU32>,
    stop: &Arc<AtomicBool>,
    info_slot: &Arc<Mutex<Option<CaptureInfo>>>,
) -> Result<SessionEnd, String> {
    let mut session = open_session(enumerator, device_id, is_loopback, latency)?;
    let device_name = endpoint_name(enumerator, device_id)
        .unwrap_or_else(|| "Sortie par défaut".to_string());
    *info_slot.lock() = Some(CaptureInfo {
        format_label: session.fmt.label(),
        // `buffer_frames` est exprimé au taux du périphérique, pas à 48 kHz.
        buffer_ms: session.buffer_frames as f32 * 1000.0 / session.fmt.sample_rate as f32,
        is_loopback,
        is_system: system,
        device_name,
    });

    let mut decoded: Vec<[f32; 2]> = Vec::with_capacity(session.buffer_frames as usize + 16);
    let mut resampled: Vec<[f32; 2]> = Vec::with_capacity(
        session
            .resampler
            .estimate_output_frames(session.buffer_frames as usize + 16),
    );
    let mut end = SessionEnd::Stopped;
    let mut last_check = Instant::now();

    let result = (|| -> Result<(), String> {
        unsafe { session.client.Start() }
            .map_err(|e| format!("démarrage de l'entrée impossible : {e}"))?;
        while !stop.load(Ordering::Acquire) {
            let _ = unsafe { WaitForSingleObject(session.event.0, 25) };
            if stop.load(Ordering::Acquire) {
                break;
            }
            loop {
                let packet = unsafe { session.capture.GetNextPacketSize() }
                    .map_err(|e| format!("GetNextPacketSize impossible : {e}"))?;
                if packet == 0 {
                    break;
                }
                let mut data: *mut u8 = ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                unsafe {
                    session
                        .capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                }
                .map_err(|e| format!("GetBuffer (entrée) impossible : {e}"))?;

                decoded.clear();
                if frames > 0 {
                    if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                        decoded.resize(frames as usize, [0.0; 2]);
                    } else {
                        for i in 0..frames as usize {
                            let (l, r) = unsafe { decode_stereo_frame(data, i, &session.fmt) };
                            decoded.push([l, r]);
                        }
                    }
                }
                let flags_copy = flags;
                unsafe { session.capture.ReleaseBuffer(frames) }
                    .map_err(|e| format!("ReleaseBuffer (entrée) impossible : {e}"))?;

                if flags_copy & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0 {
                    session.resampler.reset();
                }

                let db = f32::from_bits(gain_db.load(Ordering::Relaxed));
                let gain = 10f32.powf(db / 20.0);
                for f in decoded.iter_mut() {
                    f[0] *= gain;
                    f[1] *= gain;
                }
                resampled.clear();
                session.resampler.process(&decoded, &mut resampled);
                hub.write_frames(&resampled);
            }

            // « Tout le PC » : vérifie régulièrement que la sortie par défaut
            // n'a pas changé (casque branché, réglage Windows modifié…).
            if follow_default && last_check.elapsed() >= Duration::from_millis(900) {
                last_check = Instant::now();
                if let Some(current) = default_render_id(enumerator) {
                    if current != device_id {
                        end = SessionEnd::DefaultChanged;
                        break;
                    }
                }
            }
        }
        Ok(())
    })();

    let _ = unsafe { session.client.Stop() };
    result.map(|()| end)
}

/// Exécute la capture jusqu'à `stop`. `gain_db` est relu à chaque paquet.
pub fn run_capture(
    target: &CaptureTarget,
    latency: LatencyMode,
    hub: &Arc<Hub>,
    gain_db: &Arc<AtomicU32>,
    stop: &Arc<AtomicBool>,
    info_slot: &Arc<Mutex<Option<CaptureInfo>>>,
) -> Result<(), String> {
    let _com = ComGuard::new();
    let _mmcss = boost_audio_thread();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur WASAPI indisponible : {e}"))?;

    match target {
        CaptureTarget::Input { device_id } => {
            run_endpoint(
                &enumerator, device_id, false, false, false, latency, hub, gain_db, stop,
                info_slot,
            )
            .map(|_| ())
        }
        CaptureTarget::Loopback { device_id } => {
            run_endpoint(
                &enumerator, device_id, true, false, false, latency, hub, gain_db, stop,
                info_slot,
            )
            .map(|_| ())
        }
        CaptureTarget::System => loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let Some((device_id, _)) = default_render_endpoint(&enumerator) else {
                return Err(
                    "aucune sortie audio par défaut : activez un périphérique de lecture, puis relancez la capture « Tout le PC »."
                        .into(),
                );
            };
            match run_endpoint(
                &enumerator, &device_id, true, true, true, latency, hub, gain_db, stop, info_slot,
            )? {
                SessionEnd::Stopped => return Ok(()),
                SessionEnd::DefaultChanged => {
                    *info_slot.lock() = None;
                    // Laisse à Windows le temps de basculer sur le nouvel endpoint.
                    for _ in 0..15 {
                        if stop.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        },
    }
}
