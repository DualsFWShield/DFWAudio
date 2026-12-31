//! Moteur live multi-routes : orchestre les threads de sortie et les workers
//! de capture (« Tout le PC », applications individuelles, entrées virtuelles /
//! micros, loopbacks). Chaque sortie reçoit uniquement les flux des routes qui
//! lui sont assignées.

use crate::audio::capture::{
    run_app_capture, run_endpoint_capture, run_system_capture, CaptureInfo, CaptureTarget,
};
use crate::audio::output::{
    output_thread_main, LatencyMode, OutputControl, SourceTap, StreamMode, TapList,
};
use crate::audio::sessions::{
    enumerate_audio_apps, find_root_pids_for_exe, is_ancestor_or_self, process_parent_map,
    AudioAppInfo,
};
use crate::hub::Hub;
use crate::logger;
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

#[derive(Clone, Debug)]
pub enum EngineEvent {
    OutputStopped { id: String, error: Option<String> },
    RouteError { route_id: String, error: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct RouteSpec {
    pub id: String,
    pub target: CaptureTarget,
    pub enabled: bool,
    /// `true` : suit automatiquement toutes les sorties actives.
    pub route_to_all: bool,
    /// Utilisé uniquement lorsque `route_to_all == false`.
    pub outputs: Vec<String>,
    /// Sorties toujours exclues de cette route, même en mode `route_to_all`.
    /// Sert à garder un câble virtuel dédié exclusif à son application.
    pub exclude_outputs: Vec<String>,
    pub gain_db: f32,
    pub mute: bool,
}

impl RouteSpec {
    pub fn system_default() -> Self {
        Self {
            id: "system".to_string(),
            target: CaptureTarget::System,
            enabled: true,
            route_to_all: true,
            outputs: Vec::new(),
            exclude_outputs: Vec::new(),
            gain_db: 0.0,
            mute: false,
        }
    }

    pub fn routes_to(&self, output_id: &str) -> bool {
        self.enabled
            && !self.exclude_outputs.iter().any(|o| o == output_id)
            && (self.route_to_all || self.outputs.iter().any(|o| o == output_id))
    }

    pub fn label(&self, app_active_overrides: bool) -> String {
        match &self.target {
            CaptureTarget::System => {
                if app_active_overrides {
                    "Autres applications (hors applis routées)".to_string()
                } else {
                    "Tout le PC (sortie par défaut)".to_string()
                }
            }
            CaptureTarget::App { display_name, .. } => display_name.clone(),
            CaptureTarget::Input { .. } => "Entrée live".to_string(),
            CaptureTarget::Loopback { .. } => "Loopback".to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RouteStatus {
    pub active_workers: usize,
    pub detail: String,
    pub is_waiting: bool,
}

struct OutputHandle {
    control: Arc<OutputControl>,
    taps: TapList,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

struct CaptureWorker {
    tap_id: String,
    hub: Arc<Hub>,
    stop: Arc<AtomicBool>,
    info: Arc<Mutex<Option<CaptureInfo>>>,
    join: Option<JoinHandle<()>>,
}

impl CaptureWorker {
    fn is_finished(&self) -> bool {
        self.join
            .as_ref()
            .map(|j| j.is_finished())
            .unwrap_or(true)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        *self.info.lock() = None;
    }
}

struct RouteState {
    spec: RouteSpec,
    gain_db: Arc<AtomicU32>,
    mute: Arc<AtomicBool>,
    workers: HashMap<String, CaptureWorker>,
}

pub struct Engine {
    event_tx: Sender<EngineEvent>,
    pub events: Receiver<EngineEvent>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    outputs: HashMap<String, OutputHandle>,
    failed_controls: HashMap<String, Arc<OutputControl>>,
    routes: Vec<RouteState>,
    pub latency: LatencyMode,
    pub stream_mode: StreamMode,
    /// Gain master linéaire perceptif 0..1 appliqué à toutes les sorties.
    pub master_gain: Arc<AtomicU32>,
    /// Dernier snapshot des applications audio actives.
    pub cached_apps: Vec<AudioAppInfo>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        let (event_tx, events) = unbounded();
        Self {
            event_tx,
            events,
            wake: None,
            outputs: HashMap::new(),
            failed_controls: HashMap::new(),
            routes: Vec::new(),
            latency: LatencyMode::Low,
            stream_mode: StreamMode::Shared,
            master_gain: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            cached_apps: Vec::new(),
        }
    }

    /// Callback appelé après chaque événement envoyé sur `events` pour réveiller l'UI.
    pub fn set_wake_callback(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.wake = Some(wake);
    }

    // ------------------------------------------------------------------ Sorties

    pub fn start_output(&mut self, device_id: String) -> Result<Arc<OutputControl>, String> {
        if let Some(h) = self.outputs.get(&device_id) {
            return Ok(h.control.clone());
        }
        let control = Arc::new(OutputControl::new());
        self.failed_controls.remove(&device_id);
        if let Err(e) = self.start_output_with_control(device_id.clone(), control.clone()) {
            self.failed_controls.insert(device_id, control);
            return Err(e);
        }
        self.rebuild_tap_lists();
        Ok(control)
    }

    pub fn discard_failed_output(&mut self, device_id: &str) {
        self.failed_controls.remove(device_id);
    }

    fn start_output_with_control(
        &mut self,
        device_id: String,
        control: Arc<OutputControl>,
    ) -> Result<(), String> {
        control.clear_info();
        let taps: TapList = Arc::new(RwLock::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let events = self.event_tx.clone();
        let mode = self.stream_mode;
        let latency = self.latency;
        let id_for_thread = device_id.clone();
        let ctl_for_thread = control.clone();
        let taps_for_thread = taps.clone();
        let stop_for_thread = stop.clone();
        let master_for_thread = self.master_gain.clone();
        let wake_for_thread = self.wake.clone();
        let join = thread::Builder::new()
            .name(format!("dfw-out-{}", self.outputs.len()))
            .spawn(move || {
                output_thread_main(
                    id_for_thread,
                    ctl_for_thread,
                    taps_for_thread,
                    mode,
                    latency,
                    stop_for_thread,
                    events,
                    master_for_thread,
                    wake_for_thread,
                );
            })
            .map_err(|e| format!("impossible de lancer le thread de sortie : {e}"))?;
        self.outputs.insert(
            device_id,
            OutputHandle {
                control,
                taps,
                stop,
                join: Some(join),
            },
        );
        Ok(())
    }

    pub fn active_output_ids(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    pub fn output_control(&self, device_id: &str) -> Option<Arc<OutputControl>> {
        self.outputs.get(device_id).map(|h| h.control.clone())
    }

    pub fn has_output(&self, id: &str) -> bool {
        self.outputs.contains_key(id)
    }

    pub fn stop_output(&mut self, device_id: &str) {
        if let Some(mut handle) = self.outputs.remove(device_id) {
            handle.stop.store(true, Ordering::Release);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            handle.control.clear_info();
        }
        self.rebuild_tap_lists();
    }

    /// Retire immédiatement la sortie et laisse un thread détaché joindre le
    /// thread WASAPI afin de ne jamais figer le thread UI au clic sur `×`.
    pub fn stop_output_detached(&mut self, device_id: &str) {
        if let Some(mut handle) = self.outputs.remove(device_id) {
            handle.stop.store(true, Ordering::Release);
            handle.control.clear_info();
            if let Some(join) = handle.join.take() {
                let _ = thread::Builder::new()
                    .name("dfw-out-join".into())
                    .spawn(move || {
                        let _ = join.join();
                    });
            }
        }
        self.rebuild_tap_lists();
    }

    pub fn start_output_with(
        &mut self,
        device_id: String,
        control: Arc<OutputControl>,
    ) -> Result<(), String> {
        self.stop_output(&device_id);
        self.failed_controls.remove(&device_id);
        if let Err(e) = self.start_output_with_control(device_id.clone(), control.clone()) {
            self.failed_controls.insert(device_id, control);
            return Err(e);
        }
        self.rebuild_tap_lists();
        Ok(())
    }

    pub fn take_stopped_output(&mut self, device_id: &str) -> Option<Arc<OutputControl>> {
        if let Some(control) = self.failed_controls.remove(device_id) {
            return Some(control);
        }
        match self.outputs.get(device_id) {
            Some(handle) if handle.join.as_ref().map(|j| j.is_finished()).unwrap_or(true) => {}
            _ => return None,
        }
        if let Some(mut handle) = self.outputs.remove(device_id) {
            handle.stop.store(true, Ordering::Release);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            handle.control.clear_info();
            return Some(handle.control);
        }
        None
    }

    pub fn set_latency_mode(&mut self, mode: LatencyMode) -> Result<(), String> {
        if mode == self.latency {
            return Ok(());
        }
        self.latency = mode;
        self.restart_outputs()?;
        // Redémarre aussi les workers endpoint dont le tampon dépend de la latence.
        self.restart_endpoint_workers();
        Ok(())
    }

    pub fn set_stream_mode(&mut self, mode: StreamMode) -> Result<(), String> {
        if mode == self.stream_mode {
            return Ok(());
        }
        self.stream_mode = mode;
        self.restart_outputs()
    }

    fn restart_outputs(&mut self) -> Result<(), String> {
        let ids: Vec<String> = self.outputs.keys().cloned().collect();
        let mut kept: Vec<(String, Arc<OutputControl>)> = Vec::with_capacity(ids.len());
        let mut removed: Vec<OutputHandle> = Vec::with_capacity(ids.len());
        // Signale d'abord l'arrêt à toutes les sorties pour qu'elles s'arrêtent en parallèle.
        for id in &ids {
            if let Some(handle) = self.outputs.remove(id) {
                handle.stop.store(true, Ordering::Release);
                kept.push((id.clone(), handle.control.clone()));
                removed.push(handle);
            }
        }
        for mut handle in removed {
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            handle.control.clear_info();
        }
        let mut first_err: Option<String> = None;
        for (id, control) in kept {
            if let Err(e) = self.start_output_with(id.clone(), control) {
                if first_err.is_none() {
                    first_err = Some(e.clone());
                }
                let _ = self.event_tx.send(EngineEvent::OutputStopped {
                    id,
                    error: Some(e),
                });
            }
        }
        self.rebuild_tap_lists();
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn restart_endpoint_workers(&mut self) {
        for r in &mut self.routes {
            if matches!(
                r.spec.target,
                CaptureTarget::Input { .. } | CaptureTarget::Loopback { .. }
            ) {
                for (_, mut w) in r.workers.drain() {
                    w.shutdown();
                }
            }
        }
        self.reconcile_routes(None);
    }

    // ------------------------------------------------------------------ Routes live

    pub fn routes(&self) -> Vec<RouteSpec> {
        self.routes.iter().map(|r| r.spec.clone()).collect()
    }

    pub fn has_individual_app_routes(&self) -> bool {
        self.routes
            .iter()
            .any(|r| r.spec.enabled && r.spec.target.is_app())
    }

    pub fn set_routes(&mut self, specs: Vec<RouteSpec>) {
        // Retire les routes qui n'existent plus.
        let keep_ids: HashSet<String> = specs.iter().map(|s| s.id.clone()).collect();
        self.routes.retain_mut(|r| {
            if keep_ids.contains(&r.spec.id) {
                true
            } else {
                for (_, mut w) in r.workers.drain() {
                    w.shutdown();
                }
                false
            }
        });

        // Met à jour ou ajoute les routes en conservant l'ordre.
        let mut new_routes: Vec<RouteState> = Vec::with_capacity(specs.len());
        for spec in specs {
            if let Some(pos) = self.routes.iter().position(|r| r.spec.id == spec.id) {
                let mut existing = self.routes.remove(pos);
                let gain = spec.gain_db.clamp(-24.0, 24.0);
                existing.gain_db.store(gain.to_bits(), Ordering::Relaxed);
                existing.mute.store(spec.mute, Ordering::Relaxed);
                let target_changed = existing.spec.target != spec.target;
                let disabled = !spec.enabled;
                if target_changed || disabled {
                    for (_, mut w) in existing.workers.drain() {
                        w.shutdown();
                    }
                }
                existing.spec = RouteSpec {
                    gain_db: gain,
                    ..spec
                };
                new_routes.push(existing);
            } else {
                let gain = spec.gain_db.clamp(-24.0, 24.0);
                new_routes.push(RouteState {
                    gain_db: Arc::new(AtomicU32::new(gain.to_bits())),
                    mute: Arc::new(AtomicBool::new(spec.mute)),
                    spec: RouteSpec {
                        gain_db: gain,
                        ..spec
                    },
                    workers: HashMap::new(),
                });
            }
        }
        self.routes = new_routes;
        self.reconcile_routes(None);
    }

    pub fn upsert_route(&mut self, spec: RouteSpec) {
        let gain = spec.gain_db.clamp(-24.0, 24.0);
        if let Some(existing) = self.routes.iter_mut().find(|r| r.spec.id == spec.id) {
            existing.gain_db.store(gain.to_bits(), Ordering::Relaxed);
            existing.mute.store(spec.mute, Ordering::Relaxed);
            if !spec.enabled || existing.spec.target != spec.target {
                for (_, mut w) in existing.workers.drain() {
                    w.shutdown();
                }
            }
            existing.spec = RouteSpec {
                gain_db: gain,
                ..spec
            };
        } else {
            self.routes.push(RouteState {
                gain_db: Arc::new(AtomicU32::new(gain.to_bits())),
                mute: Arc::new(AtomicBool::new(spec.mute)),
                spec: RouteSpec {
                    gain_db: gain,
                    ..spec
                },
                workers: HashMap::new(),
            });
        }
        self.reconcile_routes(None);
    }

    pub fn remove_route(&mut self, route_id: &str) {
        if let Some(pos) = self.routes.iter().position(|r| r.spec.id == route_id) {
            let mut removed = self.routes.remove(pos);
            for (_, mut w) in removed.workers.drain() {
                w.shutdown();
            }
            self.reconcile_routes(None);
        }
    }

    pub fn set_route_enabled(&mut self, route_id: &str, enabled: bool) {
        if let Some(r) = self.routes.iter_mut().find(|r| r.spec.id == route_id) {
            r.spec.enabled = enabled;
            if !enabled {
                for (_, mut w) in r.workers.drain() {
                    w.shutdown();
                }
            }
            self.reconcile_routes(None);
        }
    }

    pub fn set_route_gain_db(&mut self, route_id: &str, gain_db: f32) {
        let g = if gain_db.is_finite() {
            gain_db.clamp(-24.0, 24.0)
        } else {
            0.0
        };
        if let Some(r) = self.routes.iter_mut().find(|r| r.spec.id == route_id) {
            r.spec.gain_db = g;
            r.gain_db.store(g.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn set_route_mute(&mut self, route_id: &str, mute: bool) {
        if let Some(r) = self.routes.iter_mut().find(|r| r.spec.id == route_id) {
            r.spec.mute = mute;
            r.mute.store(mute, Ordering::Relaxed);
        }
    }

    pub fn toggle_route_output(&mut self, route_id: &str, output_id: &str, all_output_ids: &[String]) {
        let Some(r) = self.routes.iter_mut().find(|r| r.spec.id == route_id) else {
            return;
        };
        if r.spec.route_to_all {
            // Quitte le mode automatique « toutes les sorties » en gardant toutes
            // les sorties sauf celle qu'on vient de décocher.
            r.spec.route_to_all = false;
            r.spec.outputs = all_output_ids
                .iter()
                .filter(|id| id.as_str() != output_id)
                .cloned()
                .collect();
        } else if let Some(pos) = r.spec.outputs.iter().position(|id| id == output_id) {
            r.spec.outputs.remove(pos);
        } else {
            r.spec.outputs.push(output_id.to_string());
        }
        self.rebuild_tap_lists();
    }

    pub fn set_route_all_outputs(&mut self, route_id: &str, route_to_all: bool) {
        if let Some(r) = self.routes.iter_mut().find(|r| r.spec.id == route_id) {
            r.spec.route_to_all = route_to_all;
            self.rebuild_tap_lists();
        }
    }

    pub fn route_status(&self, route_id: &str) -> RouteStatus {
        let Some(r) = self.routes.iter().find(|r| r.spec.id == route_id) else {
            return RouteStatus {
                active_workers: 0,
                detail: "inactive".into(),
                is_waiting: false,
            };
        };
        if !r.spec.enabled {
            return RouteStatus {
                active_workers: 0,
                detail: "En pause".into(),
                is_waiting: false,
            };
        }
        let alive: Vec<Option<CaptureInfo>> = r
            .workers
            .values()
            .filter(|w| !w.is_finished())
            .map(|w| w.info.lock().clone())
            .collect();
        if alive.is_empty() {
            let detail = match &r.spec.target {
                CaptureTarget::App { .. } => "En attente de lancement…".to_string(),
                CaptureTarget::System => "En attente de sessions audio…".to_string(),
                _ => "Démarrage…".to_string(),
            };
            return RouteStatus {
                active_workers: 0,
                detail,
                is_waiting: true,
            };
        }
        let detail = if alive.len() == 1 {
            match &alive[0] {
                Some(info) if info.is_system => {
                    format!("Tout le PC via {} · {}", info.device_name, info.format_label)
                }
                Some(info) => format!("Active · {} · {}", info.device_name, info.format_label),
                None => "Connexion…".to_string(),
            }
        } else {
            format!("{} flux actifs", alive.len())
        };
        RouteStatus {
            active_workers: alive.len(),
            detail,
            is_waiting: false,
        }
    }

    /// Réconcilie les workers de capture avec les routes configurées et les
    /// applications audio en cours.
    ///
    /// Quand au moins une route `App` individuelle est active, la route `System`
    /// capture individuellement les PIDs racines de toutes les *autres* applis
    /// audio actives afin qu'aucune application ne soit jamais diffusée deux fois.
    pub fn reconcile_routes(&mut self, apps_snapshot: Option<Vec<AudioAppInfo>>) {
        let excluded_exes: HashSet<String> = self
            .routes
            .iter()
            .filter(|r| r.spec.enabled)
            .filter_map(|r| match &r.spec.target {
                CaptureTarget::App { exe_name, .. } => Some(exe_name.to_lowercase()),
                _ => None,
            })
            .collect();

        let need_apps = !excluded_exes.is_empty() || apps_snapshot.is_some();
        let apps = if let Some(list) = apps_snapshot {
            self.cached_apps = list.clone();
            list
        } else if need_apps {
            let list = enumerate_audio_apps();
            self.cached_apps = list.clone();
            list
        } else {
            self.cached_apps.clone()
        };

        let latency = self.latency;
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        // PIDs racines des applis déjà routées individuellement : tout arbre
        // de processus qui les contient (lanceur parent ou enfant) doit être
        // retiré de la capture « Autres applications » pour éviter tout doublon.
        let mut excluded_root_pids: HashSet<u32> = HashSet::new();
        for exe in &excluded_exes {
            for app in &apps {
                if app.exe_name.eq_ignore_ascii_case(exe) {
                    excluded_root_pids.extend(app.root_pids.iter().copied());
                }
            }
            excluded_root_pids.extend(find_root_pids_for_exe(exe));
        }
        let parents = if excluded_exes.is_empty() {
            HashMap::new()
        } else {
            process_parent_map()
        };

        for r in &mut self.routes {
            // Nettoie d'abord les workers terminés.
            let dead: Vec<String> = r
                .workers
                .iter()
                .filter(|(_, w)| w.is_finished())
                .map(|(k, _)| k.clone())
                .collect();
            for k in dead {
                if let Some(mut w) = r.workers.remove(&k) {
                    w.shutdown();
                }
            }

            if !r.spec.enabled {
                for (_, mut w) in r.workers.drain() {
                    w.shutdown();
                }
                continue;
            }

            match r.spec.target.clone() {
                CaptureTarget::System => {
                    if excluded_exes.is_empty() {
                        // Mode global : 1 seul worker `exclude DFW PID`.
                        let want_key = "system:all".to_string();
                        r.workers.retain(|k, w| {
                            if k == &want_key {
                                true
                            } else {
                                w.shutdown();
                                false
                            }
                        });
                        if !r.workers.contains_key(&want_key) {
                            let worker = spawn_system_worker(
                                want_key.clone(),
                                r.spec.id.clone(),
                                latency,
                                event_tx.clone(),
                                wake.clone(),
                            );
                            if let Some(w) = worker {
                                r.workers.insert(want_key, w);
                            }
                        }
                    } else {
                        // Mode sélectif : 1 worker par arbre de processus des
                        // *autres* applis actives. Un arbre qui chevauche une
                        // appli déjà routée (parent lanceur ou enfant) est
                        // entièrement ignoré, et deux applis d'une même famille
                        // (ex. spotifast.exe → soloist.exe) ne sont capturées
                        // qu'une seule fois via leur racine commune.
                        let want = select_other_app_roots(
                            &apps,
                            &excluded_exes,
                            &excluded_root_pids,
                            &parents,
                        );
                        r.workers.retain(|k, w| {
                            if want.contains_key(k) {
                                true
                            } else {
                                w.shutdown();
                                false
                            }
                        });
                        for (key, (pid, label)) in want {
                            if !r.workers.contains_key(&key) {
                                if let Some(w) = spawn_app_worker(
                                    key.clone(),
                                    r.spec.id.clone(),
                                    pid,
                                    label,
                                    event_tx.clone(),
                                    wake.clone(),
                                ) {
                                    r.workers.insert(key, w);
                                }
                            }
                        }
                    }
                }
                CaptureTarget::App {
                    exe_name,
                    display_name,
                } => {
                    let mut pids: HashSet<u32> = HashSet::new();
                    if let Some(app) = apps
                        .iter()
                        .find(|a| a.exe_name.eq_ignore_ascii_case(&exe_name))
                    {
                        for &p in &app.root_pids {
                            pids.insert(p);
                        }
                    }
                    if pids.is_empty() {
                        for p in find_root_pids_for_exe(&exe_name) {
                            pids.insert(p);
                        }
                    }
                    let want_keys: HashMap<String, u32> = pids
                        .into_iter()
                        .map(|pid| (format!("app:{}:pid:{pid}", exe_name.to_lowercase()), pid))
                        .collect();
                    r.workers.retain(|k, w| {
                        if want_keys.contains_key(k) {
                            true
                        } else {
                            w.shutdown();
                            false
                        }
                    });
                    for (key, pid) in want_keys {
                        if !r.workers.contains_key(&key) {
                            if let Some(w) = spawn_app_worker(
                                key.clone(),
                                r.spec.id.clone(),
                                pid,
                                display_name.clone(),
                                event_tx.clone(),
                                wake.clone(),
                            ) {
                                r.workers.insert(key, w);
                            }
                        }
                    }
                }
                CaptureTarget::Input { device_id } => {
                    let key = format!("input:{device_id}");
                    if !r.workers.contains_key(&key) {
                        if let Some(w) = spawn_endpoint_worker(
                            key.clone(),
                            r.spec.id.clone(),
                            device_id,
                            false,
                            latency,
                            event_tx.clone(),
                            wake.clone(),
                        ) {
                            r.workers.insert(key, w);
                        }
                    }
                }
                CaptureTarget::Loopback { device_id } => {
                    let key = format!("loopback:{device_id}");
                    if !r.workers.contains_key(&key) {
                        if let Some(w) = spawn_endpoint_worker(
                            key.clone(),
                            r.spec.id.clone(),
                            device_id,
                            true,
                            latency,
                            event_tx.clone(),
                            wake.clone(),
                        ) {
                            r.workers.insert(key, w);
                        }
                    }
                }
            }
        }

        self.rebuild_tap_lists();
    }

    fn rebuild_tap_lists(&self) {
        for (out_id, out_handle) in &self.outputs {
            let mut taps = Vec::new();
            for r in &self.routes {
                if !r.spec.routes_to(out_id) {
                    continue;
                }
                for w in r.workers.values() {
                    taps.push(SourceTap {
                        tap_id: w.tap_id.clone(),
                        hub: w.hub.clone(),
                        gain_db: r.gain_db.clone(),
                        mute: r.mute.clone(),
                    });
                }
            }
            *out_handle.taps.write() = taps;
        }
    }

    /// Arrêt propre de tous les threads (sorties + captures).
    pub fn shutdown(&mut self) {
        let ids: Vec<String> = self.outputs.keys().cloned().collect();
        for id in ids {
            self.stop_output(&id);
        }
        self.failed_controls.clear();
        for r in &mut self.routes {
            for (_, mut w) in r.workers.drain() {
                w.shutdown();
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Sélectionne les PID racines à capturer pour la route « Autres applications ».
/// Ignore les arbres qui chevauchent une application déjà routée individuellement
/// et ne garde qu'un seul worker par famille de processus (racine la plus haute).
fn select_other_app_roots(
    apps: &[AudioAppInfo],
    excluded_exes: &HashSet<String>,
    excluded_root_pids: &HashSet<u32>,
    parents: &HashMap<u32, u32>,
) -> HashMap<String, (u32, String)> {
    let mut candidates: HashMap<u32, String> = HashMap::new();
    for app in apps {
        if excluded_exes.contains(&app.exe_name.to_lowercase()) || !app.active {
            continue;
        }
        for &pid in &app.root_pids {
            let overlaps_excluded = excluded_root_pids.iter().any(|&ex| {
                is_ancestor_or_self(ex, pid, parents) || is_ancestor_or_self(pid, ex, parents)
            });
            if overlaps_excluded {
                continue;
            }
            candidates
                .entry(pid)
                .or_insert_with(|| app.display_name.clone());
        }
    }
    let mut want: HashMap<String, (u32, String)> = HashMap::new();
    for (&pid, label) in &candidates {
        let covered_by_ancestor = candidates
            .keys()
            .any(|&other| other != pid && is_ancestor_or_self(other, pid, parents));
        if covered_by_ancestor {
            continue;
        }
        want.insert(format!("system:pid:{pid}"), (pid, label.clone()));
    }
    want
}

fn spawn_system_worker(
    tap_id: String,
    route_id: String,
    latency: LatencyMode,
    events: Sender<EngineEvent>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Option<CaptureWorker> {
    let hub = Arc::new(Hub::new());
    let stop = Arc::new(AtomicBool::new(false));
    let info = Arc::new(Mutex::new(None));
    let hub_t = hub.clone();
    let stop_t = stop.clone();
    let info_t = info.clone();
    let join = thread::Builder::new()
        .name("dfw-cap-sys".into())
        .spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_system_capture(latency, &hub_t, &stop_t, &info_t)
            }));
            *info_t.lock() = None;
            if stop_t.load(Ordering::Acquire) {
                return;
            }
            let err = match res {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(_) => Some("le thread de capture système a planté".into()),
            };
            if let Some(e) = err {
                logger::error(format!("Capture système : {e}"));
                let _ = events.send(EngineEvent::RouteError { route_id, error: e });
                if let Some(cb) = wake {
                    cb();
                }
            }
        })
        .ok()?;
    Some(CaptureWorker {
        tap_id,
        hub,
        stop,
        info,
        join: Some(join),
    })
}

fn spawn_app_worker(
    tap_id: String,
    route_id: String,
    pid: u32,
    label: String,
    events: Sender<EngineEvent>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Option<CaptureWorker> {
    let hub = Arc::new(Hub::new());
    let stop = Arc::new(AtomicBool::new(false));
    let info = Arc::new(Mutex::new(None));
    let hub_t = hub.clone();
    let stop_t = stop.clone();
    let info_t = info.clone();
    let join = thread::Builder::new()
        .name(format!("dfw-cap-{pid}"))
        .spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_app_capture(pid, label, &hub_t, &stop_t, &info_t)
            }));
            *info_t.lock() = None;
            if stop_t.load(Ordering::Acquire) {
                return;
            }
            let err = match res {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(_) => Some("le thread de capture d'application a planté".into()),
            };
            if let Some(e) = err {
                logger::warn(format!("Capture appli ({route_id}) : {e}"));
                let _ = events.send(EngineEvent::RouteError { route_id, error: e });
                if let Some(cb) = wake {
                    cb();
                }
            }
        })
        .ok()?;
    Some(CaptureWorker {
        tap_id,
        hub,
        stop,
        info,
        join: Some(join),
    })
}

fn spawn_endpoint_worker(
    tap_id: String,
    route_id: String,
    device_id: String,
    is_loopback: bool,
    latency: LatencyMode,
    events: Sender<EngineEvent>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Option<CaptureWorker> {
    let hub = Arc::new(Hub::new());
    let stop = Arc::new(AtomicBool::new(false));
    let info = Arc::new(Mutex::new(None));
    let hub_t = hub.clone();
    let stop_t = stop.clone();
    let info_t = info.clone();
    let join = thread::Builder::new()
        .name("dfw-cap-ep".into())
        .spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_endpoint_capture(&device_id, is_loopback, latency, &hub_t, &stop_t, &info_t)
            }));
            *info_t.lock() = None;
            if stop_t.load(Ordering::Acquire) {
                return;
            }
            let err = match res {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(_) => Some("le thread de capture de périphérique a planté".into()),
            };
            if let Some(e) = err {
                logger::error(format!("Capture périphérique ({route_id}) : {e}"));
                let _ = events.send(EngineEvent::RouteError { route_id, error: e });
                if let Some(cb) = wake {
                    cb();
                }
            }
        })
        .ok()?;
    Some(CaptureWorker {
        tap_id,
        hub,
        stop,
        info,
        join: Some(join),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(exe: &str, root: u32, active: bool) -> AudioAppInfo {
        AudioAppInfo {
            exe_name: exe.to_string(),
            display_name: exe.trim_end_matches(".exe").to_string(),
            root_pids: vec![root],
            active,
            peak: 0.0,
        }
    }

    fn tree(parents: &[(u32, u32)]) -> HashMap<u32, u32> {
        parents.iter().copied().collect()
    }

    #[test]
    fn routed_child_excludes_parent_launcher_from_other_apps() {
        // spotifast.exe (31712) lance soloist.exe (25788) : le routage de
        // Soloist ne doit pas laisser le worker « Autres applications » sur
        // le lanceur parent, dont l'arbre inclut Soloist.
        let apps = vec![
            app("spotifast.exe", 31712, true),
            app("soloist.exe", 25788, true),
            app("brave.exe", 4242, true),
        ];
        let parents = tree(&[(25788, 31712), (31712, 9080), (4242, 9080)]);
        let excluded_exes: HashSet<String> = ["soloist.exe".to_string()].into_iter().collect();
        let excluded_pids: HashSet<u32> = [25788].into_iter().collect();
        let want = select_other_app_roots(&apps, &excluded_exes, &excluded_pids, &parents);
        assert!(!want.contains_key("system:pid:31712"));
        assert!(!want.contains_key("system:pid:25788"));
        assert!(want.contains_key("system:pid:4242"));
    }

    #[test]
    fn routed_parent_excludes_child_from_other_apps() {
        let apps = vec![
            app("spotifast.exe", 31712, true),
            app("soloist.exe", 25788, true),
        ];
        let parents = tree(&[(25788, 31712), (31712, 9080)]);
        let excluded_exes: HashSet<String> = ["spotifast.exe".to_string()].into_iter().collect();
        let excluded_pids: HashSet<u32> = [31712].into_iter().collect();
        let want = select_other_app_roots(&apps, &excluded_exes, &excluded_pids, &parents);
        assert!(want.is_empty());
    }

    #[test]
    fn app_family_is_captured_once_via_its_top_process() {
        let apps = vec![
            app("spotifast.exe", 31712, true),
            app("soloist.exe", 25788, true),
            app("other.exe", 5000, true),
        ];
        let parents = tree(&[(25788, 31712), (31712, 9080), (5000, 9080)]);
        let want = select_other_app_roots(
            &apps,
            &HashSet::new(),
            &HashSet::new(),
            &parents,
        );
        assert!(want.contains_key("system:pid:31712"));
        assert!(!want.contains_key("system:pid:25788"));
        assert!(want.contains_key("system:pid:5000"));
    }
}
