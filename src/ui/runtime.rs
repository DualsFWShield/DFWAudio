//! Cœur d'exécution sans dépendance GPU/OpenGL : utilisé tel quel au démarrage
//! `--minimized` (audio actif en quelques dizaines de ms, ~0 % CPU au repos),
//! puis transféré sans coupure audio vers `egui`/`eframe` lorsque l'utilisateur
//! ouvre la fenêtre.

use crate::audio::capture::CaptureTarget;
use crate::audio::devices::{
    apply_capabilities, device_matches_cable_name, enumerate_devices_fast,
    mark_managed_virtual_devices, probe_capabilities_by_id, render_endpoint_usable,
    DeviceCapabilities, DeviceInfo, Flow,
};
use crate::audio::format::AudioFormat;
use crate::audio::hotplug::{HotplugEvent, HotplugWatcher};
use crate::audio::isolation::{
    rank_sink_candidates, set_default_render_endpoint, IsolationManager, IsolationStatus,
    SinkCandidate,
};
use crate::audio::output::{OutputControl, StreamMode};
use crate::audio::sessions::{enumerate_audio_apps, AudioAppInfo};
use crate::audio::system_volume::MasterVolume;
use crate::autostart;
use crate::engine::{Engine, EngineEvent, RouteSpec};
use crate::logger;
use crate::settings::{
    pick_startup_profile, DedicatedRouteSettings, OutputEntry, OutputSettings, Profile,
    RouteSettings, Settings, SwitchRule,
};
use crate::tray::{Tray, TrayAction, TrayState};
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender};
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use dfw_virtual_cables::embedded::EmbeddedController;

pub(super) const AUTOSAVE_DELAY: Duration = Duration::from_millis(700);
const AUTOSAVE_CHECK_INTERVAL: Duration = Duration::from_millis(400);
pub(super) const APPS_POLL_INTERVAL: Duration = Duration::from_millis(1800);
pub(super) const HEADLESS_APPS_POLL_INTERVAL: Duration = Duration::from_millis(2500);
pub(super) const HEADLESS_BOOT_RETRY_INTERVAL: Duration = Duration::from_millis(1000);
const PENDING_ISOLATE_TIMEOUT: Duration = Duration::from_secs(20);
const DEDICATED_CABLE_TIMEOUT: Duration = Duration::from_secs(25);
const DEDICATED_CABLE_NAME_MAX: usize = 64;

/// Application routée vers son propre câble virtuel exclusif.
#[derive(Clone, Debug)]
pub(super) struct DedicatedRouteState {
    pub(super) exe_name: String,
    pub(super) display_name: String,
    pub(super) cable_name: String,
    pub(super) serial: Option<String>,
    device_id: Option<String>,
    route_id: String,
    previous_route: Option<RouteSettings>,
    started_at: Instant,
}

impl DedicatedRouteState {
    fn from_settings(d: &DedicatedRouteSettings) -> Self {
        let exe = d.exe_name.trim().to_lowercase();
        Self {
            route_id: format!("app:{exe}"),
            exe_name: exe,
            display_name: d.display_name.clone(),
            cable_name: d.cable_name.clone(),
            serial: d.serial.clone(),
            device_id: None,
            previous_route: d.previous_route.clone(),
            started_at: Instant::now(),
        }
    }

    fn to_settings(&self) -> DedicatedRouteSettings {
        DedicatedRouteSettings {
            exe_name: self.exe_name.clone(),
            display_name: self.display_name.clone(),
            cable_name: self.cable_name.clone(),
            serial: self.serial.clone(),
            previous_route: self.previous_route.clone(),
        }
    }
}

#[derive(Clone, Debug)]
struct PendingCableRemoval {
    cable_name: String,
    removed_serial: Option<String>,
    since: Instant,
}

/// Écrivain disque asynchrone (dernier état gagnant) : empêche les écritures JSON
/// ou les retries Windows Defender/OneDrive de bloquer le thread UI.
struct SettingsWriter {
    shared: Arc<(Mutex<SettingsWriterState>, Condvar)>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct SettingsWriterState {
    pending: Option<Settings>,
    stop: bool,
}

impl SettingsWriter {
    fn start() -> Self {
        let shared = Arc::new((Mutex::new(SettingsWriterState::default()), Condvar::new()));
        let s = shared.clone();
        let join = thread::Builder::new()
            .name("dfw-settings".into())
            .spawn(move || loop {
                let next = {
                    let mut st = s.0.lock();
                    loop {
                        if let Some(snap) = st.pending.take() {
                            break Some(snap);
                        }
                        if st.stop {
                            return;
                        }
                        s.1.wait(&mut st);
                    }
                };
                if let Some(snap) = next {
                    if let Err(e) = snap.save() {
                        logger::error(format!("Sauvegarde des réglages : {e}"));
                    }
                }
            })
            .ok();
        Self {
            shared,
            join: Mutex::new(join),
        }
    }

    fn enqueue(&self, snap: Settings) {
        let mut st = self.shared.0.lock();
        st.pending = Some(snap);
        self.shared.1.notify_one();
    }

