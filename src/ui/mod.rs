//! Interface graphique native (egui / eframe) — routage live multi-sorties
//! et par application individuelle, isolation anti-écho, profils, EQ 5 bandes,
//! crossover 20 Hz–20 kHz (12/24 dB/oct), courbe de volume perceptive.

mod theme;
mod widgets;

use crate::audio::capture::CaptureTarget;
use crate::audio::devices::{enumerate_devices, DeviceInfo, Flow};
use crate::audio::hotplug::{HotplugEvent, HotplugWatcher};
use crate::audio::isolation::{IsolationManager, IsolationStatus, SinkCandidate};
use crate::audio::output::{LatencyMode, OutputControl, StreamMode, TestSignal, MAX_GAIN};
use crate::audio::sessions::{enumerate_audio_apps, pretty_exe_name, AudioAppInfo};
use crate::audio::system_volume::MasterVolume;
use crate::autostart;
use crate::engine::{Engine, EngineEvent, RouteSpec};
use crate::filter::{
    EqPreset, FilterSlope, EQ_BANDS, EQ_MAX_HZ, EQ_MIN_HZ, HPF_MAX_HZ, HPF_MIN_HZ, LPF_MAX_HZ,
    LPF_MIN_HZ,
};
use crate::logger;
use crate::settings::{
    pick_startup_profile, OutputEntry, OutputSettings, Profile, RouteSettings, Settings,
};
use crate::tray::{Tray, TrayAction, TrayState};
use crate::updater::{self, UpdateStatus};
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Label,
    Layout, Margin, RichText, ScrollArea, Sense, Stroke, StrokeKind, Ui,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use theme::*;
use widgets::*;

const AUTOSAVE_DELAY: Duration = Duration::from_millis(700);
const APPS_POLL_INTERVAL: Duration = Duration::from_millis(1800);

struct DevicesResult {
    render: Result<Vec<DeviceInfo>, String>,
    capture: Result<Vec<DeviceInfo>, String>,
}

struct FailedOutput {
    id: String,
    control: Arc<OutputControl>,
    error: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Error,
}

struct Toast {
    text: String,
    kind: ToastKind,
    at: Instant,
}

#[derive(Clone, PartialEq, Eq)]
enum ActiveView {
    Sources,
    Output(String),
    Failed(String),
}

enum UpdateCheckState {
    Idle,
    Checking,
    Done(Result<UpdateStatus, String>),
}

pub struct App {
    engine: Engine,
    render: Vec<DeviceInfo>,
    capture: Vec<DeviceInfo>,
    devices_tx: Sender<DevicesResult>,
    devices_rx: Receiver<DevicesResult>,
    devices_refreshing: bool,
    devices_refresh_queued: bool,
    devices_error: Option<String>,

    apps_tx: Sender<Vec<AudioAppInfo>>,
    apps_rx: Receiver<Vec<AudioAppInfo>>,
    apps_refreshing: bool,
    apps_last_poll: Instant,

    hotplug: Option<HotplugWatcher>,
    isolation: IsolationManager,

    order: Vec<String>,
    view: ActiveView,
    failed: Vec<FailedOutput>,
    smooth_peaks: HashMap<String, f32>,
    manual_exe_input: String,
    alias_edits: HashMap<String, String>,

    profiles: Vec<Profile>,
    active_profile: Option<String>,
    new_profile_name: String,

    show_diagnostics: bool,
    update_state: UpdateCheckState,
    update_rx: Option<Receiver<Result<UpdateStatus, String>>>,

    toast: Option<Toast>,
    autostart: bool,
    start_minimized: bool,
    auto_isolate: bool,
    global_hotkeys: bool,
    window_size: Option<[f32; 2]>,
    window_pos: Option<[f32; 2]>,
    initial_minimize: bool,
    initial_minimize_done: bool,

    pending_restore: Option<Settings>,
    last_saved: Option<Settings>,
    save_dirty_since: Option<Instant>,

