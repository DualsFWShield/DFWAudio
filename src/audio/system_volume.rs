//! Volume master appliqué dans le moteur audio (atténuation des sorties).
//!
//! Le volume master n'agit **pas** sur le volume Windows : il réduit le gain
//! (en dB) de toutes les sorties actives via un gain linéaire 0..1 partagé avec
//! les threads de sortie (`Engine::master_gain`).
//!
//! Pour que les touches de volume du clavier, les potentiomètres, la molette
//! et le mélangeur Windows règlent quand même ce volume master, un thread dédié
//! (COM MTA) surveille l'`IAudioEndpointVolume` de la sortie de lecture par
//! défaut :
//!
//! - il mémorise le volume et le mute « de référence » de l'endpoint ;
//! - nos propres restaurations utilisent un `guidEventContext` dédié afin de ne
//!   jamais déclencher d'écho `OnNotify` ;
//! - lorsqu'un endpoint est muet (ou sur un câble virtuel), un cran de molette
//!   Windows émet souvent `SetMute(FALSE)` juste avant `VolumeStepUp/Down` :
//!   une machine d'état (`ExternalVolumeTracker`) coalesce ce dé-mute pendant
//!   70 ms pour qu'il ne soit jamais confondu avec un appui sur la touche Muet ;
//! - sur un câble virtuel (ex. `Patchd Desktop`) ou une sortie physique isolée
//!   mise en muet, la référence est parquée à 50 % (et dé-mutée si virtuelle)
//!   pour garantir ±50 % de marge dans les deux sens ; l'état d'origine est
//!   restauré à la libération de la session.

use super::devices::{default_render_endpoint, is_virtual_name};
use super::volume::master_slider_to_gain;
use super::ComGuard;
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{implement, GUID};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

/// Contexte COM utilisé pour nos propres restaurations d'endpoint (ignoré dans `OnNotify`).
const OUR_EVENT_CONTEXT: GUID = GUID::from_u128(0x6d8e4b2a_9c14_4f7e_a31b_7e5c2a8f4109);

/// Fenêtre d'attente pour distinguer un dé-mute lié à un cran de molette
/// (suivi de `VolumeStepUp/Down` en quelques ms) d'un vrai appui sur la touche Muet.
const UNMUTE_COALESCE_WINDOW: Duration = Duration::from_millis(70);

/// Fenêtre pendant laquelle un changement de mute suivant immédiatement une
/// variation de volume est ignoré (traîne d'un même cran de molette).
const POST_VOL_MUTE_IGNORE: Duration = Duration::from_millis(90);

enum Command {
    /// L'endpoint a changé (notification COM externe) : relire volume et mute.
    Wake,
    /// Re-synchronise tout de suite (sortie par défaut changée, erreur…).
    Refresh,
    Shutdown,
}

/// État partagé entre le thread de surveillance, le callback COM et l'interface.
struct Shared {
    /// Position du curseur volume master (0..1).
    volume: AtomicU32,
    /// Mute master (appliqué aux sorties, pas à Windows).
    mute: AtomicBool,
    /// `true` tant qu'une sortie par défaut est surveillée.
    available: AtomicBool,
    device_id: Mutex<String>,
    device_name: Mutex<String>,
    /// Gain effectif (0 si muet, sinon courbe perceptive de `volume`) lu par les threads de sortie.
    gain_sink: Arc<AtomicU32>,
    /// `true` lorsque l'isolation anti-écho utilise une sortie physique mise en muet
    /// (pour empêcher les touches de volume Windows de la dé-muter).
    sink_force_muted: Arc<AtomicBool>,
}

impl Shared {
    /// Publie le gain effectif (courbe perceptive) vers le moteur audio.
    fn publish_gain(&self) {
        let volume = f32::from_bits(self.volume.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let effective = if self.mute.load(Ordering::Relaxed) {
            0.0
        } else {
            master_slider_to_gain(volume)
        };
        self.gain_sink
            .store(effective.to_bits(), Ordering::Relaxed);
    }
}

/// Actions décidées par `ExternalVolumeTracker::on_sample`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SyncActions {
    volume_delta: Option<f32>,
    unmute_master: bool,
    toggle_mute: bool,
    restore_volume: bool,
    restore_mute: bool,
}

