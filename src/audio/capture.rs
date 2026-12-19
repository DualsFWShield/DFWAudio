//! Capture WASAPI : micro / entrée virtuelle, loopback d'une sortie, ou
//! « Tout le PC » (audio de toutes les applications, sauf DFW Audio Router
//! lui-même, afin que sa propre sortie ne soit jamais recapturée en boucle).
//! Le signal capté est ramené en 48 kHz stéréo puis poussé dans le `Hub`.

use super::devices::{
    default_render_endpoint, default_render_id, endpoint_name, open_device,
};
use super::format::{decode_stereo_frame, parse_wave_format, stereo_48k, AudioFormat, SampleFormat};
use super::output::LatencyMode;
use super::ComGuard;
use crate::hub::{Hub, SAMPLE_RATE};
use crate::resample::StereoResampler;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{w, HRESULT, Interface, Ref};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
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
    /// Tout le PC : audio de toutes les applications (jeux, navigateur,
    /// Spotify…) rendu vers la sortie par défaut de Windows, en excluant
    /// DFW Audio Router lui-même pour ne jamais recapturer sa propre sortie.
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
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }.ok()?;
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

impl Session {
    fn info(&self, is_loopback: bool, is_system: bool, device_name: String) -> CaptureInfo {
        CaptureInfo {
            format_label: self.fmt.label(),
            // `buffer_frames` est exprimé au taux du périphérique, pas à 48 kHz.
            buffer_ms: self.buffer_frames as f32 * 1000.0 / self.fmt.sample_rate as f32,
            is_loopback,
            is_system,
            device_name,
        }
    }
}

fn wanted_buffer_ms(latency: LatencyMode) -> i64 {
    match latency {
        LatencyMode::Low => 20,
        LatencyMode::Balanced => 40,
        LatencyMode::Safe => 80,
    }
}

/// Complète un `IAudioClient` déjà initialisé avec sa capture événementielle.
fn finish_session(client: IAudioClient, fmt: AudioFormat) -> Result<Session, String> {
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

/// Ouvre une entrée ou le loopback d'une sortie précise.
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
    let wanted_ms = wanted_buffer_ms(latency);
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

    finish_session(client, fmt)
}

// ---------------------------------------------------------------- capture par processus (« Tout le PC »)

/// Pointeur brut d'un `IAudioClient` dont la référence COM est transférée au
/// thread de capture (les deux threads sont en appartement MTA ; l'objet
/// renvoyé par `VirtualAudioDevice` est free-threaded en pratique).
type Activated = Result<usize, String>;

/// Reçoit le résultat de `ActivateAudioInterfaceAsync` (appelé sur un thread
/// du pool système) et le transmet au thread de capture qui attend.
#[windows::core::implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    tx: Mutex<Option<mpsc::Sender<Activated>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let mut hr = HRESULT(0);
        let mut unknown: Option<windows::core::IUnknown> = None;
        let outcome: Activated = (|| -> Result<usize, String> {
            let op = operation
                .ok()
                .map_err(|e| format!("opération d'activation nulle : {e}"))?;
            unsafe { op.GetActivateResult(&mut hr, &mut unknown) }
                .map_err(|e| format!("GetActivateResult impossible : {e}"))?;
            hr.ok()
                .map_err(|e| format!("activation refusée par Windows : {e}"))?;
            let client: IAudioClient = unknown
                .ok_or_else(|| "interface audio nulle".to_string())?
                .cast()
                .map_err(|e| format!("IAudioClient indisponible : {e}"))?;
            Ok(client.into_raw() as usize)
        })();
        if let Some(tx) = self.tx.lock().take() {
            if let Err(mpsc::SendError(Ok(ptr))) = tx.send(outcome) {
                // Le thread de capture n'écoute plus : on relâche la référence.
                drop(unsafe { IAudioClient::from_raw(ptr as *mut core::ffi::c_void) });
            }
        }
        Ok(())
    }
}

/// `PROPVARIANT` (VT_BLOB) écrit à la main : la projection `windows` de
/// `PROPVARIANT` provoque une corruption du tas sur ce poste quand on renseigne
/// à la fois `vt` et `blob` ; cette structure de 24 octets est le layout exact
/// attendu par `ActivateAudioInterfaceAsync`.
#[repr(C)]
struct PropVariantBlob {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    cb_size: u32,
    _pad: u32,
    p_blob_data: *mut u8,
}

const VT_BLOB_VALUE: u16 = 65;

