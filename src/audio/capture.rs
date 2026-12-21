//! Capture WASAPI live : micro / entrée virtuelle, loopback d'une sortie,
//! « Tout le PC » (excluant DFW Audio Router), ou capture d'une application
//! individuelle (incluant son arbre de processus).
//! Le signal capté est ramené en 48 kHz stéréo puis poussé dans son `Hub`.

use super::devices::{default_render_endpoint, default_render_mix_rate, endpoint_name, open_device};
use super::format::{decode_stereo_frame, parse_wave_format, pcm_simple, AudioFormat};
use super::output::LatencyMode;
use super::ComGuard;
use crate::hub::Hub;
use crate::resample::StereoResampler;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{implement, w, Interface, Ref, HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY, STILL_ACTIVE};
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, EDataFlow, ERole,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    DEVICE_STATE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    CreateEventW, GetExitCodeProcess, OpenProcess, WaitForSingleObject, AVRT_PRIORITY_HIGH,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Source captée par une route live.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    /// Tout le PC (ou toutes les applis non routées individuellement).
    System,
    /// Une application spécifique par nom d'exécutable (ex. `"discord.exe"`).
    App {
        exe_name: String,
        display_name: String,
    },
    /// Micro ou bus / câble virtuel.
    Input { device_id: String },
    /// Loopback d'une sortie précise.
    Loopback { device_id: String },
}

impl CaptureTarget {
    pub fn route_id(&self) -> String {
        match self {
            CaptureTarget::System => "system".to_string(),
            CaptureTarget::App { exe_name, .. } => format!("app:{}", exe_name.to_lowercase()),
            CaptureTarget::Input { device_id } => format!("input:{device_id}"),
            CaptureTarget::Loopback { device_id } => format!("loopback:{device_id}"),
        }
    }

    pub fn is_system(&self) -> bool {
        matches!(self, CaptureTarget::System)
    }

    pub fn is_app(&self) -> bool {
        matches!(self, CaptureTarget::App { .. })
    }

    pub fn device_id(&self) -> Option<&str> {
        match self {
            CaptureTarget::Input { device_id } | CaptureTarget::Loopback { device_id } => {
                Some(device_id)
            }
            _ => None,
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
    let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }.ok()?;
    let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) };
    Some(MmcssGuard(handle))
}

fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut code = 0u32;
    let ok = unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok();
    unsafe {
        let _ = CloseHandle(handle);
    }
    ok && code == STILL_ACTIVE.0 as u32
}

/// Informations lisibles par l'interface après démarrage d'un worker.
#[derive(Clone, Debug)]
pub struct CaptureInfo {
    pub format_label: String,
    pub buffer_ms: f32,
    pub is_loopback: bool,
    pub is_system: bool,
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
        // Conserve la fréquence native de la source (aucun rééchantillonnage destructif).
        resampler: StereoResampler::new(fmt.sample_rate, fmt.sample_rate),
    })
}

fn open_endpoint_session(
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

// ---------------------------------------------------------------- capture par processus

type Activated = Result<usize, String>;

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
                drop(unsafe { IAudioClient::from_raw(ptr as *mut core::ffi::c_void) });
            }
        }
        Ok(())
    }
}

/// `PROPVARIANT` (VT_BLOB) écrit à la main : la projection `windows` de
/// `PROPVARIANT` provoque une corruption du tas sur certains postes ; cette
/// structure de 24 octets respecte exactement le layout ABI attendu.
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

/// Active la capture par processus :
/// - `include = true`  : capte uniquement `target_pid` et ses enfants ;
/// - `include = false` : capte tout le PC sauf `target_pid` et ses enfants.
pub fn activate_process_loopback(target_pid: u32, include: bool) -> Result<IAudioClient, String> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS::default();
    params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
    params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
        TargetProcessId: target_pid,
        ProcessLoopbackMode: if include {
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
        } else {
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
        },
    };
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
    .map_err(|e| format!("activation de la capture par processus impossible : {e}"))?;

    let outcome = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "activation de la capture par processus : délai dépassé".to_string())?;
    drop(operation);
    let ptr = outcome?;
    let client = unsafe { IAudioClient::from_raw(ptr as *mut core::ffi::c_void) };
    drop(handler);
    Ok(client)
}

