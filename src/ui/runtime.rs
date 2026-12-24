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
use crate::audio::output::OutputControl;
use crate::audio::sessions::{enumerate_audio_apps, AudioAppInfo};
use crate::audio::system_volume::MasterVolume;
use crate::autostart;
use crate::engine::{Engine, EngineEvent, RouteSpec};
use crate::logger;
use crate::settings::{
    pick_startup_profile, OutputEntry, OutputSettings, Profile, RouteSettings, Settings,
};
use crate::tray::{Tray, TrayAction, TrayState};
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use dfw_virtual_cables::embedded::EmbeddedController;

pub(super) const AUTOSAVE_DELAY: Duration = Duration::from_millis(700);
pub(super) const APPS_POLL_INTERVAL: Duration = Duration::from_millis(1800);
const HEADLESS_APPS_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const HEADLESS_BOOT_RETRY_INTERVAL: Duration = Duration::from_millis(1000);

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
    pub(super) window_size: Option<[f32; 2]>,
    pub(super) window_pos: Option<[f32; 2]>,

    pub(super) pending_restore: Option<Settings>,
    /// Sortie par défaut Windows à restaurer si l'isolation était encore active
    /// au démarrage (arrêt brutal précédent).
    pub(super) iso_previous_default: Option<String>,
    last_saved: Option<Settings>,
    save_dirty_since: Option<Instant>,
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
        let mut window_size = None;
        let mut window_pos = None;
        let mut iso_previous_default = None;
        let mut view = ActiveView::Sources;

        if let Some(s) = saved {
            engine.latency = s.latency;
            engine.stream_mode = s.stream_mode;
            profiles = s.profiles.clone();
            active_profile = s.active_profile.clone();
            cfg_start_min = s.start_minimized;
            auto_isolate = s.auto_isolate;
            global_hotkeys = s.global_hotkeys;
            window_size = s.window_size;
            window_pos = s.window_pos;
            iso_previous_default = s.isolation_previous_default.clone();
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
            window_size,
            window_pos,
            pending_restore,
            iso_previous_default,
            last_saved: None,
            save_dirty_since: None,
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
            self.isolation.status(&self.render, &self.order),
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
        };
        if next != self.last_tray_state {
            self.last_tray_state = next.clone();
            if let Some(tray) = &self.tray {
                tray.update_state(next);
            }
        }
    }

    // ------------------------------------------------------------ isolation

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

    pub(super) fn managed_cable_names(&self) -> Vec<String> {
        self.virtual_cables
            .snapshot()
            .cables
            .into_iter()
            .map(|c| c.name)
            .collect()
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
        }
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
        }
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
            self.check_virtual_cable_isolation(headless);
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
        self.sync_tray_state();
    }

    // ------------------------------------------------------------ réglages & profils

    pub(super) fn restore_settings(&mut self, headless: bool) {
        self.recover_isolation_default(headless);
        let Some(saved) = self.pending_restore.take() else {
            return;
        };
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
        self.last_saved = Some(self.current_settings());
        if saved.isolation_previous_default != self.iso_previous_default {
            let snap = self.current_settings();
            self.write_settings(&snap);
        }
    }

    pub(super) fn current_settings(&self) -> Settings {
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
        Settings {
            latency: self.engine.latency,
            stream_mode: self.engine.stream_mode,
            outputs,
            routes,
            live_target: None,
            live_gain_db: None,
            capture_running: None,
            profiles: self.profiles.clone(),
            active_profile: self.active_profile.clone(),
            selected,
            master_volume: self.master.volume(),
            master_mute: self.master.is_muted(),
            start_minimized: self.start_minimized,
            auto_isolate: self.auto_isolate,
            global_hotkeys: self.global_hotkeys,
            window_size: self.window_size,
            window_pos: self.window_pos,
            isolation_previous_default: self.iso_previous_default.clone(),
        }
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
        if let Err(e) = snap.save() {
            self.set_error(format!("Sauvegarde des réglages : {e}"));
        }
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
            gain_db: 0.0,
            mute: false,
        };
        self.engine.upsert_route(spec);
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
        self.virtual_cables.shutdown();
        self.hotplug = None;
        self.engine.shutdown();
        self.tray = None;
    }
}

pub(super) enum HeadlessExit {
    Quit,
    OpenUi(Box<AppCore>),
}

/// Boucle principale purement Win32 (zéro fenêtre, zéro OpenGL) tant que
/// l'application reste en arrière-plan après un lancement `--minimized`.
pub(super) fn run_headless(saved: Option<Settings>) -> HeadlessExit {
    let (wake_tx, wake_rx) = bounded::<()>(1);
    let wake = WakeSignal::new();
    wake.set(Arc::new(move || {
        let _ = wake_tx.try_send(());
    }));

    let mut core = AppCore::new(saved, wake, 0, true);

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
                    return HeadlessExit::OpenUi(Box::new(core));
                }
                TrayAction::ToggleMasterMute => {
                    core.master.toggle_mute();
                }
                TrayAction::ToggleIsolation => {
                    core.toggle_isolation(true);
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

        core.poll_background_events(true, true);

        let now = Instant::now();
        let mut timeout = Duration::from_secs(60);

        if core.engine.has_individual_app_routes() {
            core.drain_apps();
            if !core.apps_refreshing {
                let elapsed = core.apps_last_poll.elapsed();
                if elapsed >= HEADLESS_APPS_POLL_INTERVAL {
                    core.request_apps();
                } else {
                    timeout = timeout.min(HEADLESS_APPS_POLL_INTERVAL - elapsed);
                }
            }
        }

        if core.pending_restore.is_some() && !core.devices_refreshing {
            if now >= core.boot_retry_at {
                core.boot_retry_at = now + HEADLESS_BOOT_RETRY_INTERVAL;
                core.request_devices(false, true);
            } else {
                timeout = timeout.min(core.boot_retry_at - now);
            }
        }

        if let Some(wait) = core.next_failed_retry_wait() {
            timeout = timeout.min(wait);
        }

        core.autosave_settings();
        if let Some(since) = core.save_dirty_since {
            let rem = AUTOSAVE_DELAY.saturating_sub(since.elapsed());
            timeout = timeout.min(rem);
        }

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
}