/// Machine d'état pure qui évite que le dé-mute automatique émis par Windows
/// sur un cran de molette/touche volume ne bascule le mute master un step sur deux.
struct ExternalVolumeTracker {
    baseline_volume: f32,
    baseline_mute: bool,
    pending_mute_toggle_at: Option<Instant>,
    last_vol_change_at: Option<Instant>,
}

impl ExternalVolumeTracker {
    fn new(baseline_volume: f32, baseline_mute: bool) -> Self {
        Self {
            baseline_volume,
            baseline_mute,
            pending_mute_toggle_at: None,
            last_vol_change_at: None,
        }
    }

    fn on_sample(
        &mut self,
        now: Instant,
        observed_vol: f32,
        observed_mute: bool,
        force_muted: bool,
    ) -> SyncActions {
        let mut actions = SyncActions::default();
        let effective_baseline_mute = force_muted || self.baseline_mute;
        let delta = observed_vol - self.baseline_volume;
        let vol_changed = delta.abs() > 0.004;
        let mute_changed = observed_mute != effective_baseline_mute;

        if vol_changed {
            self.last_vol_change_at = Some(now);
            self.pending_mute_toggle_at = None;
            actions.volume_delta = Some(delta);
            actions.unmute_master = delta > 0.0;
            actions.restore_volume = true;
            actions.restore_mute = mute_changed;
        } else if mute_changed {
            actions.restore_mute = true;
            let in_post_vol_ignore = self
                .last_vol_change_at
                .map(|t| now.saturating_duration_since(t) < POST_VOL_MUTE_IGNORE)
                .unwrap_or(false);
            if !in_post_vol_ignore {
                if (effective_baseline_mute && !observed_mute) || self.baseline_volume <= 0.02 {
                    self.pending_mute_toggle_at
                        .get_or_insert(now + UNMUTE_COALESCE_WINDOW);
                } else {
                    actions.toggle_mute = true;
                }
            }
        }
        actions
    }

    fn poll_pending_mute(&mut self, now: Instant) -> bool {
        if let Some(deadline) = self.pending_mute_toggle_at {
            if now >= deadline {
                self.pending_mute_toggle_at = None;
                return true;
            }
        }
        false
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending_mute_toggle_at
    }
}

/// Reçoit les notifications de Windows quand le volume ou le mute de
/// l'endpoint changent (touches clavier, potentiomètres, molette, mélangeur…).
#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback {
    tx: Sender<Command>,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if !pnotify.is_null() {
            let data = unsafe { *pnotify };
            if data.guidEventContext == OUR_EVENT_CONTEXT {
                return Ok(());
            }
        }
        let _ = self.tx.send(Command::Wake);
        Ok(())
    }
}

struct Session {
    id: String,
    endpoint: IAudioEndpointVolume,
    tracker: ExternalVolumeTracker,
    original_volume: f32,
    original_mute: bool,
    parked: bool,
    is_virtual: bool,
    subscribed: bool,
    notify: IAudioEndpointVolumeCallback,
}