    fn flush_and_stop(&self) {
        {
            let mut st = self.shared.0.lock();
            st.stop = true;
            self.shared.1.notify_all();
        }
        if let Some(j) = self.join.lock().take() {
            let _ = j.join();
        }
    }
}

/// Signal de réveil interchangeable entre la boucle headless et `egui::Context`.
#[derive(Clone, Default)]
pub(super) struct WakeSignal {
    inner: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl WakeSignal {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn set(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.lock() = Some(cb);
    }

    #[allow(dead_code)]
    pub(super) fn clear(&self) {
        *self.inner.lock() = None;
    }

    pub(super) fn wake(&self) {
        let cb = self.inner.lock().clone();
        if let Some(f) = cb {
            f();
        }
    }

    pub(super) fn as_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let cloned = self.clone();
        Arc::new(move || cloned.wake())
    }
}

pub(super) struct DevicesResult {
    pub(super) render: Result<Vec<DeviceInfo>, String>,
    pub(super) capture: Result<Vec<DeviceInfo>, String>,
}

pub(super) fn failed_retry_delay(attempts: u32) -> Duration {
    match attempts {
        0 => Duration::from_secs(1),
        1 => Duration::from_secs(2),
        2 => Duration::from_secs(3),
        3..=6 => Duration::from_secs(5),
        _ => Duration::from_secs(10),
    }
}

pub(super) struct FailedOutput {
    pub(super) id: String,
    pub(super) control: Arc<OutputControl>,
    pub(super) error: String,
    pub(super) next_retry: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToastKind {
    Info,
    Error,
}

pub(super) struct Toast {
    pub(super) text: String,
    pub(super) kind: ToastKind,
    pub(super) at: Instant,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum ActiveView {
    Sources,
    Output(String),
    Failed(String),
}

#[derive(Clone)]
pub(super) struct SwitchSnapshot {
    pub(super) outputs: Vec<OutputEntry>,
    pub(super) routes: Vec<RouteSettings>,
    pub(super) active_profile: Option<String>,
    pub(super) view: ActiveView,
}

#[derive(Clone)]
pub(super) struct ActiveSwitch {
    pub(super) rule_id: String,
    pub(super) device_id: String,
    pub(super) device_name: String,
    pub(super) snapshot: SwitchSnapshot,
}

/// Détecte les profils Bluetooth téléphonie mono (Hands-Free AG / HFP) pour
/// privilégier systématiquement le endpoint Stéréo (A2DP) des casques sans fil.
pub(super) fn is_hands_free_bluetooth(dev: &DeviceInfo) -> bool {
    let n = format!(
        "{} {}",
        dev.name.to_lowercase(),
        dev.role_name.as_deref().unwrap_or("").to_lowercase()
    );
    [
        "hands-free",
        "ag audio",
        "casque pour téléphone",
        "headset earphone",
        "hfp",
    ]
    .iter()
    .any(|k| n.contains(k))
}

/// Trouve le meilleur endpoint de sortie correspondant à une règle du Device Switcher.
pub(super) fn match_device_for_rule<'a>(
    rule: &SwitchRule,
    render: &'a [DeviceInfo],
) -> Option<&'a DeviceInfo> {
    if !rule.enabled {
        return None;
    }
    if let Some(id) = &rule.device_id {
        if let Some(dev) = render.iter().find(|d| &d.id == id) {
            return Some(dev);
        }
    }
    let needle = rule.match_text.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let explicit_virtual = is_virtual_keyword(&needle);
    let matches: Vec<&DeviceInfo> = render
        .iter()
        .filter(|d| {
            if d.is_virtual && !explicit_virtual {
                return false;
            }
            let adapter_hit = d
                .adapter_name
                .as_deref()
                .is_some_and(|a| a.to_lowercase().contains(&needle));
            adapter_hit
                || d.display_name.to_lowercase().contains(&needle)
                || d.name.to_lowercase().contains(&needle)
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    if let Some(stereo) = matches.iter().copied().find(|d| !is_hands_free_bluetooth(d)) {
        return Some(stereo);
    }
    Some(matches[0])
}

fn is_virtual_keyword(needle: &str) -> bool {
    ["virtual", "cable", "dfw", "vb-audio", "voicemeeter", "sonar"]
        .iter()
        .any(|k| needle.contains(k))
}

/// Demande à Windows de libérer les pages mémoire inutilisées du working set.
pub(super) fn trim_process_working_set() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub(super) struct AppCore {
    pub(super) wake: WakeSignal,
    pub(super) engine: Engine,
    pub(super) master: MasterVolume,
    pub(super) isolation: IsolationManager,
    pub(super) hotplug: Option<HotplugWatcher>,
    pub(super) tray: Option<Tray>,
    pub(super) virtual_cables: Arc<EmbeddedController>,
    last_vc_gen: u64,
    pub(super) pending_isolate_cable: Option<String>,
    pending_isolate_since: Option<Instant>,
    vc_endpoint_missing_since: Option<Instant>,
    vc_last_auto_resync: Option<Instant>,
    vc_auto_resync_attempts: u8,
    pub(super) vc_endpoint_warning: Option<String>,
    pub(super) dedicated_routes: Vec<DedicatedRouteState>,
    dedicated_pending_removals: Vec<PendingCableRemoval>,

    pub(super) render: Vec<DeviceInfo>,
    pub(super) capture: Vec<DeviceInfo>,
    devices_tx: Sender<DevicesResult>,
    devices_rx: Receiver<DevicesResult>,
    pub(super) devices_refreshing: bool,
    devices_refresh_queued: bool,
    pub(super) devices_error: Option<String>,

    caps_tx: Sender<HashMap<String, (Option<AudioFormat>, DeviceCapabilities)>>,
    caps_rx: Receiver<HashMap<String, (Option<AudioFormat>, DeviceCapabilities)>>,
    caps_cache: HashMap<String, (Option<AudioFormat>, DeviceCapabilities)>,

    apps_tx: Sender<Vec<AudioAppInfo>>,
    apps_rx: Receiver<Vec<AudioAppInfo>>,
    pub(super) apps_refreshing: bool,
    pub(super) apps_last_poll: Instant,

    pub(super) order: Vec<String>,
    pub(super) view: ActiveView,
    pub(super) failed: Vec<FailedOutput>,
    auto_retrying: HashSet<String>,
    retry_attempts: HashMap<String, u32>,
    pub(super) profiles: Vec<Profile>,
    pub(super) active_profile: Option<String>,
    pub(super) toast: Option<Toast>,

    pub(super) autostart: bool,
    pub(super) fast_boot: bool,
    pub(super) start_minimized: bool,
    pub(super) auto_isolate: bool,
    pub(super) global_hotkeys: bool,
    pub(super) auto_check_updates: bool,
    pub(super) update_checked_once: bool,
    pub(super) device_switcher_enabled: bool,
    pub(super) switch_rules: Vec<SwitchRule>,
    pub(super) active_switch: Option<ActiveSwitch>,
    suppressed_switch_rules: HashSet<String>,
    pub(super) window_size: Option<[f32; 2]>,
    pub(super) window_pos: Option<[f32; 2]>,

    pub(super) pending_restore: Option<Settings>,
    /// Sortie par défaut Windows à restaurer si l'isolation était encore active
    /// au démarrage (arrêt brutal précédent).
    pub(super) iso_previous_default: Option<String>,
    last_saved: Option<Settings>,
    save_dirty_since: Option<Instant>,
    last_autosave_check: Instant,
    settings_writer: SettingsWriter,
    last_tray_state: TrayState,
    boot_retry_at: Instant,
    pub(super) shutdown_done: bool,
}

impl AppCore {
    pub(super) fn new(
        saved: Option<Settings>,
        wake: WakeSignal,
        main_hwnd: isize,
        headless: bool,
    ) -> Self {
        let (devices_tx, devices_rx) = unbounded();
        let (caps_tx, caps_rx) = unbounded();
        let (apps_tx, apps_rx) = unbounded();
        let mut engine = Engine::new();

        let mut pending_restore = None;
        let mut profiles = Vec::new();
        let mut active_profile = None;
        let mut cfg_start_min = true;
        let mut auto_isolate = false;
        let mut global_hotkeys = true;
        let mut auto_check_updates = true;
        let mut device_switcher_enabled = true;
        let mut switch_rules = Vec::new();
        let mut window_size = None;
        let mut window_pos = None;
        let mut iso_previous_default = None;
        let mut dedicated_routes: Vec<DedicatedRouteState> = Vec::new();
        let mut view = ActiveView::Sources;

        if let Some(s) = saved {
            engine.latency = s.latency;
            engine.stream_mode = s.stream_mode;
            profiles = s.profiles.clone();
            active_profile = s.active_profile.clone();
            cfg_start_min = s.start_minimized;
            auto_isolate = s.auto_isolate;
            global_hotkeys = s.global_hotkeys;
            auto_check_updates = s.auto_check_updates;
            device_switcher_enabled = s.device_switcher_enabled;
            switch_rules = s.switch_rules.clone();
            window_size = s.window_size;
            window_pos = s.window_pos;
            iso_previous_default = s.isolation_previous_default.clone();
            dedicated_routes = s
                .dedicated_routes
                .iter()
                .map(DedicatedRouteState::from_settings)
                .collect();
            if let Some(sel) = &s.selected {
                view = ActiveView::Output(sel.clone());
            }
            pending_restore = Some(s);
        } else {
            engine.set_routes(vec![RouteSpec::system_default()]);
        }

        autostart::sync_if_enabled(cfg_start_min);

        let wake_cb = wake.as_callback();
        engine.set_wake_callback(wake_cb.clone());
        let master_gain = engine.master_gain.clone();
        let master = MasterVolume::start(master_gain);
        master.set_wake_callback(wake_cb.clone());
        if let Some(s) = &pending_restore {
            master.set_volume(s.master_volume);
            master.set_mute(s.master_mute);
        }

        let tray = Some(Tray::start(wake_cb.clone(), main_hwnd, global_hotkeys));
        let hotplug = Some(HotplugWatcher::start(wake_cb.clone()));
        let virtual_cables = EmbeddedController::start(wake_cb, main_hwnd);

        let mut core = Self {
            wake,
            engine,
            master,
            isolation: IsolationManager::new(),
            hotplug,
            tray,
            virtual_cables,
            last_vc_gen: 0,
            pending_isolate_cable: None,
            pending_isolate_since: None,
            vc_endpoint_missing_since: None,
            vc_last_auto_resync: None,
            vc_auto_resync_attempts: 0,
            vc_endpoint_warning: None,
            dedicated_routes,
            dedicated_pending_removals: Vec::new(),
            render: Vec::new(),
            capture: Vec::new(),
            devices_tx,
            devices_rx,
            devices_refreshing: false,
            devices_refresh_queued: false,
            devices_error: None,
            caps_tx,
            caps_rx,
            caps_cache: HashMap::new(),
            apps_tx,
            apps_rx,
            apps_refreshing: false,
            apps_last_poll: Instant::now() - APPS_POLL_INTERVAL,
            order: Vec::new(),
            view,
            failed: Vec::new(),
            auto_retrying: HashSet::new(),
            retry_attempts: HashMap::new(),
            profiles,
            active_profile,
            toast: None,
            autostart: autostart::is_enabled(),
            fast_boot: autostart::is_fast_boot_enabled(),
            start_minimized: cfg_start_min,
            auto_isolate,
            global_hotkeys,
            auto_check_updates,
            update_checked_once: false,
            device_switcher_enabled,
            switch_rules,
            active_switch: None,
            suppressed_switch_rules: HashSet::new(),
            window_size,
            window_pos,
            pending_restore,
            iso_previous_default,
            last_saved: None,
            save_dirty_since: None,
            last_autosave_check: Instant::now(),
            settings_writer: SettingsWriter::start(),
            last_tray_state: TrayState::default(),
            boot_retry_at: Instant::now() + HEADLESS_BOOT_RETRY_INTERVAL,
            shutdown_done: false,
        };

        if headless {
            let boot_t0 = Instant::now();
            let res = thread::spawn(|| enumerate_devices_fast(Flow::Render)).join();
            match res {
                Ok(Ok(mut render)) if !render.is_empty() => {
                    let cable_names = core.managed_cable_names();
                    mark_managed_virtual_devices(&mut render, &cable_names);
                    core.render = render;
                    core.devices_error = None;
                    core.restore_settings(true);
                    core.sync_tray_state();
                    logger::info(format!(
                        "Démarrage arrière-plan prêt en {} ms ({} sortie(s))",
                        boot_t0.elapsed().as_millis(),
                        core.order.len()
                    ));
                }
                Ok(Ok(_)) => {
                    logger::warn("Aucun périphérique de sortie prêt au boot — nouvelle tentative.");
                    core.request_devices(true, true);
                }
                Ok(Err(e)) => {
                    logger::warn(format!("Énumération rapide au boot : {e}"));
                    core.devices_error = Some(e);
                    core.request_devices(true, true);
                }
                Err(_) => {
                    core.request_devices(true, true);
                }
            }
            if core.engine.has_individual_app_routes() {
                core.request_apps();
            }
        } else {
            core.request_devices(true, false);
            core.request_apps();
        }
        core
    }

    // ------------------------------------------------------------ utilitaires

    pub(super) fn set_info(&mut self, text: impl Into<String>) {
        let s = text.into();
        logger::info(&s);
        self.toast = Some(Toast {
            text: s,
            kind: ToastKind::Info,
            at: Instant::now(),
        });
    }

    pub(super) fn set_error(&mut self, text: impl Into<String>) {
        let s = text.into();
        logger::error(&s);
        self.toast = Some(Toast {
            text: s,
            kind: ToastKind::Error,
            at: Instant::now(),
        });
    }

    pub(super) fn device_full_name(&self, id: &str) -> String {
        self.render
            .iter()
            .chain(self.capture.iter())
            .find(|d| d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| {
                let tail: String = id
                    .chars()
                    .rev()
                    .take(8)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("Périphérique {tail}")
            })
    }

    pub(super) fn device_info(&self, id: &str) -> Option<&DeviceInfo> {
        self.render
            .iter()
            .chain(self.capture.iter())
            .find(|d| d.id == id)
    }

    pub(super) fn device_name(&self, id: &str) -> String {
        self.device_info(id)
            .map(|d| d.short_name())
            .unwrap_or_else(|| self.device_full_name(id))
    }

    pub(super) fn output_display_name(&self, id: &str) -> String {
        if let Some(ctl) = self.engine.output_control(id) {
            if let Some(alias) = ctl.alias() {
                return alias;
            }
        }
        if let Some(f) = self.failed.iter().find(|f| f.id == id) {
            if let Some(alias) = f.control.alias() {
                return alias;
            }
        }
        self.device_name(id)
    }

    // ------------------------------------------------------------ énumération 2 phases

    pub(super) fn request_devices(&mut self, force: bool, headless: bool) {
        if self.devices_refreshing {
            if force {
                self.devices_refresh_queued = true;
            }
            return;
        }
        self.devices_refreshing = true;
        self.devices_refresh_queued = false;
        let tx = self.devices_tx.clone();
        let caps_tx = self.caps_tx.clone();
        let wake = self.wake.clone();
        let cached_formats: HashMap<String, Option<AudioFormat>> = if headless {
            HashMap::new()
        } else {
            self.caps_cache
                .iter()
                .map(|(k, (fmt, _))| (k.clone(), *fmt))
                .collect()
        };

        thread::spawn(move || {
            let render = enumerate_devices_fast(Flow::Render);
            let capture = if headless {
                Ok(Vec::new())
            } else {
                enumerate_devices_fast(Flow::Capture)
            };

            let missing_caps: Vec<(String, Option<AudioFormat>)> = if !headless {
                render
                    .as_ref()
                    .map(|list| {
                        list.iter()
                            .filter(|d| cached_formats.get(&d.id) != Some(&d.format))
                            .map(|d| (d.id.clone(), d.format))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            let _ = tx.send(DevicesResult { render, capture });
            wake.wake();

            if !missing_caps.is_empty() {
                let probed = probe_capabilities_by_id(&missing_caps);
                if !probed.is_empty() {
                    let mut packed = HashMap::with_capacity(probed.len());
                    for (id, fmt) in missing_caps {
                        if let Some(c) = probed.get(&id) {
                            packed.insert(id, (fmt, c.clone()));
                        }
                    }
                    if !packed.is_empty() {
                        let _ = caps_tx.send(packed);
                        wake.wake();
                    }
                }
            }
        });
    }

    pub(super) fn request_apps(&mut self) {
        if self.apps_refreshing {
            return;
        }
        self.apps_refreshing = true;
        self.apps_last_poll = Instant::now();
        let tx = self.apps_tx.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let apps = enumerate_audio_apps();
            let _ = tx.send(apps);
            wake.wake();
        });
    }

    pub(super) fn drain_apps(&mut self) {
        while let Ok(apps) = self.apps_rx.try_recv() {
            self.apps_refreshing = false;
            self.engine.reconcile_routes(Some(apps));
        }
    }

    pub(super) fn sync_tray_state(&mut self) {
        let isolated = matches!(
            self.isolation.status_fast(&self.render, &self.order),
            IsolationStatus::AlreadyIsolated { .. }
        );
        if self.pending_restore.is_none() {
            self.master.set_isolated_sink(isolated);
        }
        let next = TrayState {
            master_volume: self.master.volume(),
            master_muted: self.master.is_muted(),
            output_count: self.order.len(),
            isolated,
            profiles: self.profiles.iter().map(|p| p.name.clone()).collect(),
            active_profile: self.active_profile.clone(),
            active_switch_label: self
                .active_switch
                .as_ref()
                .map(|s| s.device_name.clone()),
        };
        if next != self.last_tray_state {
            self.last_tray_state = next.clone();
            if let Some(tray) = &self.tray {
                tray.update_state(next);
            }
        }
    }

    // ------------------------------------------------------------ isolation

    /// Nom de la sortie par défaut Windows si elle fait partie des sorties
    /// actives DFW. Le mode exclusif sur cette sortie bloquerait toutes les
    /// autres applications (elles ne peuvent plus ouvrir le périphérique).
    pub(super) fn default_output_active_name(&self) -> Option<String> {
        let def = self.render.iter().find(|d| d.is_default)?;
        if self.order.contains(&def.id) || self.engine.has_output(&def.id) {
            Some(def.short_name())
        } else {
            None
        }
    }

    /// Force le mode partagé quand la sortie par défaut Windows figure dans
    /// les sorties à démarrer (reprise de réglages / chargement de profil).
    fn avoid_exclusive_on_default(&mut self, output_ids: &[String], context: &str) {
        if self.engine.stream_mode != StreamMode::Exclusive {
            return;
        }
        let Some(def) = self.render.iter().find(|d| d.is_default) else {
            return;
        };
        if !output_ids.iter().any(|id| id == &def.id) {
            return;
        }
        self.engine.stream_mode = StreamMode::Shared;
        let name = def.short_name();
        logger::warn(format!(
            "Mode exclusif désactivé ({context}) : « {name} » est la sortie par défaut Windows ; le mode partagé évite de bloquer les autres applications."
        ));
        self.set_info(format!(
            "Mode partagé activé : « {name} » est la sortie par défaut Windows (le mode exclusif bloquerait les autres applications)."
        ));
    }

    /// Vérifie en cours d'exécution qu'aucune sortie exclusive ne verrouille
    /// la sortie par défaut Windows (changement de sortie par défaut, hotplug,
    /// profil…). Si c'est le cas, rebascule proprement toutes les sorties en
    /// mode partagé.
    pub(super) fn ensure_exclusive_safe(&mut self, _headless: bool) {
        if self.engine.stream_mode != StreamMode::Exclusive {
            return;
        }
        let Some(name) = self.default_output_active_name() else {
            return;
        };
        match self.engine.set_stream_mode(StreamMode::Shared) {
            Ok(()) => {
                logger::warn(format!(
                    "Mode exclusif désactivé automatiquement : « {name} » est la sortie par défaut Windows ; retour en mode partagé pour ne pas bloquer les autres applications."
                ));
                self.set_info(format!(
                    "Mode partagé activé automatiquement : « {name} » est la sortie par défaut Windows."
                ));
                self.save_if_dirty();
            }
            Err(e) => {
                logger::warn(format!(
                    "Impossible de repasser en mode partagé pour « {name} » : {e}"
                ));
            }
        }
    }

    /// Premier puits réellement utilisable (flux partagé ouvrable), en essayant
    /// d'abord `preferred` puis tous les candidats classés par priorité. Évite
    /// de basculer la sortie par défaut Windows vers un câble virtuel bloqué
    /// (« périphérique occupé »), ce qui couperait tout le son système.
    pub(super) fn resolve_operational_sink(
        &self,
        preferred: Option<&SinkCandidate>,
    ) -> Option<SinkCandidate> {
        let mut candidates: Vec<SinkCandidate> = Vec::new();
        if let Some(p) = preferred {
            candidates.push(p.clone());
        }
        for c in rank_sink_candidates(&self.render, &self.order) {
            if !candidates.iter().any(|x| x.device_id == c.device_id) {
                candidates.push(c);
            }
        }
        for c in candidates {
            match render_endpoint_usable(&c.device_id) {
                Ok(()) => return Some(c),
                Err(e) => logger::warn(format!(
                    "Isolation anti-écho : puits « {} » indisponible — {e}",
                    c.name
                )),
            }
        }
        None
    }

    pub(super) fn activate_isolation_with(&mut self, sink: &SinkCandidate, headless: bool) {
        if let Err(e) = render_endpoint_usable(&sink.device_id) {
            self.set_error(format!(
                "Isolation anti-écho : « {} » n'est pas utilisable ({e}).",
                sink.name
            ));
            return;
        }
        let flag = self.master.sink_force_muted_flag();
        match self.isolation.activate(sink, &flag) {
            Ok(()) => {
                self.iso_previous_default =
                    self.isolation.previous_default_id().map(str::to_string);
                self.master.refresh();
                self.request_devices(true, headless);
                self.set_info(format!(
                    "Isolation active : Windows envoie désormais le son brut vers « {} »{}.",
                    sink.name,
                    if sink.is_virtual {
                        ""
                    } else {
                        " (mis en muet)"
                    }
                ));
            }
            Err(e) => self.set_error(format!("Isolation anti-écho : {e}")),
        }
    }

    /// Choisit le meilleur puits utilisable (en privilégiant `preferred`) et
    /// active l'isolation dessus.
    pub(super) fn activate_best_isolation(
        &mut self,
        preferred: Option<&SinkCandidate>,
        headless: bool,
    ) {
        let Some(sink) = self.resolve_operational_sink(preferred) else {
            self.set_error(
                "Isolation anti-écho : aucune sortie utilisable comme puits (câble virtuel occupé ou sortie indisponible).",
            );
            return;
        };
        self.activate_isolation_with(&sink, headless);
    }

    /// Si un arrêt brutal a laissé la sortie par défaut Windows sur un câble
    /// virtuel alors que l'isolation était active, restaure la sortie d'origine
    /// enregistrée dans les réglages.
    fn recover_isolation_default(&mut self, headless: bool) -> bool {
        let Some(prev) = self.iso_previous_default.clone() else {
            return false;
        };
        if !self.render.iter().any(|d| d.id == prev) {
            // Sortie d'origine momentanément absente : ne pas oublier l'info.
            return false;
        }
        let Some(cur) = self.render.iter().find(|d| d.is_default).cloned() else {
            return false;
        };
        if cur.id == prev {
            self.iso_previous_default = None;
            return true;
        }
        if cur.is_virtual {
            match set_default_render_endpoint(&prev) {
                Ok(()) => {
                    logger::info(format!(
                        "Isolation interrompue : sortie par défaut restaurée vers « {} ».",
                        self.device_name(&prev)
                    ));
                    self.iso_previous_default = None;
                    self.request_devices(true, headless);
                    return true;
                }
                Err(e) => {
                    logger::warn(format!(
                        "Isolation interrompue : restauration de la sortie par défaut impossible — {e}"
                    ));
                    return false;
                }
            }
        }
        // L'utilisateur a déjà choisi une autre sortie : rien à restaurer.
        self.iso_previous_default = None;
        true
    }

    pub(super) fn maybe_auto_isolate(&mut self, headless: bool) {
        if !self.auto_isolate || self.isolation.is_managed() {
            return;
        }
        if let IsolationStatus::DoublePlaybackRisk {
            suggested_sink, ..
        } = self.isolation.status(&self.render, &self.order)
        {
            if let Some(sink) = suggested_sink {
                if sink.is_virtual {
                    self.activate_best_isolation(Some(&sink), headless);
                    return;
                }
                let vc = self.virtual_cables.snapshot();
                if vc.driver_installed && vc.run_mode == dfw_virtual_cables::embedded::CableRunMode::Service {
                    let has_dfw = vc
                        .cables
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case("DFW Audio"));
                    if !has_dfw {
                        self.create_virtual_cable("DFW Audio".to_string(), true);
                        return;
                    }
                }
                self.activate_best_isolation(Some(&sink), headless);
            } else {
                let vc = self.virtual_cables.snapshot();
                if vc.driver_installed && vc.run_mode == dfw_virtual_cables::embedded::CableRunMode::Service {
                    let has_dfw = vc
                        .cables
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case("DFW Audio"));
                    if !has_dfw {
                        self.create_virtual_cable("DFW Audio".to_string(), true);
                    }
                }
            }
        }
    }

    pub(super) fn toggle_isolation(&mut self, headless: bool) {
        let flag = self.master.sink_force_muted_flag();
        if self.isolation.is_managed() {
            self.isolation.restore(&flag);
            self.iso_previous_default = None;
            self.master.refresh();
            self.request_devices(true, headless);
            self.set_info("Sortie par défaut Windows restaurée.");
            return;
        }
        match self.isolation.status(&self.render, &self.order) {
            IsolationStatus::DoublePlaybackRisk {
                suggested_sink: Some(sink),
                ..
            } if sink.is_virtual => self.activate_best_isolation(Some(&sink), headless),
            IsolationStatus::DoublePlaybackRisk { suggested_sink, .. } => {
                let vc = self.virtual_cables.snapshot();
                if vc.driver_installed {
                    let has_dfw = vc
                        .cables
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case("DFW Audio"));
                    if !has_dfw {
                        self.create_virtual_cable("DFW Audio".to_string(), true);
                    } else {
                        self.pending_isolate_cable = Some("DFW Audio".to_string());
                        self.pending_isolate_since = Some(Instant::now());
                        self.virtual_cables.resync();
                        self.set_info(
                            "Synchronisation du câble virtuel « DFW Audio » pour l'isolation…",
                        );
                    }
                    return;
                }
                if let Some(phys) = suggested_sink {
                    self.activate_best_isolation(Some(&phys), headless);
                } else {
                    self.set_error(
                        "Aucune sortie disponible pour isoler : installez usbip-win2 dans « Sources & Applis → Câbles virtuels intégrés » ou laissez une sortie secondaire libre.",
                    );
                }
            }
            IsolationStatus::AlreadyIsolated { sink_name, .. } => {
                self.set_info(format!("Déjà isolé via « {sink_name} »."));
            }
            IsolationStatus::NoDefaultDevice => {
                self.set_error("Aucune sortie par défaut Windows détectée.");
            }
        }
    }