fn open_process_loopback_session(
    target_pid: u32,
    include: bool,
    preferred_rate: u32,
) -> Result<Session, String> {
    let rates: &[u32] = if preferred_rate != 48_000 && (44_100..=192_000).contains(&preferred_rate) {
        &[preferred_rate, 48_000]
    } else {
        &[48_000]
    };
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
    let mut last_err = String::new();
    for &rate in rates {
        let client = activate_process_loopback(target_pid, include)?;
        let wf = pcm_simple(rate, 2, 32, true);
        let fmt = parse_wave_format(&wf)?;
        match unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &wf, None) } {
            Ok(()) => return finish_session(client, fmt),
            Err(e) => {
                last_err = format!("initialisation de la capture par processus ({rate} Hz) impossible : {e}");
            }
        }
    }
    Err(last_err)
}

// ---------------------------------------------------------------- boucle de capture

enum SessionEnd {
    Stopped,
    DefaultChanged,
    ProcessExited,
}

#[implement(IMMNotificationClient)]
struct DefaultDeviceWatch {
    changed: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for DefaultDeviceWatch_Impl {
    fn OnDeviceStateChanged(&self, _id: &PCWSTR, _state: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.changed.store(true, Ordering::Release);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _id: &PCWSTR, _key: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

struct NotificationGuard<'a> {
    enumerator: &'a IMMDeviceEnumerator,
    client: IMMNotificationClient,
    registered: bool,
}

impl Drop for NotificationGuard<'_> {
    fn drop(&mut self) {
        if self.registered {
            unsafe {
                let _ = self
                    .enumerator
                    .UnregisterEndpointNotificationCallback(&self.client);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_session(
    mut session: Session,
    default_changed: Option<&AtomicBool>,
    watch_pid: Option<u32>,
    info: CaptureInfo,
    hub: &Arc<Hub>,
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
            .map_err(|e| format!("démarrage de la capture impossible : {e}"))?;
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
                .map_err(|e| format!("GetBuffer (capture) impossible : {e}"))?;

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
                    .map_err(|e| format!("ReleaseBuffer (capture) impossible : {e}"))?;

                if flags_copy & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0 {
                    session.resampler.reset();
                }

                resampled.clear();
                session.resampler.process(&decoded, &mut resampled);
                hub.write_frames(&resampled);
            }

            if default_changed
                .map(|f| f.load(Ordering::Acquire))
                .unwrap_or(false)
            {
                end = SessionEnd::DefaultChanged;
                break;
            }
            if let Some(pid) = watch_pid {
                if last_check.elapsed() >= Duration::from_millis(900) {
                    last_check = Instant::now();
                    if !is_process_alive(pid) {
                        end = SessionEnd::ProcessExited;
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

fn pause_before_restart(stop: &Arc<AtomicBool>) -> bool {
    for _ in 0..15 {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Capture une entrée physique/virtuelle ou le loopback d'une sortie précise.
pub fn run_endpoint_capture(
    device_id: &str,
    is_loopback: bool,
    latency: LatencyMode,
    hub: &Arc<Hub>,
    stop: &Arc<AtomicBool>,
    info_slot: &Arc<Mutex<Option<CaptureInfo>>>,
) -> Result<(), String> {
    let _com = ComGuard::new();
    let _mmcss = boost_audio_thread();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur WASAPI indisponible : {e}"))?;
    let session = open_endpoint_session(&enumerator, device_id, is_loopback, latency)?;
    let device_name =
        endpoint_name(&enumerator, device_id).unwrap_or_else(|| "Périphérique audio".to_string());
    hub.reset_with_rate(session.fmt.sample_rate);
    let info = session.info(is_loopback, false, device_name);
    stream_session(session, None, None, info, hub, stop, info_slot).map(|_| ())
}

/// Capture une application spécifique (arbre de processus inclus) jusqu'à `stop`
/// ou fermeture du processus.
pub fn run_app_capture(
    pid: u32,
    label: String,
    hub: &Arc<Hub>,
    stop: &Arc<AtomicBool>,
    info_slot: &Arc<Mutex<Option<CaptureInfo>>>,
) -> Result<(), String> {
    let _com = ComGuard::new();
    let _mmcss = boost_audio_thread();
    if !is_process_alive(pid) {
        return Ok(());
    }
    let preferred_rate = unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .ok()
    .map(|e| default_render_mix_rate(&e))
    .unwrap_or(48_000);
    let session = open_process_loopback_session(pid, true, preferred_rate)?;
    hub.reset_with_rate(session.fmt.sample_rate);
    let info = session.info(true, false, label);
    match stream_session(session, None, Some(pid), info, hub, stop, info_slot) {
        Ok(SessionEnd::Stopped) | Ok(SessionEnd::ProcessExited) | Ok(SessionEnd::DefaultChanged) => {
            Ok(())
        }
        Err(e) => {
            if !is_process_alive(pid) {
                Ok(())
            } else {
                Err(e)
            }
        }
    }
}

/// Capture « Tout le PC » (excluant DFW Audio Router), en suivant automatiquement
/// les changements de sortie par défaut. Repli sur le loopback classique si besoin.
pub fn run_system_capture(
    latency: LatencyMode,
    hub: &Arc<Hub>,
    stop: &Arc<AtomicBool>,
    info_slot: &Arc<Mutex<Option<CaptureInfo>>>,
) -> Result<(), String> {
    let _com = ComGuard::new();
    let _mmcss = boost_audio_thread();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur WASAPI indisponible : {e}"))?;

    let default_changed = Arc::new(AtomicBool::new(false));
    let client: IMMNotificationClient = DefaultDeviceWatch {
        changed: default_changed.clone(),
    }
    .into();
    let registered = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_ok();
    let _watch_guard = NotificationGuard {
        enumerator: &enumerator,
        client,
        registered,
    };

    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        default_changed.store(false, Ordering::Release);
        let Some((device_id, default_name)) = default_render_endpoint(&enumerator) else {
            return Err(
                "aucune sortie audio par défaut : activez un périphérique de lecture, puis réessayez."
                    .into(),
            );
        };

        let preferred_rate = default_render_mix_rate(&enumerator);
        if let Ok(session) =
            open_process_loopback_session(std::process::id(), false, preferred_rate)
        {
            hub.reset_with_rate(session.fmt.sample_rate);
            let info = session.info(true, true, default_name.clone());
            match stream_session(
                session,
                Some(&default_changed),
                None,
                info,
                hub,
                stop,
                info_slot,
            )? {
                SessionEnd::Stopped | SessionEnd::ProcessExited => return Ok(()),
                SessionEnd::DefaultChanged => {
                    *info_slot.lock() = None;
                    if pause_before_restart(stop) {
                        return Ok(());
                    }
                    continue;
                }
            }
        }

        // Repli loopback classique de la sortie par défaut.
        let session = open_endpoint_session(&enumerator, &device_id, true, latency)?;
        hub.reset_with_rate(session.fmt.sample_rate);
        let info = session.info(true, true, default_name);
        match stream_session(
            session,
            Some(&default_changed),
            None,
            info,
            hub,
            stop,
            info_slot,
        )? {
            SessionEnd::Stopped | SessionEnd::ProcessExited => return Ok(()),
            SessionEnd::DefaultChanged => {
                *info_slot.lock() = None;
                if pause_before_restart(stop) {
                    return Ok(());
                }
            }
        }
    }
}