/// Handle utilisé par l'interface : lecture sans verrou des valeurs, écriture
/// directe du gain master.
pub struct MasterVolume {
    shared: Arc<Shared>,
    tx: Sender<Command>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl MasterVolume {
    /// `gain_sink` est le gain linéaire partagé avec le moteur audio
    /// (`Engine::master_gain`).
    pub fn start(gain_sink: Arc<AtomicU32>) -> Self {
        let shared = Arc::new(Shared {
            volume: AtomicU32::new(1.0f32.to_bits()),
            mute: AtomicBool::new(false),
            available: AtomicBool::new(false),
            device_id: Mutex::new(String::new()),
            device_name: Mutex::new(String::new()),
            gain_sink,
            sink_force_muted: Arc::new(AtomicBool::new(false)),
        });
        shared.publish_gain();
        let (tx, rx) = unbounded();
        let worker_shared = shared.clone();
        let callback_tx = tx.clone();
        let join = thread::Builder::new()
            .name("dfw-master-volume".into())
            .spawn(move || worker(worker_shared, rx, callback_tx))
            .ok();
        Self {
            shared,
            tx,
            join: Mutex::new(join),
        }
    }

    /// Position du curseur volume master 0..1 (1 = 0 dB, aucune atténuation).
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume.load(Ordering::Relaxed))
    }

    pub fn is_muted(&self) -> bool {
        self.shared.mute.load(Ordering::Relaxed)
    }

    /// `true` tant que les touches de volume système peuvent être suivies
    /// (une sortie de lecture par défaut est disponible).
    pub fn available(&self) -> bool {
        self.shared.available.load(Ordering::Relaxed)
    }

    /// Nom complet de la sortie par défaut suivie (vide si indisponible).
    pub fn device_name(&self) -> String {
        self.shared.device_name.lock().clone()
    }

    /// Règle le volume master : atténue immédiatement toutes les sorties.
    /// Ne modifie jamais le volume Windows.
    pub fn set_volume(&self, volume: f32) {
        let v = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.shared.volume.store(v.to_bits(), Ordering::Relaxed);
        self.shared.publish_gain();
    }

    pub fn set_mute(&self, mute: bool) {
        self.shared.mute.store(mute, Ordering::Relaxed);
        self.shared.publish_gain();
    }

    pub fn toggle_mute(&self) {
        self.set_mute(!self.is_muted());
    }

    /// Relance immédiatement une synchronisation avec la sortie par défaut.
    pub fn refresh(&self) {
        let _ = self.tx.send(Command::Refresh);
    }

    /// Drapeau partagé avec `IsolationManager` : `true` si la sortie par défaut
    /// actuelle est une sortie physique secondaire forcée en muet.
    pub fn sink_force_muted_flag(&self) -> Arc<AtomicBool> {
        self.shared.sink_force_muted.clone()
    }
}

impl Drop for MasterVolume {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(join) = self.join.lock().take() {
            let _ = join.join();
        }
    }
}

/// Sondage de repli quand l'abonnement aux notifications a échoué.
const POLL_UNSUBSCRIBED: Duration = Duration::from_millis(40);
/// Intervalle de vérification de la sortie par défaut et filet de sécurité.
const ENUM_INTERVAL: Duration = Duration::from_millis(1000);
/// Intervalle de vérification quand aucune sortie par défaut n'est trouvée.
const NO_ENDPOINT_INTERVAL: Duration = Duration::from_millis(400);

fn worker(shared: Arc<Shared>, rx: Receiver<Command>, callback_tx: Sender<Command>) {
    let _com = ComGuard::new();
    let mut enumerator: Option<IMMDeviceEnumerator> = None;
    let mut session: Option<Session> = None;
    let mut next_enum = Instant::now();
    let mut force_enum = false;

    'main: loop {
        let poll = match &session {
            Some(s) if s.subscribed => ENUM_INTERVAL,
            Some(_) => POLL_UNSUBSCRIBED,
            None => NO_ENDPOINT_INTERVAL,
        };
        let now = Instant::now();
        let mut wait = if force_enum {
            Duration::ZERO
        } else {
            next_enum.saturating_duration_since(now).min(poll)
        };
        if let Some(deadline) = session.as_ref().and_then(|s| s.tracker.next_deadline()) {
            wait = wait.min(deadline.saturating_duration_since(now));
        }

        let mut sync = false;
        match rx.recv_timeout(wait) {
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Command::Refresh) => force_enum = true,
            Ok(Command::Wake) => sync = true,
            Err(RecvTimeoutError::Timeout) => sync = true,
        }
        loop {
            match rx.try_recv() {
                Ok(Command::Shutdown) => break 'main,
                Ok(Command::Refresh) => force_enum = true,
                Ok(Command::Wake) => sync = true,
                Err(_) => break,
            }
        }

        // 1) Variations externes de l'endpoint reportées sur le volume master.
        if let Some(s) = session.as_mut() {
            if sync {
                sync_external(s, &shared);
            }
            if s.tracker.poll_pending_mute(Instant::now()) {
                let next = !shared.mute.load(Ordering::Relaxed);
                shared.mute.store(next, Ordering::Relaxed);
                shared.publish_gain();
            }
        }

        // 2) Changement éventuel de sortie par défaut.
        if force_enum || Instant::now() >= next_enum {
            force_enum = false;
            if enumerator.is_none() {
                enumerator =
                    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok();
            }
            let want = enumerator.as_ref().and_then(default_render_endpoint);
            match want {
                Some((id, name)) => {
                    let same = session.as_ref().map(|s| s.id == id).unwrap_or(false);
                    if !same {
                        if let Some(old) = session.take() {
                            release(old);
                        }
                        session = enumerator.as_ref().and_then(|en| {
                            let force_muted = shared.sink_force_muted.load(Ordering::Acquire);
                            acquire(en, &id, &name, force_muted, &callback_tx)
                        });
                    }
                    *shared.device_id.lock() = id;
                    *shared.device_name.lock() = name;
                    shared
                        .available
                        .store(session.is_some(), Ordering::Relaxed);
                }
                None => {
                    if let Some(old) = session.take() {
                        release(old);
                    }
                    shared.available.store(false, Ordering::Relaxed);
                    shared.device_id.lock().clear();
                    shared.device_name.lock().clear();
                }
            }
            next_enum = Instant::now()
                + if session.is_some() {
                    ENUM_INTERVAL
                } else {
                    NO_ENDPOINT_INTERVAL
                };
        }
    }

    if let Some(old) = session.take() {
        release(old);
    }
}