    // ------------------------------------------------------------ câbles virtuels intégrés

    /// Vérifie que chaque câble configuré a bien un endpoint audio visible par
    /// Windows. Si le port USB/IP est attaché mais que Windows n'a créé aucun
    /// périphérique (attache fantôme, câble supprimé/recréé avec le même ID),
    /// force une resynchronisation complète puis signale l'échec au lieu de
    /// laisser l'isolation en attente et les avertissements de double lecture.
    fn check_virtual_cable_endpoints(&mut self) {
        let snap = self.virtual_cables.snapshot();
        if snap.cables.is_empty() {
            self.vc_endpoint_missing_since = None;
            self.vc_last_auto_resync = None;
            self.vc_auto_resync_attempts = 0;
            self.vc_endpoint_warning = None;
            return;
        }
        let missing: Vec<String> = snap
            .cables
            .iter()
            .filter(|c| {
                !self
                    .render
                    .iter()
                    .any(|d| device_matches_cable_name(d, &c.name))
            })
            .map(|c| c.name.clone())
            .collect();
        if missing.is_empty() {
            self.vc_endpoint_missing_since = None;
            self.vc_last_auto_resync = None;
            self.vc_auto_resync_attempts = 0;
            self.vc_endpoint_warning = None;
            return;
        }

        // Ne pas interrompre une opération déjà en cours (ajout, suppression, resync, reset UDE).
        if snap.busy_message.is_some()
            || matches!(
                snap.sync_status,
                Some((dfw_virtual_cables::embedded::StatusTone::Pending, _))
            )
        {
            self.vc_endpoint_missing_since = Some(Instant::now());
            return;
        }

        // Si le service signale déjà une erreur explicite, ne pas relancer de resync en boucle
        // ni doubler le message affiché dans la carte.
        if matches!(
            snap.sync_status,
            Some((dfw_virtual_cables::embedded::StatusTone::Error, _))
        ) {
            self.vc_endpoint_warning = None;
            return;
        }

        let since = *self.vc_endpoint_missing_since.get_or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_secs(8) {
            return;
        }
        let cooldown_ok = self
            .vc_last_auto_resync
            .map(|t| t.elapsed() >= Duration::from_secs(20))
            .unwrap_or(true);
        if self.vc_auto_resync_attempts < 1 && cooldown_ok {
            self.vc_auto_resync_attempts += 1;
            self.vc_last_auto_resync = Some(Instant::now());
            self.vc_endpoint_missing_since = Some(Instant::now());
            let names = missing.join(", ");
            let msg = format!(
                "Câble(s) virtuel(s) absent(s) de Windows Sound : {names} — resynchronisation automatique (1/1)…"
            );
            logger::warn(msg.clone());
            self.vc_endpoint_warning = Some(msg.clone());
            self.set_info(msg);
            self.virtual_cables.resync();
            return;
        }
        if self.vc_auto_resync_attempts >= 1 {
            let names = missing.join(", ");
            let msg = format!(
                "Le câble virtuel « {names} » est configuré mais absent de Windows Sound. Cliquez sur « Resynchroniser » ; si le problème persiste, redémarrez Windows ou réinstallez usbip-win2."
            );
            if self.vc_endpoint_warning.as_deref() != Some(msg.as_str()) {
                logger::warn(msg.clone());
                self.vc_endpoint_warning = Some(msg.clone());
                self.set_error(msg);
            }
        }
    }