    master: MasterVolume,
    tray: Option<Tray>,
    hidden: bool,
    quit_requested: bool,
    shutdown_done: bool,
    main_hwnd: isize,
    last_tray_state: TrayState,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, start_minimized: bool) -> Self {
        theme::apply(&cc.egui_ctx);
        let (devices_tx, devices_rx) = unbounded();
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
        let mut view = ActiveView::Sources;

        match Settings::load() {
            Ok(Some(s)) => {
                engine.latency = s.latency;
                engine.stream_mode = s.stream_mode;
                profiles = s.profiles.clone();
                active_profile = s.active_profile.clone();
                cfg_start_min = s.start_minimized;
                auto_isolate = s.auto_isolate;
                global_hotkeys = s.global_hotkeys;
                window_size = s.window_size;
                window_pos = s.window_pos;
                if let Some(sel) = &s.selected {
                    view = ActiveView::Output(sel.clone());
                }
                pending_restore = Some(s);
            }
            Ok(None) => {
                engine.set_routes(vec![RouteSpec::system_default()]);
            }
            Err(e) => {
                logger::error(format!("Chargement des réglages : {e}"));
                engine.set_routes(vec![RouteSpec::system_default()]);
            }
        }

        autostart::sync_if_enabled(cfg_start_min);

        let master_gain = engine.master_gain.clone();
        let master = MasterVolume::start(master_gain);
        if let Some(saved) = &pending_restore {
            master.set_volume(saved.master_volume);
            master.set_mute(saved.master_mute);
        }

        let main_hwnd = crate::tray::find_main_window();
        let tray = Some(Tray::start(cc.egui_ctx.clone(), main_hwnd, global_hotkeys));
        let hotplug = Some(HotplugWatcher::start(cc.egui_ctx.clone()));

        let mut app = Self {
            engine,
            render: Vec::new(),
            capture: Vec::new(),
            devices_tx,
            devices_rx,
            devices_refreshing: false,
            devices_refresh_queued: false,
            devices_error: None,
            apps_tx,
            apps_rx,
            apps_refreshing: false,
            apps_last_poll: Instant::now() - APPS_POLL_INTERVAL,
            hotplug,
            isolation: IsolationManager::new(),
            order: Vec::new(),
            view,
            failed: Vec::new(),
            smooth_peaks: HashMap::new(),
            manual_exe_input: String::new(),
            alias_edits: HashMap::new(),
            profiles,
            active_profile,
            new_profile_name: String::new(),
            show_diagnostics: false,
            update_state: UpdateCheckState::Idle,
            update_rx: None,
            toast: None,
            autostart: autostart::is_enabled(),
            start_minimized: cfg_start_min,
            auto_isolate,
            global_hotkeys,
            window_size,
            window_pos,
            initial_minimize: start_minimized,
            initial_minimize_done: false,
            pending_restore,
            last_saved: None,
            save_dirty_since: None,
            master,
            tray,
            hidden: false,
            quit_requested: false,
            shutdown_done: false,
            main_hwnd,
            last_tray_state: TrayState::default(),
        };
        app.request_devices(true);
        app.request_apps();
        app
    }

    // ------------------------------------------------------------ utilitaires

    fn set_info(&mut self, text: impl Into<String>) {
        let s = text.into();
        logger::info(&s);
        self.toast = Some(Toast {
            text: s,
            kind: ToastKind::Info,
            at: Instant::now(),
        });
    }

    fn set_error(&mut self, text: impl Into<String>) {
        let s = text.into();
        logger::error(&s);
        self.toast = Some(Toast {
            text: s,
            kind: ToastKind::Error,
            at: Instant::now(),
        });
    }

    fn device_full_name(&self, id: &str) -> String {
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

    fn device_info(&self, id: &str) -> Option<&DeviceInfo> {
        self.render
            .iter()
            .chain(self.capture.iter())
            .find(|d| d.id == id)
    }

    fn device_name(&self, id: &str) -> String {
        self.device_info(id)
            .map(|d| d.short_name())
            .unwrap_or_else(|| self.device_full_name(id))
    }

    fn output_display_name(&self, id: &str) -> String {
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

    fn request_devices(&mut self, force: bool) {
        if self.devices_refreshing {
            if force {
                self.devices_refresh_queued = true;
            }
            return;
        }
        self.devices_refreshing = true;
        self.devices_refresh_queued = false;
        let tx = self.devices_tx.clone();
        thread::spawn(move || {
            let render = enumerate_devices(Flow::Render);
            let capture = enumerate_devices(Flow::Capture);
            let _ = tx.send(DevicesResult { render, capture });
        });
    }

    fn request_apps(&mut self) {
        if self.apps_refreshing {
            return;
        }
        self.apps_refreshing = true;
        self.apps_last_poll = Instant::now();
        let tx = self.apps_tx.clone();
        thread::spawn(move || {
            let apps = enumerate_audio_apps();
            let _ = tx.send(apps);
        });
    }

    fn sync_tray_state(&mut self) {
        let next = TrayState {
            master_volume: self.master.volume(),
            master_muted: self.master.is_muted(),
            output_count: self.order.len(),
            isolated: matches!(
                self.isolation.status(&self.render, &self.order),
                IsolationStatus::AlreadyIsolated { .. }
            ),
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

    fn activate_isolation_with(&mut self, sink: &SinkCandidate) {
        let flag = self.master.sink_force_muted_flag();
        match self.isolation.activate(sink, &flag) {
            Ok(()) => {
                self.master.refresh();
                self.request_devices(true);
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

    fn toggle_isolation(&mut self) {
        let flag = self.master.sink_force_muted_flag();
        if self.isolation.is_managed() {
            self.isolation.restore(&flag);
            self.master.refresh();
            self.request_devices(true);
            self.set_info("Sortie par défaut Windows restaurée.");
            return;
        }
        match self.isolation.status(&self.render, &self.order) {
            IsolationStatus::DoublePlaybackRisk {
                suggested_sink: Some(sink),
                ..
            } => self.activate_isolation_with(&sink),
            IsolationStatus::DoublePlaybackRisk {
                suggested_sink: None, ..
            } => self.set_error(
                "Aucune sortie disponible pour isoler : laissez au moins une sortie secondaire ou virtuelle (ex. VB-Cable) hors de « Sorties actives ».",
            ),
            IsolationStatus::AlreadyIsolated { sink_name, .. } => {
                self.set_info(format!("Déjà isolé via « {sink_name} »."));
            }
            IsolationStatus::NoDefaultDevice => {
                self.set_error("Aucune sortie par défaut Windows détectée.");
            }
        }
    }

    // ------------------------------------------------------------ fenêtre & arrière-plan

    fn handle_window_state(&mut self, ctx: &egui::Context) {
        if self.main_hwnd == 0 {
            self.main_hwnd = crate::tray::find_main_window();
        }
        if self.initial_minimize && !self.initial_minimize_done && self.main_hwnd != 0 {
            self.initial_minimize_done = true;
            self.hidden = true;
            crate::tray::minimize_window(self.main_hwnd);
        }

        // Sauvegarde en mémoire de la géométrie (arrondie au pixel) quand visible.
        if !self.hidden {
            ctx.input(|i| {
                if let Some(r) = i.viewport().inner_rect {
                    if r.width() >= 640.0 && r.height() >= 420.0 {
                        self.window_size = Some([r.width().round(), r.height().round()]);
                    }
                }
                if let Some(r) = i.viewport().outer_rect {
                    if r.min.x > -3000.0 && r.min.y > -3000.0 {
                        self.window_pos = Some([r.min.x.round(), r.min.y.round()]);
                    }
                }
            });
        }

        let mut actions = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(a) = tray.try_recv() {
                actions.push(a);
            }
        }
        for action in actions {
            match action {
                TrayAction::Show => {
                    self.hidden = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayAction::ToggleMasterMute => {
                    self.master.toggle_mute();
                }
                TrayAction::ToggleIsolation => {
                    self.toggle_isolation();
                }
                TrayAction::SelectProfile(name) => {
                    self.apply_profile_by_name(&name);
                }
                TrayAction::Quit => {
                    self.quit_requested = true;
                }
            }
        }

        if self.quit_requested {
            if !self.shutdown_done {
                self.shutdown_done = true;
                self.save_if_dirty();
                let flag = self.master.sink_force_muted_flag();
                self.isolation.restore(&flag);
                self.hotplug = None;
                self.engine.shutdown();
                self.tray = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }

        let minimized = ctx.input(|i| i.viewport().minimized);
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if self.hidden && minimized == Some(false) {
            self.hidden = false;
        } else if !self.hidden && minimized == Some(true) && !close_requested {
            self.hidden = true;
            crate::tray::hide_from_taskbar(self.main_hwnd);
            self.save_if_dirty();
        }
        if close_requested && !self.hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hidden = true;
            crate::tray::minimize_window(self.main_hwnd);
            self.save_if_dirty();
        }
    }

    /// Événements traités même fenêtre réduite (sans polling à 40 ms → 0 % CPU au repos).
    fn poll_background_events(&mut self) {
        // Hotplug Win32 (IMMNotificationClient)
        let mut hotplug_events = Vec::new();
        if let Some(hp) = &self.hotplug {
            while let Some(ev) = hp.try_recv() {
                hotplug_events.push(ev);
            }
        }
        if !hotplug_events.is_empty() {
            self.request_devices(true);
            for ev in hotplug_events {
                match ev {
                    HotplugEvent::DeviceStateChanged { id, active: true }
                    | HotplugEvent::DeviceAdded(id) => {
                        if self.failed.iter().any(|f| f.id == id) {
                            let name = self.output_display_name(&id);
                            self.retry_failed(&id);
                            if self.hidden && self.order.contains(&id) {
                                if let Some(tray) = &self.tray {
                                    tray.notify(
                                        "DFW Audio Router",
                                        &format!("Sortie reconnectée : {name}"),
                                        false,
                                    );
                                }
                            }
                        }
                    }
                    HotplugEvent::DefaultChanged => {
                        self.master.refresh();
                    }
                    _ => {}
                }
            }
        }

        // Résultats d'énumération des périphériques
        let mut dev_results = Vec::new();
        while let Ok(r) = self.devices_rx.try_recv() {
            dev_results.push(r);
        }
        let mut devices_ok = false;
        for r in dev_results {
            self.devices_refreshing = false;
            match (r.render, r.capture) {
                (Ok(render), Ok(capture)) => {
                    self.render = render;
                    self.capture = capture;
                    self.devices_error = None;
                    devices_ok = true;
                }
                (Err(e), _) | (_, Err(e)) => {
                    self.devices_error = Some(e.clone());
                    self.set_error(format!("Périphériques audio : {e}"));
                }
            }
        }
        if devices_ok {
            self.restore_settings();
            if self.devices_refresh_queued {
                self.request_devices(false);
            }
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
                        let name = self.output_display_name(&id);
                        self.order.retain(|x| x != &id);
                        self.push_failed(id.clone(), ctl, e.clone());
                        if matches!(&self.view, ActiveView::Output(cur) if cur == &id) {
                            self.view = ActiveView::Failed(id.clone());
                        }
                        self.set_error(format!("{name} : {e}"));
                        if self.hidden {
                            if let Some(tray) = &self.tray {
                                tray.notify("Sortie interrompue", &format!("{name} : {e}"), true);
                            }
                        }
                    }
                }
                EngineEvent::OutputStopped { .. } => {}
                EngineEvent::RouteError { route_id, error } => {
                    self.set_error(format!("Route {route_id} : {error}"));
                    if self.hidden {
                        if let Some(tray) = &self.tray {
                            tray.notify("Capture interrompue", &error, true);
                        }
                    }
                }
            }
        }

        self.sync_tray_state();
    }

    fn poll_foreground_events(&mut self) {
        // Snapshot des applications audio actives
        while let Ok(apps) = self.apps_rx.try_recv() {
            self.apps_refreshing = false;
            self.engine.reconcile_routes(Some(apps));
        }
        if !self.apps_refreshing && self.apps_last_poll.elapsed() >= APPS_POLL_INTERVAL {
            self.request_apps();
        }

        // Résultat vérification mise à jour
        if let Some(rx) = &self.update_rx {
            if let Ok(res) = rx.try_recv() {
                self.update_state = UpdateCheckState::Done(res);
                self.update_rx = None;
            }
        }
    }

    // ------------------------------------------------------------ réglages & profils

    fn restore_settings(&mut self) {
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
                    self.order.push(id.clone());
                    self.smooth_peaks.remove(&id);
                }
                Err(e) => {
                    if let Some(c) = self.engine.take_stopped_output(&id) {
                        self.push_failed(id.clone(), c, e);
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
                self.apply_profile_by_name(&name);
            }
        }

        if self.auto_isolate {
            if let IsolationStatus::DoublePlaybackRisk {
                suggested_sink: Some(sink),
                ..
            } = self.isolation.status(&self.render, &self.order)
            {
                self.activate_isolation_with(&sink);
            }
        }

        self.last_saved = Some(self.current_settings());
    }

    fn current_settings(&self) -> Settings {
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
        }
    }

    fn save_if_dirty(&mut self) {
        if self.pending_restore.is_some() {
            return;
        }
        let snap = self.current_settings();
        if self.last_saved.as_ref() != Some(&snap) {
            self.write_settings(&snap);
        }
    }

    fn autosave_settings(&mut self) {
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

    fn snapshot_profile(&self, name: String) -> Profile {
        let cur = self.current_settings();
        Profile {
            name,
            latency: cur.latency,
            stream_mode: cur.stream_mode,
            outputs: cur.outputs,
            routes: cur.routes,
        }
    }

    fn save_current_as_profile(&mut self, name: String) {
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
        self.new_profile_name.clear();
        self.save_if_dirty();
        self.set_info(format!("Profil « {trimmed} » enregistré."));
    }

    fn apply_profile_by_name(&mut self, name: &str) {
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
        self.smooth_peaks.clear();

        for entry in &prof.outputs {
            let ctl = Arc::new(OutputControl::new());
            entry.settings.apply(&ctl);
            match self.engine.start_output_with(entry.device_id.clone(), ctl) {
                Ok(()) => self.order.push(entry.device_id.clone()),
                Err(e) => {
                    if let Some(c) = self.engine.take_stopped_output(&entry.device_id) {
                        self.push_failed(entry.device_id.clone(), c, e);
                    }
                }
            }
        }
        let specs: Vec<RouteSpec> = prof.routes.iter().map(RouteSettings::to_spec).collect();
        self.engine.set_routes(specs);
        self.active_profile = Some(prof.name.clone());
        self.save_if_dirty();
        self.set_info(format!("Profil « {} » chargé.", prof.name));
    }

    fn delete_profile(&mut self, name: &str) {
        self.profiles.retain(|p| p.name != name);
        if self.active_profile.as_deref() == Some(name) {
            self.active_profile = None;
        }
        self.save_if_dirty();
        self.set_info(format!("Profil « {name} » supprimé."));
    }

    fn export_profile_dialog(&mut self) {
        let name = self
            .active_profile
            .clone()
            .unwrap_or_else(|| "dfw-audio-profil".into());
        let prof = self.snapshot_profile(name.clone());
        let json = prof.to_json();
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Exporter le profil audio")
            .set_file_name(&format!("{name}.json"))
            .add_filter("Profil JSON", &["json"])
            .save_file()
        {
            match std::fs::write(&path, json.as_bytes()) {
                Ok(()) => self.set_info(format!("Profil exporté vers {}", path.display())),
                Err(e) => self.set_error(format!("Export impossible : {e}")),
            }
        }
    }

    fn import_profile_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Importer un profil audio")
            .add_filter("Profil JSON", &["json"])
            .pick_file()
        {
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    self.set_error(format!("Lecture impossible : {e}"));
                    return;
                }
            };
            match Profile::from_json(&text) {
                Ok(prof) => {
                    let name = prof.name.clone();
                    if let Some(existing) = self.profiles.iter_mut().find(|p| p.name == name) {
                        *existing = prof;
                    } else {
                        self.profiles.push(prof);
                    }
                    self.apply_profile_by_name(&name);
                }
                Err(e) => self.set_error(e),
            }
        }
    }

    // ------------------------------------------------------------ actions sorties / routes

    fn add_output(&mut self, id: String) {
        if self.order.contains(&id) {
            self.view = ActiveView::Output(id);
            return;
        }
        if self.failed.iter().any(|f| f.id == id) {
            self.view = ActiveView::Failed(id);
            return;
        }
        match self.engine.start_output(id.clone()) {
            Ok(_) => {
                self.order.push(id.clone());
                self.view = ActiveView::Output(id.clone());
                self.smooth_peaks.remove(&id);
            }
            Err(e) => {
                if let Some(ctl) = self.engine.take_stopped_output(&id) {
                    self.push_failed(id.clone(), ctl, e.clone());
                    self.view = ActiveView::Failed(id.clone());
                }
                self.set_error(format!("{} : {}", self.device_name(&id), e));
            }
        }
    }

    fn remove_output(&mut self, id: &str) {
        self.engine.stop_output(id);
        self.order.retain(|x| x != id);
        self.smooth_peaks.remove(id);
        self.alias_edits.remove(id);
        if matches!(&self.view, ActiveView::Output(cur) if cur == id) {
            self.view = self
                .order
                .first()
                .cloned()
                .map(ActiveView::Output)
                .unwrap_or(ActiveView::Sources);
        }
    }

    fn move_output(&mut self, id: &str, delta: isize) {
        let Some(idx) = self.order.iter().position(|x| x == id) else {
            return;
        };
        let next = (idx as isize + delta).clamp(0, (self.order.len() - 1) as isize) as usize;
        if next != idx {
            self.order.swap(idx, next);
        }
    }

    fn push_failed(&mut self, id: String, control: Arc<OutputControl>, error: String) {
        match self.failed.iter_mut().find(|f| f.id == id) {
            Some(f) => {
                f.control = control;
                f.error = error;
            }
            None => self.failed.push(FailedOutput { id, control, error }),
        }
    }

    fn retry_failed(&mut self, id: &str) {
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
                if matches!(&self.view, ActiveView::Failed(cur) if cur == id) {
                    self.view = ActiveView::Output(id.to_string());
                }
                self.set_info(format!("{} : sortie réactivée.", self.output_display_name(id)));
            }
            Err(e) => {
                if let Some(f) = self.failed.iter_mut().find(|f| f.id == id) {
                    f.error = e.clone();
                }
                self.set_error(format!("{} : {}", self.output_display_name(id), e));
            }
        }
    }

    fn remove_failed(&mut self, id: &str) {
        self.engine.discard_failed_output(id);
        self.failed.retain(|f| f.id != id);
        if matches!(&self.view, ActiveView::Failed(cur) if cur == id) {
            self.view = ActiveView::Sources;
        }
    }

    fn add_app_route(&mut self, exe_name: String, display_name: String) {
        let exe = exe_name.trim().to_lowercase();
        if exe.is_empty() {
            return;
        }
        let target = CaptureTarget::App {
            exe_name: exe.clone(),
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

    fn add_endpoint_route(&mut self, target: CaptureTarget) {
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

    fn start_update_check(&mut self) {
        if matches!(self.update_state, UpdateCheckState::Checking) {
            return;
        }
        let (tx, rx) = unbounded();
        self.update_rx = Some(rx);
        self.update_state = UpdateCheckState::Checking;
        thread::spawn(move || {
            let _ = tx.send(updater::check_latest_release());
        });
    }

    // ------------------------------------------------------------ barre supérieure

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let full_width = ui.available_width();
                    let show_subtitle = full_width >= 1060.0;
                    let compact = full_width < 880.0;
                    if compact {
                        ui.spacing_mut().item_spacing.x = 5.0;
                    }
                    logo(ui, 32.0);
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(
                            RichText::new("DFW Audio Router")
                                .size(15.5)
                                .color(TEXT)
                                .strong(),
                        );
                        if show_subtitle {
                            ui.label(
                                RichText::new(format!("v{} · Live multi-sorties & par application", env!("CARGO_PKG_VERSION")))
                                    .size(10.0)
                                    .color(DIM),
                            );
                        }
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if small_chip(ui, "Quitter", false, DANGER)
                            .on_hover_text("Arrête proprement le moteur et restaure la sortie par défaut Windows.")
                            .clicked()
                        {
                            self.quit_requested = true;
                        }
                        if small_chip(ui, "Infos", self.show_diagnostics, MUTED)
                            .on_hover_text("Journal de diagnostic, à propos et vérification des mises à jour.")
                            .clicked()
                        {
                            self.show_diagnostics = !self.show_diagnostics;
                        }
                        if small_chip(ui, "Actualiser", false, MUTED)
                            .on_hover_text("Actualiser les périphériques et les applications audio.")
                            .clicked()
                        {
                            self.request_devices(true);
                            self.request_apps();
                        }

                        // Profils
                        ui.add_space(4.0);
                        let mut load_prof: Option<String> = None;
                        let mut do_save = false;
                        let mut do_update_active = false;
                        let mut do_del: Option<String> = None;
                        let mut do_export = false;
                        let mut do_import = false;
                        let prof_label = self
                            .active_profile
                            .clone()
                            .unwrap_or_else(|| "Profils".into());
                        let active_name_opt = self.active_profile.clone();
                        egui::ComboBox::from_id_salt("profiles_menu")
                            .width(126.0)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .selected_text(RichText::new(prof_label).size(12.0))
                            .show_ui(ui, |ui| {
                                ui.set_min_width(220.0);
                                let mut close_popup = false;
                                if self.profiles.is_empty() {
                                    ui.label(RichText::new("Aucun profil").size(11.0).color(DIM));
                                } else {
                                    for p in &self.profiles {
                                        let active = self.active_profile.as_deref() == Some(p.name.as_str());
                                        ui.horizontal(|ui| {
                                            if ui.selectable_label(active, &p.name).clicked() {
                                                load_prof = Some(p.name.clone());
                                                close_popup = true;
                                            }
                                            if ui.small_button("×").on_hover_text("Supprimer").clicked() {
                                                do_del = Some(p.name.clone());
                                            }
                                        });
                                    }
                                }
                                if let Some(active_name) = &active_name_opt {
                                    ui.add_space(2.0);
                                    if ui.button(format!("Mettre à jour « {active_name} »")).clicked() {
                                        do_update_active = true;
                                        close_popup = true;
                                    }
                                }
                                ui.separator();
                                ui.label(RichText::new("Enregistrer l'état actuel :").size(10.5).color(DIM));
                                ui.horizontal(|ui| {
                                    let edit = ui.add(
                                        egui::TextEdit::singleline(&mut self.new_profile_name)
                                            .desired_width(140.0)
                                            .hint_text("Nom du profil"),
                                    );
                                    let pressed_enter =
                                        edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    if pressed_enter || ui.small_button("Sauver").clicked() {
                                        if !self.new_profile_name.trim().is_empty() {
                                            do_save = true;
                                            close_popup = true;
                                        }
                                    }
                                });
                                ui.separator();
                                ui.horizontal(|ui| {
                                    if ui.small_button("Exporter…").clicked() {
                                        do_export = true;
                                        close_popup = true;
                                    }
                                    if ui.small_button("Importer…").clicked() {
                                        do_import = true;
                                        close_popup = true;
                                    }
                                });
                                if close_popup {
                                    ui.memory_mut(|m| m.close_popup());
                                }
                            });
                        if let Some(n) = load_prof {
                            self.apply_profile_by_name(&n);
                        }
                        if do_update_active {
                            if let Some(n) = active_name_opt {
                                self.save_current_as_profile(n);
                            }
                        }
                        if do_save {
                            let n = self.new_profile_name.clone();
                            self.save_current_as_profile(n);
                        }
                        if let Some(n) = do_del {
                            self.delete_profile(&n);
                        }
                        if do_export {
                            self.export_profile_dialog();
                        }
                        if do_import {
                            self.import_profile_dialog();
                        }

                        // Latence
                        ui.add_space(if compact { 2.0 } else { 8.0 });
                        for (mode, label, short) in [
                            (LatencyMode::Safe, "Stable", "Stable"),
                            (LatencyMode::Balanced, "Équilibré", "Équil."),
                            (LatencyMode::Low, "Basse", "Basse"),
                        ] {
                            let active = self.engine.latency == mode;
                            let r = chip(ui, if compact { short } else { label }, active, ACCENT)
                                .on_hover_text(mode.description());
                            if r.clicked() && !active {
                                if let Err(e) = self.engine.set_latency_mode(mode) {
                                    self.set_error(format!("Latence : {e}"));
                                }
                            }
                        }

                        // Mode de flux
                        ui.add_space(if compact { 2.0 } else { 6.0 });
                        for (mode, label) in [
                            (StreamMode::Exclusive, "Exclusif"),
                            (StreamMode::Shared, "Partagé"),
                        ] {
                            let active = self.engine.stream_mode == mode;
                            let r = chip(ui, label, active, VIOLET)
                                .on_hover_text(mode.description());
                            if r.clicked() && !active {
                                if let Err(e) = self.engine.set_stream_mode(mode) {
                                    self.set_error(format!("Mode de flux : {e}"));
                                }
                            }
                        }
                    });
                });
            });
    }

    // ------------------------------------------------------------ colonne gauche

    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .exact_width(308.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(14, 12)),
            )
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.sidebar_content(ui);
                    });
            });
    }

    fn master_card(&mut self, ui: &mut Ui) {
        let volume = self.master.volume();
        let muted = self.master.is_muted();
        let tracking = self.master.available();
        card(ACCENT, false).inner_margin(13).show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_label(ui, "Volume master · courbe douce");
            ui.add_space(1.0);
            ui.horizontal(|ui| {
                let big = if muted {
                    "Muet".to_string()
                } else {
                    format!("{:.0} %", (volume * 100.0).round())
                };
                ui.label(
                    RichText::new(big)
                        .size(22.0)
                        .color(if muted { DIM } else { TEXT })
                        .strong(),
                );
                if !muted {
                    ui.label(
                        RichText::new(fmt_master_db(volume))
                            .size(12.0)
                            .color(MUTED)
                            .monospace(),
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, if muted { "Réactiver" } else { "Muet" }, muted, WARN)
                        .on_hover_text("Raccourci global : Ctrl+Alt+M")
                        .clicked()
                    {
                        self.master.toggle_mute();
                    }
                });
            });
            let w = ui.available_width();
            let mut v = volume;
            // Toujours actif même sans sortie par défaut Windows.
            slider(ui, &mut v, SliderSpec::linear(0.0, 1.0, 1.0), ACCENT, w, 26.0);
            if (v - volume).abs() > 1e-4 {
                self.master.set_volume(v);
            }
            let hint = if tracking {
                format!(
                    "Courbe perceptive (x^2,4) · suit les touches clavier ({}).",
                    self.master.device_name()
                )
            } else {
                "Courbe perceptive (x^2,4) · contrôle interne actif.".to_string()
            };
            ui.add(Label::new(RichText::new(hint).size(10.0).color(DIM)).wrap());
        });
    }

    fn isolation_card(&mut self, ui: &mut Ui) {
        let status = self.isolation.status(&self.render, &self.order);
        let (accent, title, body, action) = match &status {
            IsolationStatus::AlreadyIsolated {
                sink_name,
                is_virtual,
                managed,
            } => (
                OK,
                if *is_virtual {
                    "Isolé (câble virtuel)"
                } else {
                    "Isolé (sortie muette)"
                },
                format!("Sortie Windows par défaut : « {sink_name} » (hors sorties DFW, aucun écho)."),
                if *managed {
                    Some(("Restaurer", false))
                } else {
                    None
                },
            ),
            IsolationStatus::DoublePlaybackRisk {
                default_name,
                suggested_sink,
                ..
            } => {
                let text = match suggested_sink {
                    Some(s) => format!(
                        "« {default_name} » est la sortie par défaut Windows ET une sortie DFW → double lecture. Cliquez pour isoler via « {} »{}.",
                        s.name,
                        if s.is_virtual { "" } else { " (mis en muet)" }
                    ),
                    None => format!(
                        "« {default_name} » reçoit le son brut ET traité. Ajoutez une sortie virtuelle (VB-Cable) ou laissez une sortie inutilisée."
                    ),
                };
                (
                    WARN,
                    "Double lecture détectée",
                    text,
                    suggested_sink.as_ref().map(|_| ("Isoler", true)),
                )
            }
            IsolationStatus::NoDefaultDevice => (
                DIM,
                "Isolation indisponible",
                "Aucune sortie par défaut Windows détectée.".to_string(),
                None,
            ),
        };

        let mut clicked_action = false;
        Frame::new()
            .fill(alpha(accent, 18))
            .stroke(Stroke::new(1.0_f32, alpha(accent, 120)))
            .corner_radius(CornerRadius::same(11))
            .inner_margin(Margin::symmetric(11, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(title).size(11.5).color(lighten(accent, 0.25)).strong());
                    if let Some((lbl, highlight)) = action {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if small_chip(ui, lbl, highlight, accent).clicked() {
                                clicked_action = true;
                            }
                        });
                    }
                });
                ui.add(Label::new(RichText::new(body).size(10.0).color(MUTED)).wrap());
            });
        if clicked_action {
            self.toggle_isolation();
        }
    }

    fn sidebar_content(&mut self, ui: &mut Ui) {
        self.master_card(ui);
        ui.add_space(8.0);
        self.isolation_card(ui);
        ui.add_space(10.0);

        // Navigation principale : Sources & Applis
        let is_sources = matches!(self.view, ActiveView::Sources);
        let src_routes = self.engine.routes().len();
        let src_resp = card(ACCENT, is_sources)
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let r = ui.add(
                        Label::new(RichText::new("Sources & Applis").size(13.0).color(TEXT).strong())
                            .sense(Sense::click()),
                    );
                    if r.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        self.view = ActiveView::Sources;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        badge(ui, format!("{src_routes} route{}", if src_routes > 1 { "s" } else { "" }), ACCENT);
                    });
                });
                ui.label(
                    RichText::new("Routage par application, Tout le PC et câbles virtuels")
                        .size(10.0)
                        .color(DIM),
                );
            });
        if src_resp.response.interact(Sense::click()).clicked() {
            self.view = ActiveView::Sources;
        }

        ui.add_space(10.0);
        section_label(ui, &format!("Sorties actives · {}", self.order.len()));
        ui.add_space(2.0);

        if self.order.is_empty() && self.failed.is_empty() {
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Aucune sortie active. Ajoutez vos enceintes, casques ou caisson ci-dessous.")
                            .size(11.0)
                            .color(DIM),
                    );
                });
        }

        let ids = self.order.clone();
        let mut to_remove: Option<String> = None;
        let mut to_select: Option<String> = None;
        let mut to_move: Option<(String, isize)> = None;

        for (idx, id) in ids.iter().enumerate() {
            let Some(ctl) = self.engine.output_control(id) else {
                continue;
            };
            let selected = matches!(&self.view, ActiveView::Output(cur) if cur == id);
            let accent = accent_for(id);
            let name = self.output_display_name(id);
            let full = self.device_full_name(id);

            card(accent, selected)
                .inner_margin(11)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.2, accent);
                        let name_w = (ui.available_width() - 80.0).max(60.0);
                        ui.allocate_ui_with_layout(
                            vec2(name_w, 22.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let r = ui.add(
                                    Label::new(RichText::new(&name).size(12.5).color(TEXT).strong())
                                        .truncate()
                                        .sense(Sense::click()),
                                );
                                if r.on_hover_text(&full)
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    to_select = Some(id.clone());
                                }
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_button(ui, "×", DIM)
                                .on_hover_text("Retirer cette sortie")
                                .clicked()
                            {
                                to_remove = Some(id.clone());
                            }
                            if idx + 1 < ids.len() && icon_button(ui, "v", DIM).on_hover_text("Descendre").clicked() {
                                to_move = Some((id.clone(), 1));
                            }
                            if idx > 0 && icon_button(ui, "^", DIM).on_hover_text("Monter").clicked() {
                                to_move = Some((id.clone(), -1));
                            }
                        });
                    });

                    let dev_info = self.device_info(id);
                    let quality_line = match (dev_info, ctl.info()) {
                        (Some(dev), Some(info)) => format!(
                            "{} · {} · {}",
                            dev.compact_quality_summary(),
                            info.mode_label,
                            fmt_ms(info.period_ms())
                        ),
                        (Some(dev), None) => format!("{} · démarrage…", dev.compact_quality_summary()),
                        (None, Some(info)) => {
                            format!("{} · {}", info.mode_label, fmt_ms(info.period_ms()))
                        }
                        (None, None) => "démarrage…".to_string(),
                    };
                    let mut hover_tip = full.clone();
                    if let Some(dev) = dev_info {
                        hover_tip.push_str(&format!("\nQualité : {}", dev.quality_summary()));
                        if let Some(sup) = dev.supported_summary() {
                            hover_tip.push_str(&format!("\nFormats supportés : {sup}"));
                        }
                    }
                    hover_tip.push_str("\nDSP interne : 48 kHz · 32 bits float");
                    ui.label(RichText::new(quality_line).size(10.0).color(DIM))
                        .on_hover_text(hover_tip);

                    let avail = ui.available_width();
                    let gain = ctl.gain();
                    let muted = ctl.mute();
                    let val_txt = if muted { "muet".to_string() } else { fmt_gain(gain) };
                    ui.horizontal(|ui| {
                        let mut g = gain;
                        slider(
                            ui,
                            &mut g,
                            SliderSpec::linear(0.0, MAX_GAIN, 1.0),
                            accent,
                            avail - 68.0,
                            22.0,
                        );
                        if (g - gain).abs() > 1e-6 {
                            ctl.set_gain(g);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(val_txt)
                                    .size(10.5)
                                    .color(if muted { WARN } else { MUTED })
                                    .monospace(),
                            );
                        });
                    });

                    let peak = self.smooth_peaks.entry(id.clone()).or_insert(0.0);
                    let live = ctl.peak();
                    *peak = if live >= *peak { live } else { *peak * 0.86 };
                    mini_meter(ui, *peak, accent, avail, 3.0);
                });
            ui.add_space(2.0);
        }
        if let Some(id) = to_remove {
            self.remove_output(&id);
        } else if let Some((id, d)) = to_move {
            self.move_output(&id, d);
        } else if let Some(id) = to_select {
            self.view = ActiveView::Output(id);
        }

        // Sorties en échec
        if !self.failed.is_empty() {
            ui.add_space(6.0);
            section_label(ui, "À réessayer · reconnexion auto");
            let fids: Vec<String> = self.failed.iter().map(|f| f.id.clone()).collect();
            for id in fids {
                let name = self.output_display_name(&id);
                let mut retry = false;
                let mut drop_it = false;
                Frame::new()
                    .fill(alpha(DANGER, 14))
                    .stroke(Stroke::new(1.0_f32, alpha(DANGER, 120)))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let r = ui.add(
                            Label::new(RichText::new(&name).size(12.0).color(TEXT).strong())
                                .sense(Sense::click()),
                        );
                        if r.clicked() {
                            self.view = ActiveView::Failed(id.clone());
                        }
                        ui.horizontal(|ui| {
                            if small_chip(ui, "Réessayer", true, ACCENT).clicked() {
                                retry = true;
                            }
                            if small_chip(ui, "Retirer", false, DANGER).clicked() {
                                drop_it = true;
                            }
                        });
                    });
                if retry {
                    self.retry_failed(&id);
                } else if drop_it {
                    self.remove_failed(&id);
                }
                ui.add_space(2.0);
            }
        }

        // Ajouter une sortie
        ui.add_space(8.0);
        let available: Vec<DeviceInfo> = self
            .render
            .iter()
            .filter(|d| !self.order.contains(&d.id) && !self.failed.iter().any(|f| f.id == d.id))
            .cloned()
            .collect();
        section_label(ui, &format!("Ajouter une sortie · {}", available.len()));
        let mut to_add: Option<String> = None;
        for dev in &available {
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(CornerRadius::same(9))
                .inner_margin(Margin::symmetric(9, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let text_w = (ui.available_width() - 34.0).max(80.0);
                        ui.allocate_ui_with_layout(
                            vec2(text_w, 34.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.add(
                                    Label::new(RichText::new(dev.short_name()).size(12.0).color(TEXT))
                                        .truncate(),
                                )
                                .on_hover_text(&dev.name);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.label(
                                        RichText::new(dev.compact_quality_summary())
                                            .size(10.0)
                                            .color(DIM),
                                    );
                                    if dev.is_virtual {
                                        badge(ui, "virtuel", VIOLET);
                                    }
                                    if dev.is_default {
                                        badge(ui, "défaut", ACCENT);
                                    }
                                });
                            },
                        );
                        if icon_button(ui, "+", ACCENT).clicked() {
                            to_add = Some(dev.id.clone());
                        }
                    });
                });
            ui.add_space(2.0);
        }
        if let Some(id) = to_add {
            self.add_output(id);
        }

        // Lancement & options système
        ui.add_space(8.0);
        section_label(ui, "Système");
        Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if switch(ui, self.autostart, ACCENT).clicked() {
                        self.toggle_autostart();
                    }
                    ui.label(RichText::new("Démarrer avec Windows").size(11.5).color(TEXT));
                });
                ui.horizontal(|ui| {
                    if switch(ui, self.start_minimized, ACCENT).clicked() {
                        self.start_minimized = !self.start_minimized;
                        autostart::sync_if_enabled(self.start_minimized);
                    }
                    ui.label(RichText::new("Démarrer réduit en tray").size(11.5).color(TEXT));
                });
                ui.horizontal(|ui| {
                    if switch(ui, self.auto_isolate, OK).clicked() {
                        self.auto_isolate = !self.auto_isolate;
                    }
                    ui.label(RichText::new("Isoler automatiquement").size(11.5).color(TEXT));
                });
                ui.horizontal(|ui| {
                    if switch(ui, self.global_hotkeys, VIOLET).clicked() {
                        self.global_hotkeys = !self.global_hotkeys;
                        if let Some(tray) = &self.tray {
                            tray.set_hotkeys_enabled(self.global_hotkeys);
                        }
                    }
                    ui.label(RichText::new("Raccourci Ctrl+Alt+M (muet)").size(11.5).color(TEXT));
                });
            });
    }

    fn toggle_autostart(&mut self) {
        let want = !self.autostart;
        match autostart::set(want, self.start_minimized) {
            Ok(()) => {
                self.autostart = autostart::is_enabled();
                self.set_info(if self.autostart {
                    "Démarrage avec Windows activé."
                } else {
                    "Démarrage avec Windows désactivé."
                });
            }
            Err(e) => {
                self.autostart = autostart::is_enabled();
                self.set_error(format!("Démarrage avec Windows : {e}"));
            }
        }
    }

    // ------------------------------------------------------------ zone centrale

    fn main_area(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin::symmetric(18, 14)))
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.view.clone() {
                        ActiveView::Sources => self.sources_view(ui),
                        ActiveView::Output(id) => {
                            if self.engine.has_output(&id) {
                                self.detail_view(ui, &id);
                            } else {
                                self.view = ActiveView::Sources;
                                self.sources_view(ui);
                            }
                        }
                        ActiveView::Failed(id) => self.failed_view(ui, &id),
                    });
            });
    }

    fn sources_view(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("Sources & Routage par application")
                .size(22.0)
                .color(TEXT)
                .strong(),
        );
        ui.label(
            RichText::new("Aiguillez chaque application (Discord, Spotify, jeu, navigateur…) ou le reste du PC vers une ou plusieurs sorties avec leurs propres EQ et filtres.")
                .size(12.0)
                .color(MUTED),
        );
        ui.add_space(10.0);

        // Bannière d'isolation si risque de double lecture
        if let IsolationStatus::DoublePlaybackRisk {
            default_name,
            suggested_sink,
            ..
        } = self.isolation.status(&self.render, &self.order)
        {
            let mut click_iso = false;
            card(WARN, true).inner_margin(14).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Double lecture détectée sur votre sortie par défaut")
                                .size(13.5)
                                .color(lighten(WARN, 0.2))
                                .strong(),
                        );
                        ui.add(
                            Label::new(
                                RichText::new(format!(
                                    "Windows continue d'envoyer le son brut vers « {default_name} » pendant que DFW Audio Router diffuse sa version traitée dessus. Pour entendre uniquement le son traité, basculez la sortie par défaut Windows sur un câble virtuel (ex. Patchd Desktop / VB-Cable) ou une sortie physique secondaire mise en muet."
                                ))
                                .size(11.5)
                                .color(MUTED),
                            )
                            .wrap(),
                        );
                    });
                    if let Some(sink) = &suggested_sink {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if chip(ui, format!("Isoler via {}", sink.name), true, WARN).clicked() {
                                click_iso = true;
                            }
                        });
                    }
                });
            });
            if click_iso {
                self.toggle_isolation();
            }
            ui.add_space(10.0);
        }

        // --- Routes actives
        section_label(ui, "Routes actives (matrice sources -> sorties)");
        ui.add_space(2.0);
        let app_override = self.engine.has_individual_app_routes();
        let routes = self.engine.routes();
        let out_ids = self.order.clone();

        for route in &routes {
            let status = self.engine.route_status(&route.id);
            let title = match &route.target {
                CaptureTarget::Input { device_id } => format!("Entrée · {}", self.device_name(device_id)),
                CaptureTarget::Loopback { device_id } => {
                    format!("Loopback · {}", self.device_name(device_id))
                }
                _ => route.label(app_override),
            };
            let accent = match &route.target {
                CaptureTarget::System => ACCENT,
                CaptureTarget::App { .. } => OK,
                CaptureTarget::Input { .. } => VIOLET,
                CaptureTarget::Loopback { .. } => WARN,
            };

            card(accent, route.enabled).inner_margin(13).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if switch(ui, route.enabled, accent).clicked() {
                        self.engine.set_route_enabled(&route.id, !route.enabled);
                    }
                    ui.label(RichText::new(&title).size(13.5).color(TEXT).strong());
                    badge(
                        ui,
                        if !route.enabled {
                            "en pause"
                        } else if status.is_waiting {
                            "en attente"
                        } else {
                            "active"
                        },
                        if route.enabled && !status.is_waiting {
                            accent
                        } else {
                            DIM
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !route.target.is_system() {
                            if small_chip(ui, "Supprimer", false, DANGER).clicked() {
                                self.engine.remove_route(&route.id);
                            }
                        }
                        if small_chip(
                            ui,
                            if route.mute { "Muet" } else { "Mute" },
                            route.mute,
                            WARN,
                        )
                        .clicked()
                        {
                            self.engine.set_route_mute(&route.id, !route.mute);
                        }
                    });
                });
                ui.label(RichText::new(&status.detail).size(10.5).color(DIM));

                ui.add_space(3.0);
                // Matrice de sorties cibles
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Vers :").size(11.0).color(MUTED));
                    if out_ids.is_empty() {
                        ui.label(
                            RichText::new("(ajoutez une sortie dans la colonne de gauche)")
                                .size(11.0)
                                .color(DIM),
                        );
                    } else {
                        if small_chip(ui, "Toutes", route.route_to_all, accent).clicked() {
                            self.engine
                                .set_route_all_outputs(&route.id, !route.route_to_all);
                        }
                        for oid in &out_ids {
                            let active = route.route_to_all
                                || route.outputs.iter().any(|x| x == oid);
                            let name = self.output_display_name(oid);
                            if small_chip(ui, name, active, accent_for(oid)).clicked() {
                                self.engine.toggle_route_output(&route.id, oid, &out_ids);
                            }
                        }
                    }
                });

                // Gain d'entrée de la route
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Gain route").size(11.0).color(MUTED));
                    let mut db = route.gain_db;
                    let sw = (ui.available_width() - 80.0).max(90.0).min(260.0);
                    slider(ui, &mut db, SliderSpec::linear(-24.0, 24.0, 0.0), accent, sw, 22.0);
                    if (db - route.gain_db).abs() > 1e-4 {
                        self.engine.set_route_gain_db(&route.id, db);
                    }
                    ui.label(RichText::new(fmt_db(db)).size(11.0).color(MUTED).monospace());
                });
            });
            ui.add_space(4.0);
        }

        ui.add_space(10.0);

        // --- Applications audio détectées
        card(OK, false).inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                section_label(ui, "Applications audio détectées");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, "Rafraîchir", false, OK).clicked() {
                        self.request_apps();
                    }
                });
            });
            let apps = self.engine.cached_apps.clone();
            let existing_ids: Vec<String> = self.engine.routes().into_iter().map(|r| r.id).collect();
            if apps.is_empty() {
                ui.label(
                    RichText::new("Aucune session audio tierce détectée pour l'instant. Lancez un son (Spotify, Discord, navigateur…) ou ajoutez un .exe ci-dessous.")
                        .size(11.5)
                        .color(DIM),
                );
            } else {
                for app in apps {
                    let rid = format!("app:{}", app.exe_name.to_lowercase());
                    let already = existing_ids.contains(&rid);
                    ui.horizontal(|ui| {
                        let dot_color = if app.active { OK } else { DIM };
                        let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 3.5, dot_color);
                        ui.label(RichText::new(&app.display_name).size(12.5).color(TEXT).strong());
                        ui.label(RichText::new(format!("({})", app.exe_name)).size(10.5).color(DIM));
                        if app.active {
                            badge(ui, "audio actif", OK);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if already {
                                badge(ui, "routée", ACCENT);
                            } else if small_chip(ui, "+ Router cette appli", true, OK).clicked() {
                                self.add_app_route(app.exe_name.clone(), app.display_name.clone());
                            }
                        });
                    });
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Ajouter par .exe :").size(11.0).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.manual_exe_input)
                        .desired_width(180.0)
                        .hint_text("ex. spotify.exe"),
                );
                if small_chip(ui, "Ajouter", false, OK).clicked() {
                    let raw = self.manual_exe_input.trim().to_string();
                    if !raw.is_empty() {
                        let exe = if raw.to_lowercase().ends_with(".exe") {
                            raw.to_lowercase()
                        } else {
                            format!("{}.exe", raw.to_lowercase())
                        };
                        let disp = pretty_exe_name(&exe);
                        self.add_app_route(exe, disp);
                        self.manual_exe_input.clear();
                    }
                }
            });
        });

        ui.add_space(10.0);

        // --- Entrées virtuelles, micros et loopbacks
        card(VIOLET, false).inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_label(ui, "Ajouter une entrée virtuelle, micro ou loopback");
            ui.add_space(3.0);
            let mut add_target: Option<CaptureTarget> = None;
            ui.horizontal_wrapped(|ui| {
                for dev in &self.capture {
                    let lbl = if dev.is_virtual {
                        format!("+ {} (virtuel)", dev.short_name())
                    } else {
                        format!("+ {}", dev.short_name())
                    };
                    if small_chip(ui, lbl, false, VIOLET).clicked() {
                        add_target = Some(CaptureTarget::Input {
                            device_id: dev.id.clone(),
                        });
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                for dev in &self.render {
                    if small_chip(ui, format!("+ Loopback {}", dev.short_name()), false, WARN).clicked()
                    {
                        add_target = Some(CaptureTarget::Loopback {
                            device_id: dev.id.clone(),
                        });
                    }
                }
            });
            if let Some(t) = add_target {
                self.add_endpoint_route(t);
            }
        });
    }

    fn failed_view(&mut self, ui: &mut Ui, id: &str) {
        let Some(f) = self.failed.iter().find(|f| f.id == id) else {
            return;
        };
        let name = self.output_display_name(id);
        let full = self.device_full_name(id);
        let error = f.error.clone();
        let mut retry = false;
        let mut drop_it = false;
        card(DANGER, true).inner_margin(18).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(&name).size(21.0).color(TEXT).strong());
            ui.label(RichText::new(&full).size(11.5).color(DIM));
            ui.add_space(6.0);
            ui.add(
                Label::new(
                    RichText::new(format!("Sortie indisponible :\n{error}"))
                        .size(12.5)
                        .color(lighten(DANGER, 0.15)),
                )
                .wrap(),
            );
            ui.label(
                RichText::new("Les réglages sont conservés. DFW Audio Router se reconnectera automatiquement dès que le périphérique redeviendra actif.")
                    .size(11.5)
                    .color(MUTED),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if chip(ui, "Réessayer", true, ACCENT).clicked() {
                    retry = true;
                }
                if chip(ui, "Retirer cette sortie", false, DANGER).clicked() {
                    drop_it = true;
                }
            });
        });
        if retry {
            self.retry_failed(id);
        } else if drop_it {
            self.remove_failed(id);
        }
    }

    fn detail_view(&mut self, ui: &mut Ui, id: &str) {
        let Some(ctl) = self.engine.output_control(id) else {
            return;
        };
        let accent = accent_for(id);
        let full = self.device_full_name(id);
        let mut remove_requested = false;

        // Alias editable
        let default_name = self.device_name(id);
        let dev_snapshot = self.device_info(id).cloned();
        let alias_buf = self
            .alias_edits
            .entry(id.to_string())
            .or_insert_with(|| ctl.alias().unwrap_or_default());

        ui.horizontal_wrapped(|ui| {
            let (dot, _) = ui.allocate_exact_size(vec2(12.0, 24.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 5.5, accent);
            let resp = ui.add(
                egui::TextEdit::singleline(alias_buf)
                    .desired_width(220.0)
                    .font(FontId::proportional(19.0))
                    .hint_text(default_name),
            );
            if resp.changed() {
                ctl.set_alias(Some(alias_buf.clone()));
            }
            if let Some(info) = ctl.info() {
                badge(ui, info.mode_label.clone(), accent);
            } else {
                badge(ui, "démarrage…", WARN);
            }
            if let Some(dev) = &dev_snapshot {
                if let Some(cur) = dev.format {
                    badge(ui, format!("Sortie : {}", cur.quality_label()), OK);
                }
                if let (Some(cur), Some(max)) = (dev.format, dev.max_format) {
                    if max.quality_rank() > cur.quality_rank() {
                        badge(ui, format!("Max matériel : {}", max.quality_label()), VIOLET);
                    }
                } else if dev.format.is_none() {
                    if let Some(max) = dev.max_format {
                        badge(ui, format!("Max matériel : {}", max.quality_label()), VIOLET);
                    }
                }
            }
        });
        ui.label(RichText::new(&full).size(11.0).color(DIM));
        if let Some(dev) = self.device_info(id) {
            if let Some(sup) = dev.supported_summary() {
                ui.label(
                    RichText::new(format!("Formats matériels supportés : {sup}"))
                        .size(11.0)
                        .color(MUTED),
                );
            }
        }
        if let Some(info) = ctl.info() {
            ui.label(
                RichText::new(format!(
                    "Moteur DSP 48 kHz f32 · période {} · tampon {} · marge {}",
                    fmt_ms(info.period_ms()),
                    fmt_ms(info.buffer_ms()),
                    fmt_ms(info.target_lag_ms),
                ))
                .size(11.0)
                .color(DIM),
            );
        }

        // Sources reçues
        let app_ov = self.engine.has_individual_app_routes();
        let incoming: Vec<String> = self
            .engine
            .routes()
            .into_iter()
            .filter(|r| r.routes_to(id))
            .map(|r| r.label(app_ov))
            .collect();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Sources reçues :").size(11.0).color(DIM));
            if incoming.is_empty() {
                ui.label(RichText::new("aucune route assignée").size(11.0).color(WARN));
            } else {
                for name in incoming {
                    badge(ui, name, OK);
                }
            }
        });

        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            let mute = ctl.mute();
            if small_chip(ui, if mute { "Muet : oui" } else { "Muet" }, mute, WARN).clicked() {
                ctl.set_mute(!mute);
            }
            let mono = ctl.mono();
            if small_chip(ui, if mono { "Mono : oui" } else { "Mono" }, mono, ACCENT)
                .on_hover_text("Somme G+D (recommandé pour un caisson de basses mono).")
                .clicked()
            {
                ctl.set_mono(!mono);
            }
            let invert = ctl.invert();
            if small_chip(ui, "Phase 180°", invert, VIOLET).clicked() {
                ctl.set_invert(!invert);
            }
            let lim = ctl.limiter();
            if small_chip(ui, if lim { "Limiteur : oui" } else { "Limiteur" }, lim, OK)
                .on_hover_text("Limiteur doux anti-écrêtage au-dessus de −1 dBFS.")
                .clicked()
            {
                ctl.set_limiter(!lim);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if small_chip(ui, "Retirer cette sortie", false, DANGER).clicked() {
                    remove_requested = true;
                }
            });
        });

        ui.add_space(10.0);

        // Volume & balance
        card(accent, false).show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_label(ui, "Volume & balance");
            let gain = ctl.gain();
            let muted = ctl.mute();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if muted { "−∞ dB".to_string() } else { fmt_gain(gain) })
                        .size(22.0)
                        .color(if muted { DIM } else { TEXT })
                        .strong(),
                );
                ui.label(
                    RichText::new(format!("{:.0} % · courbe perceptive", gain * 100.0))
                        .size(11.0)
                        .color(MUTED),
                );
            });
            let w = ui.available_width();
            let mut g = gain;
            slider(ui, &mut g, SliderSpec::linear(0.0, MAX_GAIN, 1.0), accent, w, 26.0);
            if (g - gain).abs() > 1e-6 {
                ctl.set_gain(g);
            }
            ui.horizontal(|ui| {
                ui.label(RichText::new("Balance G / D").size(11.5).color(MUTED));
                let mut bal = ctl.balance();
                let bw = (ui.available_width() - 90.0).max(80.0);
                slider(ui, &mut bal, SliderSpec::linear(-1.0, 1.0, 0.0), accent, bw, 22.0);
                if (bal - ctl.balance()).abs() > 1e-4 {
                    ctl.set_balance(bal);
                }
                let blbl = if bal.abs() < 0.02 {
                    "Centre".to_string()
                } else if bal < 0.0 {
                    format!("G {:.0}%", -bal * 100.0)
                } else {
                    format!("D {:.0}%", bal * 100.0)
                };
                ui.label(RichText::new(blbl).size(11.0).color(MUTED).monospace());
            });
            peak_meter(ui, ctl.peak(), accent, 14.0);
        });

        ui.add_space(10.0);

        // EQ 5 bandes & filtres crossover 20 Hz - 20 kHz
        card(accent, false).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                section_label(ui, "EQ 5 bandes & filtres crossover");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, "Réinitialiser", false, MUTED).clicked() {
                        ctl.reset_processing();
                    }
                });
            });

            ui.horizontal_wrapped(|ui| {
                let eq_on = ctl.eq_enabled();
                if switch(ui, eq_on, accent).clicked() {
                    ctl.set_eq_enabled(!eq_on);
                }
                ui.label(RichText::new("EQ").size(12.0).color(TEXT).strong());
                for preset in EqPreset::ALL {
                    if small_chip(ui, preset.label(), false, accent).clicked() {
                        let mut bands = ctl.bands();
                        for (i, g) in preset.gains().into_iter().enumerate() {
                            bands[i].gain_db = g;
                        }
                        ctl.set_bands(bands);
                        ctl.set_eq_enabled(true);
                    }
                }
            });

            eq_graph(ui, &ctl.chain_params(), accent, 196.0);

            let eq_on = ctl.eq_enabled();
            let band_names = ["B1 · Low shelf", "B2 · Bas-méd.", "B3 · Médium", "B4 · Haut-méd.", "B5 · High shelf"];
            ui.add_enabled_ui(eq_on, |ui| {
                let mut bands = ctl.bands();
                let mut changed = false;
                for i in 0..EQ_BANDS {
                    ui.horizontal(|ui| {
                        let avail = ui.available_width();
                        let label_w = 104.0;
                        let freq_w = (avail * 0.24).clamp(72.0, 130.0);
                        let gain_w = (avail - label_w - freq_w - 135.0).max(80.0);
                        ui.allocate_ui_with_layout(
                            vec2(label_w, 22.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.label(RichText::new(band_names[i]).size(11.5).color(TEXT));
                            },
                        );
                        let mut f = bands[i].freq_hz;
                        let f_default = crate::filter::DEFAULT_BAND_FREQS[i];
                        slider(ui, &mut f, SliderSpec::log(EQ_MIN_HZ, EQ_MAX_HZ, f_default), MUTED, freq_w, 20.0);
                        if (f - bands[i].freq_hz).abs() > 0.5 {
                            bands[i].freq_hz = f;
                            changed = true;
                        }
                        ui.label(RichText::new(fmt_hz(bands[i].freq_hz)).size(10.5).color(DIM).monospace());

                        let mut g = bands[i].gain_db;
                        slider(ui, &mut g, SliderSpec::linear(-12.0, 12.0, 0.0), accent, gain_w, 22.0);
                        if (g - bands[i].gain_db).abs() > 1e-4 {
                            bands[i].gain_db = g;
                            changed = true;
                        }
                        ui.label(RichText::new(fmt_db(bands[i].gain_db)).size(11.0).color(if g.abs() > 0.05 { TEXT } else { DIM }).monospace());
                    });
                }
                if changed {
                    ctl.set_bands(bands);
                }
            });

            ui.separator();

            let avail = ui.available_width();
            let slider_w = (avail - 330.0).max(90.0);

            // Passe-haut
            ui.horizontal(|ui| {
                let on = ctl.hpf_enabled();
                if switch(ui, on, WARN).clicked() {
                    ctl.set_hpf_enabled(!on);
                }
                ui.label(RichText::new("Passe-haut").size(12.0).color(if on { TEXT } else { MUTED }).strong());
                let slope = ctl.hpf_slope();
                if small_chip(ui, slope.label(), on && slope == FilterSlope::Db24, WARN).clicked() {
                    ctl.set_hpf_slope(if slope == FilterSlope::Db12 {
                        FilterSlope::Db24
                    } else {
                        FilterSlope::Db12
                    });
                }
                let mut hz = ctl.hpf_hz();
                ui.add_enabled_ui(on, |ui| {
                    slider(ui, &mut hz, SliderSpec::log(HPF_MIN_HZ, HPF_MAX_HZ, 80.0), WARN, slider_w, 24.0);
                });
                if (hz - ctl.hpf_hz()).abs() > 1e-3 {
                    ctl.set_hpf_hz(hz);
                }
                ui.label(RichText::new(fmt_hz(ctl.hpf_hz())).size(11.5).color(if on { lighten(WARN, 0.2) } else { DIM }).monospace());
            });

            // Passe-bas (20 Hz -> 20 kHz, idéal pour caisson !)
            ui.horizontal(|ui| {
                let on = ctl.lpf_enabled();
                if switch(ui, on, VIOLET).clicked() {
                    ctl.set_lpf_enabled(!on);
                }
                ui.label(RichText::new("Passe-bas ").size(12.0).color(if on { TEXT } else { MUTED }).strong());
                let slope = ctl.lpf_slope();
                if small_chip(ui, slope.label(), on && slope == FilterSlope::Db24, VIOLET).clicked() {
                    ctl.set_lpf_slope(if slope == FilterSlope::Db12 {
                        FilterSlope::Db24
                    } else {
                        FilterSlope::Db12
                    });
                }
                let mut hz = ctl.lpf_hz();
                ui.add_enabled_ui(on, |ui| {
                    slider(ui, &mut hz, SliderSpec::log(LPF_MIN_HZ, LPF_MAX_HZ, 80.0), VIOLET, slider_w, 24.0);
                });
                if (hz - ctl.lpf_hz()).abs() > 1e-3 {
                    ctl.set_lpf_hz(hz);
                }
                ui.label(RichText::new(fmt_hz(ctl.lpf_hz())).size(11.5).color(if on { lighten(VIOLET, 0.25) } else { DIM }).monospace());
            });

            // Décalage
            ui.horizontal(|ui| {
                ui.label(RichText::new("Décalage temporel (0–200 ms)").size(12.0).color(MUTED).strong());
                let mut ms = ctl.delay_ms();
                let dw = (ui.available_width() - 90.0).max(80.0);
                slider(ui, &mut ms, SliderSpec::linear(0.0, crate::audio::output::MAX_DELAY_MS, 0.0), accent, dw, 24.0);
                if (ms - ctl.delay_ms()).abs() > 1e-3 {
                    ctl.set_delay_ms(ms);
                }
                ui.label(RichText::new(fmt_ms(ctl.delay_ms())).size(11.5).color(if ms > 0.05 { TEXT } else { DIM }).monospace());
            });
        });

        ui.add_space(10.0);

        // Générateur de signal de test
        card(OK, false).inner_margin(12).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                section_label(ui, "Test & calibration");
                let cur = ctl.test_signal();
                for sig in TestSignal::ALL {
                    if small_chip(ui, sig.label(), cur == sig, if sig == TestSignal::Off { MUTED } else { OK }).clicked() {
                        ctl.set_test_signal(sig);
                    }
                }
            });
            ui.label(
                RichText::new("Envoie le signal de test uniquement sur cette sortie (remplace temporairement le flux entrant) pour régler crossover, délai et polarité.")
                    .size(10.5)
                    .color(DIM),
            );
        });

        if remove_requested {
            self.remove_output(id);
        }
    }

    // ------------------------------------------------------------ fenêtre diagnostic

    fn diagnostics_window(&mut self, ctx: &egui::Context) {
        if !self.show_diagnostics {
            return;
        }
        let mut open = self.show_diagnostics;
        egui::Window::new("Diagnostic & À propos")
            .open(&mut open)
            .default_width(600.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("DFW Audio Router v{}", env!("CARGO_PKG_VERSION")))
                            .size(15.0)
                            .strong(),
                    );
                    if small_chip(ui, "Vérifier les mises à jour", false, ACCENT).clicked() {
                        self.start_update_check();
                    }
                    if small_chip(ui, "Ouvrir GitHub Releases", false, MUTED).clicked() {
                        updater::open_url(updater::RELEASES_PAGE);
                    }
                });
                match &self.update_state {
                    UpdateCheckState::Idle => {}
                    UpdateCheckState::Checking => {
                        ui.label(RichText::new("Vérification en cours…").size(11.5).color(MUTED));
                    }
                    UpdateCheckState::Done(Ok(UpdateStatus::UpToDate { current })) => {
                        ui.label(RichText::new(format!("À jour (v{current}).")).size(11.5).color(OK));
                    }
                    UpdateCheckState::Done(Ok(UpdateStatus::Available { latest, url })) => {
                        let url_c = url.clone();
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("Nouvelle version disponible : {latest}")).size(11.5).color(WARN));
                            if small_chip(ui, "Télécharger", true, WARN).clicked() {
                                updater::open_url(&url_c);
                            }
                        });
                    }
                    UpdateCheckState::Done(Err(e)) => {
                        ui.label(RichText::new(format!("Vérification impossible : {e}")).size(11.0).color(DANGER));
                    }
                }
                if let Some(p) = logger::path() {
                    ui.label(RichText::new(format!("Fichier log : {}", p.display())).size(10.5).color(DIM));
                }
                ui.separator();
                ui.horizontal(|ui| {
                    section_label(ui, "Journal récent");
                    if small_chip(ui, "Copier", false, MUTED).clicked() {
                        ctx.copy_text(logger::export_text());
                    }
                });
                ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                    for line in logger::entries().iter().rev() {
                        ui.label(RichText::new(line).size(10.5).monospace().color(MUTED));
                    }
                });
            });
        self.show_diagnostics = open;
    }

    // ------------------------------------------------------------ toast

    fn toast_ui(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.toast else {
            return;
        };
        if t.at.elapsed() > Duration::from_secs(7) {
            self.toast = None;
            return;
        }
        let color = match t.kind {
            ToastKind::Info => ACCENT,
            ToastKind::Error => DANGER,
        };
        let text = t.text.clone();
        egui::Area::new(egui::Id::new("dfw_toast"))
            .anchor(Align2::RIGHT_BOTTOM, vec2(-18.0, -16.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgb(0x17, 0x1E, 0x29))
                    .stroke(Stroke::new(1.0_f32, alpha(color, 190)))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(480.0);
                        ui.horizontal(|ui| {
                            let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                            ui.painter().circle_filled(dot.center(), 4.0, color);
                            ui.add(Label::new(RichText::new(&text).size(12.0).color(TEXT)).wrap());
                        });
                    });
            });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_window_state(ctx);
        if self.quit_requested {
            return;
        }
        self.poll_background_events();
        if self.hidden {
            // Sauvegarde si le volume master a bougé (ex. molette fenêtre réduite),
            // sans demander de repaint périodique (CPU quasi nul).
            self.autosave_settings();
            return;
        }
        self.poll_foreground_events();
        self.top_bar(ctx);
        self.sidebar(ctx);
        self.main_area(ctx);
        self.diagnostics_window(ctx);
        self.toast_ui(ctx);
        self.autosave_settings();
        ctx.request_repaint_after(Duration::from_millis(40));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Ne jamais rappeler `current_settings()` après `engine.shutdown()`,
        // sinon `outputs` serait vide et écraserait `settings.json`.
        if !self.shutdown_done {
            self.save_if_dirty();
            self.shutdown_done = true;
        }
        let flag = self.master.sink_force_muted_flag();
        self.isolation.restore(&flag);
        self.hotplug = None;
        self.engine.shutdown();
        self.tray = None;
    }
}

fn make_icon() -> egui::IconData {
    egui::IconData {
        rgba: crate::icon::rgba(),
        width: crate::icon::SIZE,
        height: crate::icon::SIZE,
    }
}

pub fn run(start_minimized: bool) -> eframe::Result<()> {
    let saved = Settings::load().ok().flatten();
    let size = saved
        .as_ref()
        .and_then(|s| s.window_size)
        .unwrap_or([1200.0, 720.0]);
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(size)
        .with_min_inner_size([860.0, 560.0])
        .with_title("DFW Audio Router")
        .with_app_id("dfw-audio-router")
        .with_icon(make_icon());
    if let Some(pos) = saved.as_ref().and_then(|s| s.window_pos) {
        viewport = viewport.with_position(pos);
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: saved.as_ref().and_then(|s| s.window_pos).is_none(),
        ..Default::default()
    };
    eframe::run_native(
        "DFW Audio Router",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, start_minimized)))),
    )
}

#[allow(dead_code)]
fn _keep_pos2() -> egui::Pos2 {
    pos2(0.0, 0.0)
}

#[allow(dead_code)]
fn _keep_stroke_kind() -> StrokeKind {
    StrokeKind::Inside
}