/// Compare l'état de l'endpoint à sa référence ; toute variation externe est
/// reportée sur le volume master puis l'endpoint Windows est restauré.
fn sync_external(s: &mut Session, shared: &Shared) {
    let Ok(obs_vol) = (unsafe { s.endpoint.GetMasterVolumeLevelScalar() }) else {
        return;
    };
    let obs_mute = unsafe { s.endpoint.GetMute() }
        .map(|m| m.as_bool())
        .unwrap_or(s.tracker.baseline_mute);
    let force_muted = shared.sink_force_muted.load(Ordering::Acquire);
    let actions = s
        .tracker
        .on_sample(Instant::now(), obs_vol, obs_mute, force_muted);

    if let Some(delta) = actions.volume_delta {
        let current = f32::from_bits(shared.volume.load(Ordering::Relaxed));
        let next = ((current + delta).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
        shared.volume.store(next.to_bits(), Ordering::Relaxed);
        if actions.unmute_master {
            shared.mute.store(false, Ordering::Relaxed);
        }
        shared.publish_gain();
    } else if actions.toggle_mute {
        let next = !shared.mute.load(Ordering::Relaxed);
        shared.mute.store(next, Ordering::Relaxed);
        shared.publish_gain();
    }

    if actions.restore_volume {
        unsafe {
            let _ = s
                .endpoint
                .SetMasterVolumeLevelScalar(s.tracker.baseline_volume, &OUR_EVENT_CONTEXT);
        }
    }
    if actions.restore_mute {
        let target_mute = force_muted || s.tracker.baseline_mute;
        unsafe {
            let _ = s.endpoint.SetMute(target_mute, &OUR_EVENT_CONTEXT);
        }
    }
}

/// Ouvre l'endpoint, mémorise son état d'origine, le parque à 50 % s'il est
/// virtuel ou forcé en muet (pour toujours avoir ±50 % de marge à la molette),
/// puis s'abonne aux notifications COM.
fn acquire(
    en: &IMMDeviceEnumerator,
    id: &str,
    name: &str,
    force_muted: bool,
    callback_tx: &Sender<Command>,
) -> Option<Session> {
    let device = super::devices::open_device(en, id).ok()?;
    let endpoint: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    let original_volume = unsafe { endpoint.GetMasterVolumeLevelScalar() }.unwrap_or(1.0);
    let original_mute = unsafe { endpoint.GetMute() }
        .map(|m| m.as_bool())
        .unwrap_or(false);
    let is_virtual = is_virtual_name(name);

    let (baseline_volume, baseline_mute, parked) = if is_virtual {
        unsafe {
            let _ = endpoint.SetMasterVolumeLevelScalar(0.50, &OUR_EVENT_CONTEXT);
            let _ = endpoint.SetMute(false, &OUR_EVENT_CONTEXT);
        }
        (0.50, false, true)
    } else if force_muted {
        unsafe {
            let _ = endpoint.SetMasterVolumeLevelScalar(0.50, &OUR_EVENT_CONTEXT);
        }
        (0.50, true, true)
    } else {
        (original_volume, original_mute, false)
    };

    let notify: IAudioEndpointVolumeCallback = VolumeCallback {
        tx: callback_tx.clone(),
    }
    .into();
    let subscribed = unsafe { endpoint.RegisterControlChangeNotify(&notify) }.is_ok();
    Some(Session {
        id: id.to_string(),
        endpoint,
        tracker: ExternalVolumeTracker::new(baseline_volume, baseline_mute),
        original_volume,
        original_mute,
        parked,
        is_virtual,
        subscribed,
        notify,
    })
}

fn release(session: Session) {
    if session.subscribed {
        unsafe { session.endpoint.UnregisterControlChangeNotify(&session.notify) }.ok();
    }
    if session.parked {
        unsafe {
            let _ = session
                .endpoint
                .SetMasterVolumeLevelScalar(session.original_volume, &OUR_EVENT_CONTEXT);
            if session.is_virtual {
                let _ = session
                    .endpoint
                    .SetMute(session.original_mute, &OUR_EVENT_CONTEXT);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_steps_on_muted_sink_never_toggle_mute() {
        let mut tracker = ExternalVolumeTracker::new(0.50, true);
        let t0 = Instant::now();
        for step in 0..6 {
            let base = t0 + Duration::from_millis(step * 150);
            // 1) Windows émet SetMute(FALSE) juste avant le pas de volume.
            let a1 = tracker.on_sample(base, 0.50, false, true);
            assert!(!a1.toggle_mute, "step {step}: ne doit pas basculer le mute");
            assert!(a1.restore_mute);
            // 2) Puis le vrai cran de volume arrive 5 ms plus tard.
            let a2 = tracker.on_sample(base + Duration::from_millis(5), 0.52, false, true);
            assert!(!a2.toggle_mute, "step {step}: ne doit pas basculer le mute");
            assert!((a2.volume_delta.unwrap() - 0.02).abs() < 1e-5);
            assert!(a2.unmute_master);
            assert!(a2.restore_volume);
            assert!(a2.restore_mute);
            // 3) Même après 100 ms, aucun toggle en attente ne doit se déclencher.
            assert!(!tracker.poll_pending_mute(base + Duration::from_millis(100)));
        }
    }

    #[test]
    fn standalone_mute_button_on_muted_sink_toggles_after_window() {
        let mut tracker = ExternalVolumeTracker::new(0.50, true);
        let t0 = Instant::now();
        let a = tracker.on_sample(t0, 0.50, false, true);
        assert!(!a.toggle_mute);
        assert!(a.restore_mute);
        assert!(!tracker.poll_pending_mute(t0 + Duration::from_millis(10)));
        assert!(tracker.poll_pending_mute(t0 + Duration::from_millis(80)));
    }

    #[test]
    fn wheel_step_then_trailing_mute_does_not_toggle() {
        let mut tracker = ExternalVolumeTracker::new(0.50, false);
        let t0 = Instant::now();
        let a1 = tracker.on_sample(t0, 0.48, false, false);
        assert!((a1.volume_delta.unwrap() + 0.02).abs() < 1e-5);
        let a2 = tracker.on_sample(t0 + Duration::from_millis(10), 0.50, true, false);
        assert!(!a2.toggle_mute);
        assert!(a2.restore_mute);
        assert!(!tracker.poll_pending_mute(t0 + Duration::from_millis(120)));
    }

    #[test]
    fn unmuted_baseline_mute_key_toggles_immediately() {
        let mut tracker = ExternalVolumeTracker::new(0.50, false);
        let t0 = Instant::now();
        let a = tracker.on_sample(t0, 0.50, true, false);
        assert!(a.toggle_mute);
        assert!(a.restore_mute);
    }
}