    // ------------------------------------------------------------ routage dédié par appli

    pub(super) fn is_dedicated_route_active(&self, exe_name: &str) -> bool {
        let exe = exe_name.trim();
        self.dedicated_routes
            .iter()
            .any(|d| d.exe_name.eq_ignore_ascii_case(exe))
    }

    fn unique_dedicated_cable_name(&self, display_name: &str, exe_name: &str) -> String {
        let mut raw = display_name.trim().to_string();
        if raw.is_empty() {
            raw = exe_name
                .trim_end_matches(".exe")
                .replace(['_', '-'], " ");
        }
        let cleaned: String = raw
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '(' | ')') {
                    c
                } else {
                    ' '
                }
            })
            .collect();
        let mut base = cleaned
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if base.is_empty() {
            base = "Application".to_string();
        }
        base = base.chars().take(DEDICATED_CABLE_NAME_MAX).collect();
        base = base.trim().to_string();

        let snap = self.virtual_cables.snapshot();
        let mut used: Vec<String> = snap
            .cables
            .iter()
            .map(|c| c.name.to_lowercase())
            .collect();
        used.extend(
            self.dedicated_routes
                .iter()
                .map(|d| d.cable_name.to_lowercase()),
        );
        used.extend(
            self.dedicated_pending_removals
                .iter()
                .map(|p| p.cable_name.to_lowercase()),
        );
        if !used.iter().any(|n| n == &base.to_lowercase()) {
            return base;
        }
        for n in 2..1000u32 {
            let suffix = format!(" ({n})");
            let max_base = DEDICATED_CABLE_NAME_MAX.saturating_sub(suffix.len());
            let prefix: String = base.chars().take(max_base).collect();
            let candidate = format!("{}{}", prefix.trim_end(), suffix);
            if !used.iter().any(|u| u == &candidate.to_lowercase()) {
                return candidate;
            }
        }
        format!("{} (appli)", base.chars().take(50).collect::<String>())
    }

    /// Active ou arrête le routage exclusif d'une application vers un câble
    /// virtuel portant son nom. Le reste du PC conserve ses sorties et routes
    /// habituelles, le câble dédié étant exclu de toutes les autres routes.
    pub(super) fn toggle_dedicated_app_route(
        &mut self,
        exe_name: String,
        display_name: String,
    ) {
        let exe = exe_name.trim().to_lowercase();
        if exe.is_empty() {
            return;
        }
        if let Some(idx) = self
            .dedicated_routes
            .iter()
            .position(|d| d.exe_name.eq_ignore_ascii_case(&exe))
        {
            self.stop_dedicated_route_at(idx, true, true, true);
            return;
        }
        let display = if display_name.trim().is_empty() {
            exe.trim_end_matches(".exe").to_string()
        } else {
            display_name.trim().to_string()
        };
        let cable_name = self.unique_dedicated_cable_name(&display, &exe);
        let route_id = format!("app:{exe}");
        let previous_route = self
            .engine
            .routes()
            .into_iter()
            .find(|r| r.id == route_id)
            .map(|r| RouteSettings::from_spec(&r));
        self.dedicated_routes.push(DedicatedRouteState {
            exe_name: exe,
            display_name: display.clone(),
            cable_name: cable_name.clone(),
            serial: None,
            device_id: None,
            route_id,
            previous_route,
            started_at: Instant::now(),
        });
        self.virtual_cables.add_cable(cable_name.clone());
        self.set_info(format!(
            "Routage dédié : création du câble virtuel « {cable_name} » pour « {display} »…"
        ));
        self.save_if_dirty();
    }

    fn stop_dedicated_route_at(
        &mut self,
        idx: usize,
        remove_cable: bool,
        restore_route: bool,
        notify: bool,
    ) {
        if idx >= self.dedicated_routes.len() {
            return;
        }
        let state = self.dedicated_routes.remove(idx);
        if let Some(out_id) = state.device_id.clone() {
            let mut specs = self.engine.routes();
            let mut changed = false;
            for r in &mut specs {
                let before = r.exclude_outputs.len();
                r.exclude_outputs.retain(|x| x != &out_id);
                if r.exclude_outputs.len() != before {
                    changed = true;
                }
            }
            if restore_route {
                if let Some(pos) = specs.iter().position(|r| r.id == state.route_id) {
                    if let Some(prev) = &state.previous_route {
                        let ps = prev.to_spec();
                        if specs[pos] != ps {
                            specs[pos] = ps;
                            changed = true;
                        }
                    } else {
                        specs.remove(pos);
                        changed = true;
                    }
                } else if let Some(prev) = &state.previous_route {
                    specs.push(prev.to_spec());
                    changed = true;
                }
            }
            if changed {
                self.engine.set_routes(specs);
            }
            if self.order.iter().any(|x| x == &out_id) {
                self.engine.stop_output_detached(&out_id);
                self.order.retain(|x| x != &out_id);
            } else if self.engine.has_output(&out_id) {
                self.engine.stop_output_detached(&out_id);
            }
            self.failed.retain(|f| f.id != out_id);
            self.engine.discard_failed_output(&out_id);
            self.auto_retrying.remove(&out_id);
            self.retry_attempts.remove(&out_id);
            if matches!(&self.view, ActiveView::Output(cur) if cur == &out_id) {
                self.view = self
                    .order
                    .first()
                    .cloned()
                    .map(ActiveView::Output)
                    .unwrap_or(ActiveView::Sources);
            }
        }
        if remove_cable {
            let known_serial = state.serial.clone().or_else(|| {
                self.virtual_cables
                    .snapshot()
                    .cables
                    .into_iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&state.cable_name))
                    .map(|c| c.serial)
            });
            if let Some(serial) = known_serial {
                self.virtual_cables.remove_cable(serial);
            } else {
                self.dedicated_pending_removals.push(PendingCableRemoval {
                    cable_name: state.cable_name.clone(),
                    removed_serial: None,
                    since: Instant::now(),
                });
            }
        }
        if notify {
            self.set_info(format!(
                "Routage dédié arrêté : « {} » revient à la normale et son câble est supprimé.",
                state.display_name
            ));
        }
        self.save_if_dirty();
    }

    fn poll_dedicated_routes(&mut self) {
        let cables = self.virtual_cables.snapshot().cables;

        // Supprime les câbles dont la suppression avait été demandée avant que
        // leur création asynchrone n'ait fourni un numéro de série.
        let pending = std::mem::take(&mut self.dedicated_pending_removals);
        let mut keep = Vec::new();
        for mut p in pending {
            if let Some(cable) = cables
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&p.cable_name))
            {
                if p.removed_serial.as_deref() != Some(cable.serial.as_str()) {
                    p.removed_serial = Some(cable.serial.clone());
                    self.virtual_cables.remove_cable(cable.serial.clone());
                }
                keep.push(p);
            } else if p.removed_serial.is_none() && p.since.elapsed() < DEDICATED_CABLE_TIMEOUT
            {
                keep.push(p);
            }
        }
        self.dedicated_pending_removals = keep;

        let mut idx = 0usize;
        while idx < self.dedicated_routes.len() {
            let cable_name = self.dedicated_routes[idx].cable_name.clone();
            let serial = self.dedicated_routes[idx].serial.clone();
            let started = self.dedicated_routes[idx].started_at;
            let found_cable = cables
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&cable_name))
                .cloned();

            match (&serial, &found_cable) {
                (None, Some(c)) => {
                    self.dedicated_routes[idx].serial = Some(c.serial.clone());
                    self.save_if_dirty();
                }
                (Some(_), None) => {
                    let display = self.dedicated_routes[idx].display_name.clone();
                    self.stop_dedicated_route_at(idx, false, true, false);
                    self.set_error(format!(
                        "Le câble virtuel « {cable_name} » a été supprimé : le routage dédié de « {display} » est arrêté."
                    ));
                    continue;
                }
                (None, None) if started.elapsed() >= DEDICATED_CABLE_TIMEOUT => {
                    let display = self.dedicated_routes[idx].display_name.clone();
                    self.stop_dedicated_route_at(idx, false, true, false);
                    self.set_error(format!(
                        "Impossible de créer le câble virtuel « {cable_name} » pour « {display} » : routage dédié annulé."
                    ));
                    continue;
                }
                _ => {}
            }
            if self.dedicated_routes[idx].serial.is_none() {
                idx += 1;
                continue;
            }

            let current = self
                .render
                .iter()
                .find(|d| device_matches_cable_name(d, &cable_name))
                .map(|d| d.id.clone());
            let dev_id = if let Some(cur) = current {
                if self.dedicated_routes[idx].device_id.as_deref() != Some(cur.as_str()) {
                    self.dedicated_routes[idx].device_id = Some(cur.clone());
                    self.save_if_dirty();
                }
                Some(cur)
            } else {
                self.dedicated_routes[idx].device_id.clone()
            };
            let Some(dev_id) = dev_id else {
                idx += 1;
                continue;
            };
            if !self.render.iter().any(|d| d.id == dev_id) {
                idx += 1;
                continue;
            }

            if !self.order.contains(&dev_id) && !self.failed.iter().any(|f| f.id == dev_id) {
                match self.engine.start_output(dev_id.clone()) {
                    Ok(_) => {
                        self.order.push(dev_id.clone());
                        self.auto_retrying.remove(&dev_id);
                        self.retry_attempts.remove(&dev_id);
                    }
                    Err(e) => {
                        if let Some(ctl) = self.engine.take_stopped_output(&dev_id) {
                            self.push_failed(
                                dev_id.clone(),
                                ctl,
                                e,
                                Instant::now() + failed_retry_delay(0),
                            );
                        }
                    }
                }
            }

            if self.order.contains(&dev_id) {
                let route_id = self.dedicated_routes[idx].route_id.clone();
                let exe = self.dedicated_routes[idx].exe_name.clone();
                let display = self.dedicated_routes[idx].display_name.clone();
                let mut specs = self.engine.routes();
                let mut changed = false;
                if let Some(r) = specs.iter_mut().find(|r| r.id == route_id) {
                    let outputs_ok =
                        r.outputs.len() == 1 && r.outputs.first().map(String::as_str) == Some(dev_id.as_str());
                    if !r.enabled
                        || r.route_to_all
                        || !outputs_ok
                        || r.exclude_outputs.iter().any(|x| x == &dev_id)
                    {
                        r.enabled = true;
                        r.route_to_all = false;
                        r.outputs = vec![dev_id.clone()];
                        r.exclude_outputs.retain(|x| x != &dev_id);
                        changed = true;
                    }
                } else {
                    specs.push(RouteSpec {
                        id: route_id.clone(),
                        target: CaptureTarget::App {
                            exe_name: exe,
                            display_name: display,
                        },
                        enabled: true,
                        route_to_all: false,
                        outputs: vec![dev_id.clone()],
                        exclude_outputs: Vec::new(),
                        gain_db: 0.0,
                        mute: false,
                    });
                    changed = true;
                }
                for r in &mut specs {
                    if r.id != route_id && !r.exclude_outputs.iter().any(|x| x == &dev_id) {
                        r.exclude_outputs.push(dev_id.clone());
                        changed = true;
                    }
                }
                if changed {
                    self.engine.set_routes(specs);
                }
            }
            idx += 1;
        }
    }

    pub(super) fn managed_cable_names(&self) -> Vec<String> {
        self.virtual_cables
            .snapshot()
            .cables
            .into_iter()
            .map(|c| c.name)
            .collect()
    }

    pub(super) fn resync_virtual_cables(&mut self) {
        self.vc_auto_resync_attempts = 0;
        self.vc_endpoint_missing_since = Some(Instant::now());
        self.vc_last_auto_resync = Some(Instant::now());
        self.vc_endpoint_warning = None;
        self.virtual_cables.resync();
        self.set_info("Resynchronisation des câbles virtuels en cours…");
    }

    pub(super) fn refresh_virtual_cables(&mut self) {
        self.virtual_cables.refresh_environment();
        self.request_devices(true, false);
        self.set_info("Actualisation des câbles virtuels et périphériques audio…");
    }

    pub(super) fn create_virtual_cable(&mut self, name: String, auto_isolate_on_ready: bool) {
        let normalized = match dfw_virtual_cables::embedded::normalize_cable_name(&name) {
            Ok(n) => n,
            Err(e) => {
                self.set_error(format!("Câble virtuel : {e}"));
                return;
            }
        };
        if auto_isolate_on_ready {
            self.pending_isolate_cable = Some(normalized.clone());
            self.pending_isolate_since = Some(Instant::now());
        }
        self.vc_auto_resync_attempts = 0;
        self.vc_endpoint_missing_since = Some(Instant::now());
        self.vc_endpoint_warning = None;
        self.virtual_cables.add_cable(normalized.clone());
        self.set_info(format!("Création du câble virtuel « {normalized} » demandée…"));
    }

    pub(super) fn delete_virtual_cable(&mut self, serial: &str, cable_name: &str) {
        let matches_active_sink = self
            .isolation
            .active_sink()
            .and_then(|s| self.device_info(&s.device_id))
            .map(|d| device_matches_cable_name(d, cable_name))
            .unwrap_or(false);
        if matches_active_sink {
            let flag = self.master.sink_force_muted_flag();
            self.isolation.restore(&flag);
            self.iso_previous_default = None;
            self.master.refresh();
        }
        if self
            .pending_isolate_cable
            .as_deref()
            .map(|p| p.eq_ignore_ascii_case(cable_name))
            .unwrap_or(false)
        {
            self.pending_isolate_cable = None;
            self.pending_isolate_since = None;
        }
        self.vc_auto_resync_attempts = 0;
        self.vc_endpoint_missing_since = Some(Instant::now());
        self.vc_endpoint_warning = None;
        self.virtual_cables.remove_cable(serial.to_string());
        self.set_info(format!("Suppression du câble virtuel « {cable_name} » demandée…"));
    }

    pub(super) fn isolate_on_device_id(&mut self, device_id: &str, headless: bool) {
        let Some(dev) = self.render.iter().find(|d| d.id == device_id).cloned() else {
            self.set_error("Sortie Windows du câble virtuel introuvable pour l'instant.");
            return;
        };
        if self.order.contains(&dev.id) {
            self.set_error(format!(
                "« {} » est déjà une sortie active DFW ; retirez-la d'abord pour l'utiliser comme puits d'isolation.",
                dev.short_name()
            ));
            return;
        }
        let flag = self.master.sink_force_muted_flag();
        if self.isolation.is_managed() {
            self.isolation.restore(&flag);
            self.iso_previous_default = None;
        }
        let sink = SinkCandidate {
            device_id: dev.id.clone(),
            name: dev.short_name(),
            is_virtual: dev.is_virtual,
        };
        self.activate_isolation_with(&sink, headless);
    }

    fn check_virtual_cable_isolation(&mut self, headless: bool) {
        if let Some(target_name) = self.pending_isolate_cable.clone() {
            if let Some(dev) = self
                .render
                .iter()
                .find(|d| device_matches_cable_name(d, &target_name) && !self.order.contains(&d.id))
                .cloned()
            {
                self.pending_isolate_cable = None;
                self.pending_isolate_since = None;
                let flag = self.master.sink_force_muted_flag();
                if self.isolation.is_managed() {
                    self.isolation.restore(&flag);
                    self.iso_previous_default = None;
                }
                let sink = SinkCandidate {
                    device_id: dev.id.clone(),
                    name: dev.short_name(),
                    is_virtual: true,
                };
                self.activate_best_isolation(Some(&sink), headless);
                return;
            }
            let since = *self.pending_isolate_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= PENDING_ISOLATE_TIMEOUT {
                self.pending_isolate_cable = None;
                self.pending_isolate_since = None;
                logger::warn(format!(
                    "Isolation anti-écho : le câble virtuel « {target_name} » n'est pas apparu dans Windows après {} s.",
                    PENDING_ISOLATE_TIMEOUT.as_secs()
                ));
                self.set_error(format!(
                    "Le câble virtuel « {target_name} » n'a pas été détecté par Windows : isolation annulée. Vérifiez les câbles virtuels puis réessayez."
                ));
            }
        }

        // Auto-upgrade silencieux : si une sortie physique muette isole actuellement
        // alors qu'un câble virtuel DFW vient d'apparaître, bascule proprement dessus.
        if self.auto_isolate {
            let currently_physical = self
                .isolation
                .active_sink()
                .map(|s| !s.is_virtual)
                .unwrap_or(false);
            if currently_physical {
                if let Some(dev) = self
                    .render
                    .iter()
                    .find(|d| {
                        d.is_virtual
                            && !self.order.contains(&d.id)
                            && d.name.to_lowercase().contains("dfw")
                            && render_endpoint_usable(&d.id).is_ok()
                    })
                    .cloned()
                {
                    let flag = self.master.sink_force_muted_flag();
                    self.isolation.restore(&flag);
                    self.iso_previous_default = None;
                    let sink = SinkCandidate {
                        device_id: dev.id.clone(),
                        name: dev.short_name(),
                        is_virtual: true,
                    };
                    self.activate_best_isolation(Some(&sink), headless);
                }
            }
        }
    }

    // ------------------------------------------------------------ événements arrière-plan

    pub(super) fn poll_background_events(&mut self, headless: bool, notify_hidden: bool) {
        let vc_gen = self.virtual_cables.snapshot().device_change_gen;
        if vc_gen != self.last_vc_gen {
            self.last_vc_gen = vc_gen;
            self.request_devices(true, headless);
        }
        // Hotplug Win32 (IMMNotificationClient)
        let mut hotplug_events = Vec::new();
        if let Some(hp) = &self.hotplug {
            while let Some(ev) = hp.try_recv() {
                hotplug_events.push(ev);
            }
        }
        if !hotplug_events.is_empty() {
            self.request_devices(true, headless);
            let now = Instant::now();
            for ev in hotplug_events {
                match ev {
                    HotplugEvent::DeviceStateChanged { id, active: true }
                    | HotplugEvent::DeviceAdded(id) => {
                        if let Some(f) = self.failed.iter_mut().find(|f| f.id == id) {
                            self.retry_attempts.remove(&id);
                            f.next_retry = now + Duration::from_millis(250);
                        }
                    }
                    HotplugEvent::DefaultChanged => {
                        self.master.refresh();
                        self.request_devices(true, headless);
                    }
                    _ => {}
                }
            }
        }

        // Résultats d'énumération rapide des périphériques (Phase 1)
        let mut dev_results = Vec::new();
        while let Ok(r) = self.devices_rx.try_recv() {
            dev_results.push(r);
        }
        let mut devices_ok = false;
        for r in dev_results {
            self.devices_refreshing = false;
            match (r.render, r.capture) {
                (Ok(mut render), Ok(mut capture)) => {
                    let cable_names = self.managed_cable_names();
                    mark_managed_virtual_devices(&mut render, &cable_names);
                    mark_managed_virtual_devices(&mut capture, &cable_names);
                    let cached_caps: HashMap<String, DeviceCapabilities> = render
                        .iter()
                        .filter_map(|d| {
                            self.caps_cache
                                .get(&d.id)
                                .filter(|(fmt, _)| *fmt == d.format)
                                .map(|(_, c)| (d.id.clone(), c.clone()))
                        })
                        .collect();
                    apply_capabilities(&mut render, &cached_caps);
                    self.render = render;
                    if !headless {
                        self.capture = capture;
                    }
                    self.devices_error = None;
                    devices_ok = true;
                }
                (Err(e), _) | (_, Err(e)) => {
                    self.devices_error = Some(e.clone());
                    if !headless {
                        self.set_error(format!("Périphériques audio : {e}"));
                    } else {
                        logger::warn(format!("Périphériques audio : {e}"));
                    }
                }
            }
        }
        if devices_ok {
            if self.pending_restore.is_some() && !self.render.is_empty() {
                self.restore_settings(headless);
            }
            self.ensure_exclusive_safe(headless);
            self.check_virtual_cable_isolation(headless);
            if self.pending_restore.is_none() {
                self.evaluate_device_switcher(headless);
            }
            let now = Instant::now();
            for f in &mut self.failed {
                if self.render.iter().any(|d| d.id == f.id)
                    && self.retry_attempts.get(&f.id).copied().unwrap_or(0) == 0
                    && f.next_retry > now + Duration::from_secs(1)
                {
                    f.next_retry = now + Duration::from_millis(300);
                }
            }
            if self.devices_refresh_queued {
                self.request_devices(false, headless);
            }
        }

        // Résultats sonde capacités matérielles (Phase 2)
        while let Ok(batch) = self.caps_rx.try_recv() {
            let mut to_apply = HashMap::with_capacity(batch.len());
            for (id, (fmt, caps)) in batch {
                to_apply.insert(id.clone(), caps.clone());
                self.caps_cache.insert(id, (fmt, caps));
            }
            apply_capabilities(&mut self.render, &to_apply);
        }

        // Événements du moteur audio
        let mut eng_events = Vec::new();
        while let Ok(ev) = self.engine.events.try_recv() {
            eng_events.push(ev);
        }
        for ev in eng_events {
            match ev {
                EngineEvent::OutputStopped { id, error: Some(e) } => {
                    if let Some(ctl) = self.engine.take_stopped_output(&id) {
                        let was_auto = self.auto_retrying.remove(&id);
                        self.order.retain(|x| x != &id);
                        if was_auto {
                            let attempts = {
                                let entry = self.retry_attempts.entry(id.clone()).or_insert(0);
                                let cur = *entry;
                                *entry = entry.saturating_add(1);
                                cur
                            };
                            let next_retry = Instant::now() + failed_retry_delay(attempts);
                            self.push_failed(id, ctl, e, next_retry);
                        } else {
                            let name = self.output_display_name(&id);
                            self.retry_attempts.insert(id.clone(), 0);
                            let next_retry = Instant::now() + failed_retry_delay(0);
                            self.push_failed(id.clone(), ctl, e.clone(), next_retry);
                            if matches!(&self.view, ActiveView::Output(cur) if cur == &id) {
                                self.view = ActiveView::Failed(id.clone());
                            }
                            self.set_error(format!("{name} : {e}"));
                            if headless || notify_hidden {
                                if let Some(tray) = &self.tray {
                                    tray.notify(
                                        "Sortie interrompue",
                                        &format!("{name} : {e}"),
                                        true,
                                    );
                                }
                            }
                        }
                    }
                }
                EngineEvent::OutputStopped { .. } => {}
                EngineEvent::RouteError { route_id, error } => {
                    self.set_error(format!("Route {route_id} : {error}"));
                    if headless || notify_hidden {
                        if let Some(tray) = &self.tray {
                            tray.notify("Capture interrompue", &error, true);
                        }
                    }
                }
            }
        }

        // Confirme les reconnexions automatiques dès que WASAPI a réellement ouvert le flux.
        let confirmed: Vec<String> = self
            .auto_retrying
            .iter()
            .filter(|id| {
                self.engine
                    .output_control(id)
                    .and_then(|c| c.info())
                    .is_some()
            })
            .cloned()
            .collect();
        for id in confirmed {
            self.auto_retrying.remove(&id);
            self.retry_attempts.remove(&id);
            if matches!(&self.view, ActiveView::Failed(cur) if cur == &id) {
                self.view = ActiveView::Output(id.clone());
            }
            self.maybe_auto_isolate(headless);
            let name = self.output_display_name(&id);
            self.set_info(format!("{name} : sortie réactivée automatiquement."));
            if headless || notify_hidden {
                if let Some(tray) = &self.tray {
                    tray.notify(
                        "DFW Audio Router",
                        &format!("Sortie reconnectée : {name}"),
                        false,
                    );
                }
            }
        }

        self.poll_failed_retries();
        self.poll_dedicated_routes();
        self.check_virtual_cable_endpoints();
        self.sync_tray_state();
    }

    // ------------------------------------------------------------ réglages & profils

    pub(super) fn restore_settings(&mut self, headless: bool) {
        self.recover_isolation_default(headless);
        let Some(saved) = self.pending_restore.take() else {
            return;
        };
        let saved_ids: Vec<String> = saved.outputs.iter().map(|o| o.device_id.clone()).collect();
        self.avoid_exclusive_on_default(&saved_ids, "démarrage");
        let mut unavailable = 0usize;
        for entry in &saved.outputs {
            let id = entry.device_id.clone();
            if self.order.contains(&id) || self.failed.iter().any(|f| f.id == id) {
                continue;
            }
            let ctl = Arc::new(OutputControl::new());
            entry.settings.apply(&ctl);
            match self.engine.start_output_with(id.clone(), ctl) {
                Ok(()) => {
                    self.order.push(id);
                }
                Err(e) => {
                    if let Some(c) = self.engine.take_stopped_output(&id) {
                        self.push_failed(id, c, e, Instant::now() + failed_retry_delay(0));
                    }
                    unavailable += 1;
                }
            }
        }

        let routes: Vec<RouteSpec> = saved.routes.iter().map(RouteSettings::to_spec).collect();
        self.engine.set_routes(routes);

        if let Some(sel) = &saved.selected {
            if self.order.contains(sel) {
                self.view = ActiveView::Output(sel.clone());
            } else if self.failed.iter().any(|f| &f.id == sel) {
                self.view = ActiveView::Failed(sel.clone());
            } else {
                self.view = ActiveView::Sources;
            }
        } else {
            self.view = ActiveView::Sources;
        }

        if unavailable > 0 {
            let plural = if unavailable > 1 { "s" } else { "" };
            self.set_error(format!(
                "{unavailable} sortie{plural} introuvable{plural} au démarrage : reconnexion automatique dès rebranchement."
            ));
        }

        // Si aucune sortie n'était enregistrée dans `settings.json`, charge
        // automatiquement le profil actif ou l'unique profil existant.
        if self.order.is_empty() && self.failed.is_empty() {
            if let Some(name) =
                pick_startup_profile(self.active_profile.as_deref(), &self.profiles)
            {
                self.apply_profile_by_name(&name, headless);
            }
        }

        self.maybe_auto_isolate(headless);
        self.evaluate_device_switcher(headless);
        self.last_saved = Some(self.current_settings());
        if saved.isolation_previous_default != self.iso_previous_default {
            let snap = self.current_settings();
            self.write_settings(&snap);
        }
    }

    pub(super) fn current_settings(&self) -> Settings {
        let mut switch_rules = self.switch_rules.clone();
        let (outputs, routes, active_profile, selected) = if let Some(sw) = &self.active_switch {
            // Mémorise les réglages live de la sortie basculée dans sa règle,
            // sans écraser les sorties habituelles du PC dans settings.json.
            if let Some(ctl) = self.engine.output_control(&sw.device_id) {
                if let Some(rule) = switch_rules.iter_mut().find(|r| r.id == sw.rule_id) {
                    rule.output_settings = Some(OutputSettings::from_control(&ctl));
                }
            }
            let sel = match &sw.snapshot.view {
                ActiveView::Output(id) | ActiveView::Failed(id) => Some(id.clone()),
                ActiveView::Sources => None,
            };
            (
                sw.snapshot.outputs.clone(),
                sw.snapshot.routes.clone(),
                sw.snapshot.active_profile.clone(),
                sel,
            )
        } else {
            let mut outputs = Vec::new();
            for id in &self.order {
                if let Some(ctl) = self.engine.output_control(id) {
                    outputs.push(OutputEntry {
                        device_id: id.clone(),
                        settings: OutputSettings::from_control(&ctl),
                    });
                }
            }
            for f in &self.failed {
                outputs.push(OutputEntry {
                    device_id: f.id.clone(),
                    settings: OutputSettings::from_control(&f.control),
                });
            }
            let routes: Vec<RouteSettings> = self
                .engine
                .routes()
                .iter()
                .map(RouteSettings::from_spec)
                .collect();
            let selected = match &self.view {
                ActiveView::Output(id) | ActiveView::Failed(id) => Some(id.clone()),
                ActiveView::Sources => None,
            };
            (outputs, routes, self.active_profile.clone(), selected)
        };
        Settings {
            latency: self.engine.latency,
            stream_mode: self.engine.stream_mode,
            outputs,
            routes,
            live_target: None,
            live_gain_db: None,
            capture_running: None,
            profiles: self.profiles.clone(),
            active_profile,
            selected,
            master_volume: self.master.volume(),
            master_mute: self.master.is_muted(),
            start_minimized: self.start_minimized,
            auto_isolate: self.auto_isolate,
            global_hotkeys: self.global_hotkeys,
            auto_check_updates: self.auto_check_updates,
            device_switcher_enabled: self.device_switcher_enabled,
            switch_rules,
            window_size: self.window_size,
            window_pos: self.window_pos,
            isolation_previous_default: self.iso_previous_default.clone(),
            dedicated_routes: self
                .dedicated_routes
                .iter()
                .map(DedicatedRouteState::to_settings)
                .collect(),
        }
    }

    // ------------------------------------------------------------ Device Switcher

    fn capture_switch_snapshot(&self) -> SwitchSnapshot {
        let mut outputs = Vec::new();
        for id in &self.order {
            if let Some(ctl) = self.engine.output_control(id) {
                outputs.push(OutputEntry {
                    device_id: id.clone(),
                    settings: OutputSettings::from_control(&ctl),
                });
            }
        }
        for f in &self.failed {
            outputs.push(OutputEntry {
                device_id: f.id.clone(),
                settings: OutputSettings::from_control(&f.control),
            });
        }
        let routes = self
            .engine
            .routes()
            .iter()
            .map(RouteSettings::from_spec)
            .collect();
        SwitchSnapshot {
            outputs,
            routes,
            active_profile: self.active_profile.clone(),
            view: self.view.clone(),
        }
    }

    fn persist_active_switch_settings(&mut self) {
        if let Some(sw) = &self.active_switch {
            if let Some(ctl) = self.engine.output_control(&sw.device_id) {
                if let Some(rule) = self.switch_rules.iter_mut().find(|r| r.id == sw.rule_id) {
                    rule.output_settings = Some(OutputSettings::from_control(&ctl));
                }
            }
        }
    }

    fn restore_from_snapshot(&mut self, snap: SwitchSnapshot, headless: bool) {
        let old_ids = self.order.clone();
        for id in old_ids {
            self.engine.stop_output(&id);
        }
        self.order.clear();
        self.failed.clear();
        self.auto_retrying.clear();
        self.retry_attempts.clear();

        for entry in &snap.outputs {
            let ctl = Arc::new(OutputControl::new());
            entry.settings.apply(&ctl);
            match self.engine.start_output_with(entry.device_id.clone(), ctl) {
                Ok(()) => self.order.push(entry.device_id.clone()),
                Err(e) => {
                    if let Some(c) = self.engine.take_stopped_output(&entry.device_id) {
                        self.push_failed(
                            entry.device_id.clone(),
                            c,
                            e,
                            Instant::now() + failed_retry_delay(0),
                        );
                    }
                }
            }
        }
        let specs: Vec<RouteSpec> = snap.routes.iter().map(RouteSettings::to_spec).collect();
        self.engine.set_routes(specs);
        self.active_profile = snap.active_profile;
        self.view = match snap.view {
            ActiveView::Output(id) if self.order.contains(&id) => ActiveView::Output(id),
            ActiveView::Failed(id) if self.failed.iter().any(|f| f.id == id) => {
                ActiveView::Failed(id)
            }
            _ => self
                .order
                .first()
                .cloned()
                .map(ActiveView::Output)
                .unwrap_or(ActiveView::Sources),
        };
        self.maybe_auto_isolate(headless);
    }

    pub(super) fn evaluate_device_switcher(&mut self, headless: bool) {
        // Retire la suspension dès que le périphérique est réellement déconnecté.
        let rules_ref = &self.switch_rules;
        let render_ref = &self.render;
        self.suppressed_switch_rules.retain(|rid| {
            rules_ref
                .iter()
                .find(|r| &r.id == rid)
                .is_some_and(|r| match_device_for_rule(r, render_ref).is_some())
        });

        let winner = if self.device_switcher_enabled {
            self.switch_rules
                .iter()
                .filter(|r| !self.suppressed_switch_rules.contains(&r.id))
                .find_map(|r| {
                    match_device_for_rule(r, &self.render).map(|d| (r.clone(), d.id.clone(), d.short_name()))
                })
        } else {
            None
        };

        match (self.active_switch.clone(), winner) {
            (Some(cur), Some((rule, dev_id, _)))
                if cur.rule_id == rule.id && cur.device_id == dev_id =>
            {
                // Toujours actif sur la même règle/sortie.
            }
            (Some(cur), None) => {
                self.persist_active_switch_settings();
                self.active_switch = None;
                let dev_name = cur.device_name.clone();
                self.restore_from_snapshot(cur.snapshot, headless);
                self.save_if_dirty();
                let msg = format!("« {dev_name} » déconnecté : sorties précédentes restaurées.");
                self.set_info(msg.clone());
                if headless {
                    if let Some(tray) = &self.tray {
                        tray.notify("DFW Audio Router", &msg, false);
                    }
                }
            }
            (cur_opt, Some((rule, dev_id, dev_name))) => {
                let snapshot = if let Some(cur) = cur_opt {
                    self.persist_active_switch_settings();
                    cur.snapshot
                } else {
                    self.capture_switch_snapshot()
                };

                if let Some(profile_name) = rule.profile.clone() {
                    if self.profiles.iter().any(|p| p.name == profile_name) {
                        self.apply_profile_by_name(&profile_name, headless);
                        self.active_switch = Some(ActiveSwitch {
                            rule_id: rule.id.clone(),
                            device_id: dev_id,
                            device_name: dev_name.clone(),
                            snapshot,
                        });
                        let msg = format!("Bascule auto : profil « {profile_name} » ({dev_name}).");
                        self.set_info(msg.clone());
                        if headless {
                            if let Some(tray) = &self.tray {
                                tray.notify("DFW Audio Router", &msg, false);
                            }
                        }
                        return;
                    }
                }

                // Mode exclusif : uniquement le périphérique détecté.
                if rule.exclusive_only {
                    let existing_ctl = self.engine.output_control(&dev_id);
                    let old_ids = self.order.clone();
                    for id in old_ids {
                        if id != dev_id {
                            self.engine.stop_output(&id);
                        }
                    }
                    self.order.retain(|x| x == &dev_id);
                    self.failed.clear();
                    self.auto_retrying.clear();
                    self.retry_attempts.clear();

                    if let Some(ctl) = existing_ctl {
                        if let Some(os) = &rule.output_settings {
                            os.apply(&ctl);
                        }
                        if !self.order.contains(&dev_id) {
                            self.order.push(dev_id.clone());
                        }
                    } else {
                        let ctl = Arc::new(OutputControl::new());
                        if let Some(os) = &rule.output_settings {
                            os.apply(&ctl);
                        }
                        match self.engine.start_output_with(dev_id.clone(), ctl) {
                            Ok(()) => self.order.push(dev_id.clone()),
                            Err(e) => {
                                if let Some(c) = self.engine.take_stopped_output(&dev_id) {
                                    self.push_failed(
                                        dev_id.clone(),
                                        c,
                                        e.clone(),
                                        Instant::now() + failed_retry_delay(0),
                                    );
                                }
                                self.set_error(format!("Bascule auto ({dev_name}) : {e}"));
                            }
                        }
                    }

                    // Toutes les routes actives suivent ce périphérique.
                    let mut routes = self.engine.routes();
                    for r in &mut routes {
                        r.route_to_all = true;
                        r.outputs.clear();
                    }
                    self.engine.set_routes(routes);
                    if self.order.contains(&dev_id) {
                        self.view = ActiveView::Output(dev_id.clone());
                    }
                } else if !self.order.contains(&dev_id) {
                    let ctl = Arc::new(OutputControl::new());
                    if let Some(os) = &rule.output_settings {
                        os.apply(&ctl);
                    }
                    if self.engine.start_output_with(dev_id.clone(), ctl).is_ok() {
                        self.order.push(dev_id.clone());
                    }
                }

                if rule.auto_isolate {
                    let prev_auto = self.auto_isolate;
                    self.auto_isolate = true;
                    self.maybe_auto_isolate(headless);
                    self.auto_isolate = prev_auto;
                } else {
                    self.maybe_auto_isolate(headless);
                }

                self.active_switch = Some(ActiveSwitch {
                    rule_id: rule.id.clone(),
                    device_id: dev_id,
                    device_name: dev_name.clone(),
                    snapshot,
                });
                let msg = format!("Bascule auto : son uniquement sur « {dev_name} ».");
                self.set_info(msg.clone());
                if headless {
                    if let Some(tray) = &self.tray {
                        tray.notify("DFW Audio Router", &msg, false);
                    }
                }
            }
            (None, None) => {}
        }
    }

    pub(super) fn suspend_active_switch(&mut self, headless: bool) {
        let Some(sw) = self.active_switch.take() else {
            return;
        };
        if let Some(ctl) = self.engine.output_control(&sw.device_id) {
            if let Some(rule) = self.switch_rules.iter_mut().find(|r| r.id == sw.rule_id) {
                rule.output_settings = Some(OutputSettings::from_control(&ctl));
            }
        }
        self.suppressed_switch_rules.insert(sw.rule_id);
        self.restore_from_snapshot(sw.snapshot, headless);
        self.save_if_dirty();
        self.set_info(format!(
            "Bascule « {} » suspendue jusqu'à la prochaine reconnexion.",
            sw.device_name
        ));
    }

    pub(super) fn is_rule_suppressed(&self, rule_id: &str) -> bool {
        self.suppressed_switch_rules.contains(rule_id)
    }

    pub(super) fn add_switch_rule(&mut self, match_text: String, device_id: Option<String>, name: Option<String>) {
        let needle = match_text.trim().to_string();
        if needle.is_empty() && device_id.is_none() {
            return;
        }
        let disp = name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| needle.clone());
        let id = if let Some(ref did) = device_id {
            format!("sw:id:{did}")
        } else {
            format!("sw:{}", needle.to_lowercase())
        };
        if self.switch_rules.iter().any(|r| r.id == id) {
            self.set_info("Cette règle de bascule existe déjà.");
            return;
        }
        let mut rule = SwitchRule {
            id,
            name: disp,
            match_text: needle,
            device_id,
            enabled: true,
            exclusive_only: true,
            profile: None,
            auto_isolate: false,
            output_settings: None,
        };
        rule.sanitize();
        self.switch_rules.push(rule);
        self.evaluate_device_switcher(false);
        self.save_if_dirty();
    }

    pub(super) fn remove_switch_rule(&mut self, rule_id: &str) {
        self.switch_rules.retain(|r| r.id != rule_id);
        self.suppressed_switch_rules.remove(rule_id);
        self.evaluate_device_switcher(false);
        self.save_if_dirty();
    }

    pub(super) fn toggle_switch_rule(&mut self, rule_id: &str) {
        if let Some(r) = self.switch_rules.iter_mut().find(|r| r.id == rule_id) {
            r.enabled = !r.enabled;
        }
        self.suppressed_switch_rules.remove(rule_id);
        self.evaluate_device_switcher(false);
        self.save_if_dirty();
    }

    pub(super) fn move_switch_rule(&mut self, rule_id: &str, delta: isize) {
        let Some(idx) = self.switch_rules.iter().position(|r| r.id == rule_id) else {
            return;
        };
        let next = (idx as isize + delta).clamp(0, (self.switch_rules.len() - 1) as isize) as usize;
        if next != idx {
            self.switch_rules.swap(idx, next);
            self.evaluate_device_switcher(false);
            self.save_if_dirty();
        }
    }

    pub(super) fn cycle_switch_rule_profile(&mut self, rule_id: &str) {
        let names: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        if let Some(r) = self.switch_rules.iter_mut().find(|r| r.id == rule_id) {
            r.profile = match &r.profile {
                None => names.first().cloned(),
                Some(cur) => {
                    let pos = names.iter().position(|n| n == cur);
                    pos.and_then(|i| names.get(i + 1).cloned())
                }
            };
        }
        self.evaluate_device_switcher(false);
        self.save_if_dirty();
    }

    pub(super) fn save_if_dirty(&mut self) {
        if self.pending_restore.is_some() {
            return;
        }
        let snap = self.current_settings();
        if self.last_saved.as_ref() != Some(&snap) {
            self.write_settings(&snap);
        }
    }

    pub(super) fn autosave_settings(&mut self) {
        if self.pending_restore.is_some() {
            return;
        }
        if self.save_dirty_since.is_none()
            && self.last_autosave_check.elapsed() < AUTOSAVE_CHECK_INTERVAL
        {
            return;
        }
        self.last_autosave_check = Instant::now();
        let snap = self.current_settings();
        if self.last_saved.as_ref() == Some(&snap) {
            self.save_dirty_since = None;
            return;
        }
        let since = *self.save_dirty_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= AUTOSAVE_DELAY {
            self.write_settings(&snap);
        }
    }

    fn write_settings(&mut self, snap: &Settings) {
        self.save_dirty_since = None;
        self.last_saved = Some(snap.clone());
        self.settings_writer.enqueue(snap.clone());
    }

    pub(super) fn snapshot_profile(&self, name: String) -> Profile {
        let cur = self.current_settings();
        Profile {
            name,
            latency: cur.latency,
            stream_mode: cur.stream_mode,
            outputs: cur.outputs,
            routes: cur.routes,
        }
    }

    pub(super) fn save_current_as_profile(&mut self, name: String) {
        let trimmed = name.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let prof = self.snapshot_profile(trimmed.clone());
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.name == trimmed) {
            *existing = prof;
        } else {
            self.profiles.push(prof);
        }
        self.active_profile = Some(trimmed.clone());
        self.save_if_dirty();
        self.set_info(format!("Profil « {trimmed} » enregistré."));
    }

    pub(super) fn apply_profile_by_name(&mut self, name: &str, headless: bool) {
        let Some(prof) = self.profiles.iter().find(|p| p.name == name).cloned() else {
            return;
        };
        self.engine.latency = prof.latency;
        self.engine.stream_mode = prof.stream_mode;
        let prof_ids: Vec<String> = prof.outputs.iter().map(|o| o.device_id.clone()).collect();
        self.avoid_exclusive_on_default(&prof_ids, "profil");

        let old_ids = self.order.clone();
        for id in old_ids {
            self.engine.stop_output(&id);
        }
        self.order.clear();
        self.failed.clear();
        self.auto_retrying.clear();
        self.retry_attempts.clear();

        for entry in &prof.outputs {
            let ctl = Arc::new(OutputControl::new());
            entry.settings.apply(&ctl);
            match self.engine.start_output_with(entry.device_id.clone(), ctl) {
                Ok(()) => self.order.push(entry.device_id.clone()),
                Err(e) => {
                    if let Some(c) = self.engine.take_stopped_output(&entry.device_id) {
                        self.push_failed(
                            entry.device_id.clone(),
                            c,
                            e,
                            Instant::now() + failed_retry_delay(0),
                        );
                    }
                }
            }
        }
        let specs: Vec<RouteSpec> = prof.routes.iter().map(RouteSettings::to_spec).collect();
        self.engine.set_routes(specs);
        self.active_profile = Some(prof.name.clone());
        self.maybe_auto_isolate(headless);
        self.save_if_dirty();
        self.set_info(format!("Profil « {} » chargé.", prof.name));
    }

    pub(super) fn delete_profile(&mut self, name: &str) {
        self.profiles.retain(|p| p.name != name);
        if self.active_profile.as_deref() == Some(name) {
            self.active_profile = None;
        }
        self.save_if_dirty();
        self.set_info(format!("Profil « {name} » supprimé."));
    }

    // ------------------------------------------------------------ actions sorties / routes

    pub(super) fn push_failed(
        &mut self,
        id: String,
        control: Arc<OutputControl>,
        error: String,
        next_retry: Instant,
    ) {
        match self.failed.iter_mut().find(|f| f.id == id) {
            Some(f) => {
                f.control = control;
                f.error = error;
                f.next_retry = next_retry;
            }
            None => self.failed.push(FailedOutput {
                id,
                control,
                error,
                next_retry,
            }),
        }
    }

    pub(super) fn remove_failed(&mut self, id: &str) {
        self.engine.discard_failed_output(id);
        self.failed.retain(|f| f.id != id);
        self.auto_retrying.remove(id);
        self.retry_attempts.remove(id);
        if matches!(&self.view, ActiveView::Failed(cur) if cur == id) {
            self.view = ActiveView::Sources;
        }
    }

    fn start_auto_retry(&mut self, id: &str) {
        let Some(idx) = self.failed.iter().position(|f| f.id == id) else {
            return;
        };
        let ctl = self.failed[idx].control.clone();
        match self.engine.start_output_with(id.to_string(), ctl) {
            Ok(()) => {
                self.failed.retain(|f| f.id != id);
                if !self.order.contains(&id.to_string()) {
                    self.order.push(id.to_string());
                }
                self.auto_retrying.insert(id.to_string());
            }
            Err(e) => {
                let attempts = {
                    let entry = self.retry_attempts.entry(id.to_string()).or_insert(0);
                    let cur = *entry;
                    *entry = entry.saturating_add(1);
                    cur
                };
                if let Some(f) = self.failed.iter_mut().find(|f| f.id == id) {
                    f.error = e;
                    f.next_retry = Instant::now() + failed_retry_delay(attempts);
                }
            }
        }
    }

    fn poll_failed_retries(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .failed
            .iter()
            .filter(|f| now >= f.next_retry && self.render.iter().any(|d| d.id == f.id))
            .map(|f| f.id.clone())
            .collect();
        for id in due {
            self.start_auto_retry(&id);
        }
    }

    pub(super) fn next_failed_retry_wait(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut best: Option<Duration> = None;
        for f in &self.failed {
            if self.render.iter().any(|d| d.id == f.id) {
                let rem = f.next_retry.saturating_duration_since(now);
                best = Some(match best {
                    Some(cur) => cur.min(rem),
                    None => rem,
                });
            }
        }
        if best.is_none() && !self.auto_retrying.is_empty() {
            best = Some(Duration::from_millis(200));
        }
        best
    }

    pub(super) fn retry_failed(&mut self, id: &str, headless: bool) {
        let Some(idx) = self.failed.iter().position(|f| f.id == id) else {
            return;
        };
        self.retry_attempts.remove(id);
        self.auto_retrying.remove(id);
        let ctl = self.failed[idx].control.clone();
        match self.engine.start_output_with(id.to_string(), ctl) {
            Ok(()) => {
                self.failed.retain(|f| f.id != id);
                if !self.order.contains(&id.to_string()) {
                    self.order.push(id.to_string());
                }
                if matches!(&self.view, ActiveView::Failed(cur) if cur == id) {
                    self.view = ActiveView::Output(id.to_string());
                }
                self.maybe_auto_isolate(headless);
                self.set_info(format!("{} : sortie réactivée.", self.output_display_name(id)));
            }
            Err(e) => {
                if let Some(f) = self.failed.iter_mut().find(|f| f.id == id) {
                    f.error = e.clone();
                    f.next_retry = Instant::now() + failed_retry_delay(0);
                }
                self.set_error(format!("{} : {}", self.output_display_name(id), e));
            }
        }
    }

    pub(super) fn add_app_route(&mut self, exe_name: String, display_name: String) {
        let exe = exe_name.trim().to_lowercase();
        if exe.is_empty() {
            return;
        }
        let target = CaptureTarget::App {
            exe_name: exe,
            display_name,
        };
        let id = target.route_id();
        if self.engine.routes().iter().any(|r| r.id == id) {
            self.set_info("Cette application possède déjà une route.");
            return;
        }
        let spec = RouteSpec {
            id,
            target,
            enabled: true,
            route_to_all: false,
            outputs: self.order.iter().take(1).cloned().collect(),
            exclude_outputs: Vec::new(),
            gain_db: 0.0,
            mute: false,
        };
        self.engine.upsert_route(spec);
        self.request_apps();
    }

    pub(super) fn add_endpoint_route(&mut self, target: CaptureTarget) {
        let id = target.route_id();
        if self.engine.routes().iter().any(|r| r.id == id) {
            self.set_info("Cette source possède déjà une route.");
            return;
        }
        let spec = RouteSpec {
            id,
            target,
            enabled: true,
            route_to_all: true,
            outputs: Vec::new(),
            exclude_outputs: Vec::new(),
            gain_db: 0.0,
            mute: false,
        };
        self.engine.upsert_route(spec);
    }

    /// Exécute un cycle de maintenance arrière-plan (0 fenêtre) et renvoie le
    /// délai maximal avant le prochain réveil utile (jusqu'à 60 s, ~0 % CPU).
    pub(super) fn step_headless_background(&mut self) -> Duration {
        self.poll_background_events(true, true);

        let now = Instant::now();
        let mut timeout = Duration::from_secs(60);

        if self.engine.has_individual_app_routes() {
            self.drain_apps();
            if !self.apps_refreshing {
                let elapsed = self.apps_last_poll.elapsed();
                if elapsed >= HEADLESS_APPS_POLL_INTERVAL {
                    self.request_apps();
                } else {
                    timeout = timeout.min(HEADLESS_APPS_POLL_INTERVAL - elapsed);
                }
            }
        }

        if self.pending_restore.is_some() && !self.devices_refreshing {
            if now >= self.boot_retry_at {
                self.boot_retry_at = now + HEADLESS_BOOT_RETRY_INTERVAL;
                self.request_devices(false, true);
            } else {
                timeout = timeout.min(self.boot_retry_at - now);
            }
        }

        if let Some(wait) = self.next_failed_retry_wait() {
            timeout = timeout.min(wait);
        }

        self.autosave_settings();
        if let Some(since) = self.save_dirty_since {
            let rem = AUTOSAVE_DELAY.saturating_sub(since.elapsed());
            timeout = timeout.min(rem);
        }

        timeout
    }

    pub(super) fn shutdown(&mut self) {
        if !self.shutdown_done {
            self.save_if_dirty();
            self.shutdown_done = true;
        }
        let flag = self.master.sink_force_muted_flag();
        self.isolation.restore(&flag);
        self.iso_previous_default = None;
        // Persiste immédiatement la sortie par défaut restaurée dans les
        // réglages, pour que l'état enregistré corresponde à Windows.
        self.save_if_dirty();
        self.settings_writer.flush_and_stop();
        self.virtual_cables.shutdown();
        self.hotplug = None;
        self.engine.shutdown();
        self.tray = None;
    }
}