/// Active la capture « par processus » en excluant `exclude_pid` et ses
/// enfants : tout ce que jouent les autres applications est capté, mais pas
/// la sortie de DFW Audio Router. Windows 10 2004+ (Windows 11).
fn activate_process_loopback(exclude_pid: u32) -> Result<IAudioClient, String> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS::default();
    params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
    params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
        TargetProcessId: exclude_pid,
        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    };
    // Le PROPVARIANT ne fait que pointer vers `params` le temps de l'appel.
    let pv = PropVariantBlob {
        vt: VT_BLOB_VALUE,
        reserved1: 0,
        reserved2: 0,
        reserved3: 0,
        cb_size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        _pad: 0,
        p_blob_data: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
    };

    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler {
        tx: Mutex::new(Some(tx)),
    }
    .into();
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&pv as *const PropVariantBlob as *const PROPVARIANT),
            &handler,
        )
    }
    .map_err(|e| format!("activation de la capture « Tout le PC » impossible : {e}"))?;

    let outcome = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "activation de la capture « Tout le PC » : délai dépassé".to_string())?;
    drop(operation);
    let ptr = outcome?;
    // Sécurité : `ptr` provient de `IAudioClient::into_raw` dans le callback ;
    // la référence COM nous appartient et est reconstruite ici une seule fois.
    let client = unsafe { IAudioClient::from_raw(ptr as *mut core::ffi::c_void) };
    drop(handler);
    Ok(client)
}

/// Ouvre la capture par processus excluant le processus courant.
/// Le format doit être fourni explicitement (pas de `GetMixFormat` sur ce
/// périphérique virtuel) : 48 kHz stéréo f32, comme le format interne.
/// Windows convertit depuis le mix de la sortie par défaut (AUTOCONVERTPCM).
fn open_process_loopback_session(_latency: LatencyMode) -> Result<Session, String> {
    let client = activate_process_loopback(std::process::id())?;
    let wf = stereo_48k(SampleFormat::F32);
    let fmt = parse_wave_format(&wf)?;

    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
    let init = unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &wf, None) };
    init.map_err(|e| format!("initialisation de la capture « Tout le PC » impossible : {e}"))?;

    finish_session(client, fmt)
}

// ---------------------------------------------------------------- boucle de capture

enum SessionEnd {
    Stopped,
    DefaultChanged,
}

/// Lit les paquets d'une session ouverte jusqu'à `stop`. Si `probe_default`
/// contient l'identifiant de la sortie par défaut suivie, s'arrête proprement
/// dès que ce défaut change.
#[allow(clippy::too_many_arguments)]
fn stream_session(
    enumerator: &IMMDeviceEnumerator,
    mut session: Session,
    probe_default: Option<&str>,
    info: CaptureInfo,
    hub: &Arc<Hub>,
    gain_db: &Arc<AtomicU32>,
    stop: &Arc<AtomicBool>,
    info_slot: &Arc<Mutex<Option<CaptureInfo>>>,
) -> Result<SessionEnd, String> {
    *info_slot.lock() = Some(info);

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
            if let Some(followed) = probe_default {
                if last_check.elapsed() >= Duration::from_millis(900) {
                    last_check = Instant::now();
                    if let Some(current) = default_render_id(enumerator) {
                        if current != followed {
                            end = SessionEnd::DefaultChanged;
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    })();

    let _ = unsafe { session.client.Stop() };
    result.map(|()| end)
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
    let session = open_session(enumerator, device_id, is_loopback, latency)?;
    let device_name = endpoint_name(enumerator, device_id)
        .unwrap_or_else(|| "Sortie par défaut".to_string());
    let info = session.info(is_loopback, system, device_name);
    stream_session(
        enumerator,
        session,
        follow_default.then_some(device_id),
        info,
        hub,
        gain_db,
        stop,
        info_slot,
    )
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
            let Some((device_id, default_name)) = default_render_endpoint(&enumerator) else {
                return Err(
                    "aucune sortie audio par défaut : activez un périphérique de lecture, puis relancez la capture « Tout le PC »."
                        .into(),
                );
            };

            // 1) Capture par processus : toutes les applications sauf nous.
            //    C'est ce qui évite que la sortie du routeur vers la sortie par
            //    défaut (cas fréquent : enceinte + caisson) soit recapturée.
            if let Ok(session) = open_process_loopback_session(latency) {
                let info = session.info(true, true, default_name.clone());
                match stream_session(
                    &enumerator,
                    session,
                    Some(&device_id),
                    info,
                    hub,
                    gain_db,
                    stop,
                    info_slot,
                )? {
                    SessionEnd::Stopped => return Ok(()),
                    SessionEnd::DefaultChanged => {
                        *info_slot.lock() = None;
                        if pause_before_restart(stop) {
                            return Ok(());
                        }
                        continue;
                    }
                }
            }

            // 2) Repli (Windows ancien ou refus) : loopback classique de la
            //    sortie par défaut.
            match run_endpoint(
                &enumerator, &device_id, true, true, true, latency, hub, gain_db, stop,
                info_slot,
            )? {
                SessionEnd::Stopped => return Ok(()),
                SessionEnd::DefaultChanged => {
                    *info_slot.lock() = None;
                    if pause_before_restart(stop) {
                        return Ok(());
                    }
                }
            }
        },
    }
}

/// Laisse à Windows le temps de basculer sur le nouvel endpoint par défaut.
/// Retourne `true` si l'arrêt a été demandé pendant l'attente.
fn pause_before_restart(stop: &Arc<AtomicBool>) -> bool {
    for _ in 0..15 {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}