pub(super) enum HeadlessExit {
    Quit,
    OpenUi,
}

/// Boucle principale purement Win32 (zéro fenêtre, zéro UI, zéro canvas) tant que
/// l'application reste en arrière-plan dans la zone de notification.
pub(super) fn run_headless_loop(core: &mut AppCore) -> HeadlessExit {
    let (wake_tx, wake_rx) = bounded::<()>(1);
    core.wake.set(Arc::new(move || {
        let _ = wake_tx.try_send(());
    }));
    // Libère la liste des entrées tant qu'aucune fenêtre n'est affichée.
    core.capture.clear();
    core.capture.shrink_to_fit();
    trim_process_working_set();

    loop {
        let mut actions = Vec::new();
        if let Some(tray) = &core.tray {
            while let Some(a) = tray.try_recv() {
                actions.push(a);
            }
        }
        for action in actions {
            match action {
                TrayAction::Show => {
                    return HeadlessExit::OpenUi;
                }
                TrayAction::ToggleMasterMute => {
                    core.master.toggle_mute();
                }
                TrayAction::ToggleIsolation => {
                    core.toggle_isolation(true);
                }
                TrayAction::SuspendSwitch => {
                    core.suspend_active_switch(true);
                }
                TrayAction::SelectProfile(name) => {
                    core.apply_profile_by_name(&name, true);
                }
                TrayAction::Quit => {
                    core.shutdown();
                    return HeadlessExit::Quit;
                }
            }
        }

        let timeout = core.step_headless_background();

        match wake_rx.recv_timeout(timeout) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                core.shutdown();
                return HeadlessExit::Quit;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn wake_signal_swaps_callback_dynamically() {
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let signal = WakeSignal::new();
        let cb = signal.as_callback();

        let f1 = first.clone();
        signal.set(Arc::new(move || {
            f1.fetch_add(1, Ordering::Relaxed);
        }));
        cb();
        assert_eq!(first.load(Ordering::Relaxed), 1);
        assert_eq!(second.load(Ordering::Relaxed), 0);

        let s2 = second.clone();
        signal.set(Arc::new(move || {
            s2.fetch_add(1, Ordering::Relaxed);
        }));
        cb();
        assert_eq!(first.load(Ordering::Relaxed), 1);
        assert_eq!(second.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn failed_retry_backoff_is_bounded_and_monotonic() {
        let d0 = failed_retry_delay(0);
        let d1 = failed_retry_delay(1);
        let d2 = failed_retry_delay(2);
        let d3 = failed_retry_delay(3);
        let d8 = failed_retry_delay(8);
        let d99 = failed_retry_delay(99);
        assert!(d0 <= d1 && d1 <= d2 && d2 <= d3 && d3 <= d8 && d8 == d99);
        assert_eq!(d0, Duration::from_secs(1));
        assert_eq!(d99, Duration::from_secs(10));
    }

    #[test]
    fn device_switcher_prefers_bluetooth_stereo_over_hands_free() {
        let mk = |id: &str, name: &str, role: Option<&str>, adapter: Option<&str>, is_virtual: bool| {
            DeviceInfo {
                id: id.into(),
                name: name.into(),
                display_name: name.into(),
                role_name: role.map(str::to_string),
                adapter_name: adapter.map(str::to_string),
                is_default: false,
                is_virtual,
                format: None,
                max_format: None,
                supported_rates: Vec::new(),
                supported_bits: Vec::new(),
            }
        };
        let render = vec![
            mk(
                "hfp",
                "Casque pour téléphone (Nothing Ear Hands-Free AG Audio)",
                Some("Casque pour téléphone"),
                Some("Nothing Ear Hands-Free AG Audio"),
                false,
            ),
            mk(
                "a2dp",
                "Casque (Nothing Ear Stereo)",
                Some("Casque"),
                Some("Nothing Ear Stereo"),
                false,
            ),
            mk(
                "virt",
                "Nothing Virtual Cable",
                None,
                Some("Nothing Virtual Cable"),
                true,
            ),
        ];
        let rule = SwitchRule {
            id: "sw:nothing".into(),
            name: "Nothing".into(),
            match_text: "Nothing".into(),
            enabled: true,
            ..SwitchRule::default()
        };
        assert_eq!(
            match_device_for_rule(&rule, &render).map(|d| d.id.as_str()),
            Some("a2dp")
        );
        let mut disabled = rule;
        disabled.enabled = false;
        assert!(match_device_for_rule(&disabled, &render).is_none());
    }
}
