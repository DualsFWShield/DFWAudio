//! Interface graphique native (egui / eframe).

mod theme;
mod widgets;

use crate::audio::capture::CaptureTarget;
use crate::audio::devices::{enumerate_devices, DeviceInfo, Flow};
use crate::audio::output::{LatencyMode, OutputControl, StreamMode, MAX_GAIN};
use crate::audio::system_volume::MasterVolume;
use crate::autostart;
use crate::decoder::file_extension;
use crate::engine::{Engine, EngineEvent};
use crate::filter::{HPF_MAX_HZ, HPF_MIN_HZ, LPF_MAX_HZ, LPF_MIN_HZ};
use crate::hub::SourceMode;
use crate::settings::{OutputEntry, OutputSettings, Settings, SourceTab};
use crate::tray::{Tray, TrayAction};
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Label, Layout,
    Margin, RichText, ScrollArea, Sense, Stroke, StrokeKind, Ui,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use theme::*;
use widgets::*;

const AUDIO_EXTENSIONS: [&str; 8] = ["mp3", "wav", "flac", "ogg", "oga", "m4a", "aac", "mp4"];

struct DevicesResult {
    render: Result<Vec<DeviceInfo>, String>,
    capture: Result<Vec<DeviceInfo>, String>,
}

/// Délai d'inactivité avant d'écrire les réglages sur le disque (les curseurs
/// génèrent beaucoup de modifications par seconde).
const AUTOSAVE_DELAY: Duration = Duration::from_millis(700);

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

pub struct App {
    engine: Engine,
    render: Vec<DeviceInfo>,
    capture: Vec<DeviceInfo>,
    devices_tx: Sender<DevicesResult>,
    devices_rx: Receiver<DevicesResult>,
    devices_refreshing: bool,
    devices_last_request: Instant,
    devices_error: Option<String>,
    /// Ordre d'affichage des sorties actives.
    order: Vec<String>,
    selected: Option<String>,
    failed: Vec<FailedOutput>,
    source_tab: SourceTab,
    live_target: Option<CaptureTarget>,
    file_dialog: Option<Receiver<Option<PathBuf>>>,
    seek_drag: Option<f64>,
    seek_pending: Option<(u64, Instant)>,
    toast: Option<Toast>,
    /// Dernier niveau de crête lissé côté interface pour chaque sortie (cartes).
    smooth_peaks: HashMap<String, f32>,
    /// « Démarrer avec Windows » (valeur lue dans le registre au lancement).
    autostart: bool,
    /// Réglages lus sur le disque, à appliquer dès que les périphériques sont connus.
    pending_restore: Option<Settings>,
    /// Dernier instantané écrit sur le disque (ou confirmé identique).
    last_saved: Option<Settings>,
    /// Depuis quand les réglages courants diffèrent de `last_saved`.
    save_dirty_since: Option<Instant>,
    /// Volume master : atténuation appliquée à toutes les sorties (le curseur
    /// et les touches de volume clavier/potentiomètres le pilotent).
    master: MasterVolume,
    /// Icône de la zone de notification (menu Ouvrir / Quitter).
    tray: Option<Tray>,
    /// Fenêtre réduite en arrière-plan (zone de notification, le moteur continue).
    hidden: bool,
    /// Fermeture réelle demandée (menu « Quitter » de la zone de notification).
    quit_requested: bool,
    shutdown_done: bool,
    /// Handle Win32 de la fenêtre principale (0 si introuvable).
    main_hwnd: isize,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let (devices_tx, devices_rx) = unbounded();
        let mut engine = Engine::new();
        // Réglages généraux : appliqués tout de suite, ils ne dépendent d'aucun
        // périphérique. Les sorties et la capture, elles, attendent la première
        // énumération (voir `restore_settings`).
        let mut pending_restore = None;
        let mut live_target = None;
        let mut source_tab = SourceTab::File;
        let mut selected = None;
        match Settings::load() {
            Ok(Some(s)) => {
                engine.latency = s.latency;
                engine.stream_mode = s.stream_mode;
                engine
                    .file_loop
                    .store(s.file_loop, std::sync::atomic::Ordering::Relaxed);
                engine.set_live_gain_db(s.live_gain_db);
                live_target = s.live_target.clone();
                source_tab = s.source_tab;
                selected = s.selected.clone();
                pending_restore = Some(s);
            }
            Ok(None) => {}
            Err(e) => {
                // Fichier corrompu : on repart des réglages par défaut sans
                // l'écraser tout de suite (il sera réécrit à la prochaine modification).
                eprintln!("DFW Audio Router : {e}");
            }
        }
        let master_gain = engine.master_gain.clone();
        let mut app = Self {
            engine,
            render: Vec::new(),
            capture: Vec::new(),
            devices_tx,
            devices_rx,
            devices_refreshing: false,
            devices_last_request: Instant::now(),
            devices_error: None,
            order: Vec::new(),
            selected,
            failed: Vec::new(),
            source_tab,
            live_target,
            file_dialog: None,
            seek_drag: None,
            seek_pending: None,
            toast: None,
            smooth_peaks: HashMap::new(),
            autostart: autostart::is_enabled(),
            pending_restore,
            last_saved: None,
            save_dirty_since: None,
            master: MasterVolume::start(master_gain),
            tray: None,
            hidden: false,
            quit_requested: false,
            shutdown_done: false,
            main_hwnd: 0,
        };
        // Volume master enregistré : appliqué tout de suite (il ne dépend
        // d'aucun périphérique).
        if let Some(saved) = &app.pending_restore {
            app.master.set_volume(saved.master_volume);
            app.master.set_mute(saved.master_mute);
        }
        let main_hwnd = crate::tray::find_main_window();
        app.main_hwnd = main_hwnd;
        app.tray = Some(Tray::start(cc.egui_ctx.clone(), main_hwnd));
        app.request_devices(true);
        app
    }

    /// Enregistre tout de suite les réglages s'ils diffèrent de la dernière
    /// sauvegarde (utilisé avant de masquer la fenêtre et avant de quitter).
    fn save_if_dirty(&mut self) {
        if self.pending_restore.is_some() {
            return;
        }
        let snap = self.current_settings();
        if self.last_saved.as_ref() != Some(&snap) {
            self.write_settings(&snap);
        }
    }

    /// Zone de notification et fermeture : la croix masque la fenêtre dans la
    /// zone de notification (l'application et le moteur audio continuent), seul
    /// le menu « Quitter » de l'icône arrête réellement l'application.
    fn handle_window_state(&mut self, ctx: &egui::Context) {
        let mut show = false;
        let mut quit = false;
        if let Some(tray) = &self.tray {
            while let Some(action) = tray.try_recv() {
                match action {
                    TrayAction::Show => show = true,
                    TrayAction::Quit => quit = true,
                }
            }
        }
        if quit {
            self.quit_requested = true;
        }
        if self.quit_requested {
            if !self.shutdown_done {
                self.shutdown_done = true;
                // Dernière sauvegarde avant l'arrêt réel du moteur.
                self.save_if_dirty();
                self.engine.shutdown();
                // Retire l'icône de la zone de notification.
                self.tray = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        let minimized = ctx.input(|i| i.viewport().minimized);
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        let was_hidden = self.hidden;
        if show {
            // La fenêtre a déjà été restaurée par le thread de la zone de
            // notification ; on lui rend simplement le focus clavier.
            self.hidden = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        } else if was_hidden && minimized == Some(false) {
            // Fenêtre restaurée directement depuis la barre des tâches.
            self.hidden = false;
        } else if !was_hidden && minimized == Some(true) && !close_requested {
            // Réduction par le bouton natif : même mode arrière-plan que la
            // croix (l'interface cesse de se redessiner, CPU quasi nul) et
            // retrait de la barre des tâches (icône cachée uniquement).
            self.hidden = true;
            crate::tray::hide_from_taskbar(self.main_hwnd);
            self.save_if_dirty();
        }
        if close_requested && !self.hidden {
            // La croix réduit la fenêtre : l'application et le moteur audio
            // continuent en arrière-plan (zone de notification / barre des
            // tâches). Seul « Quitter » dans le menu de l'icône arrête l'app.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hidden = true;
            crate::tray::minimize_window(self.main_hwnd);
            // Aucun update tant que la fenêtre est réduite : on enregistre
            // tout de suite les derniers réglages modifiés.
            self.save_if_dirty();
        }
    }

    // ------------------------------------------------------------ utilitaires

    fn set_info(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Info,
            at: Instant::now(),
        });
    }

    fn set_error(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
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
            .unwrap_or_else(|| format!("Périphérique {}", id.chars().rev().take(8).collect::<String>()))
    }

    fn device_name(&self, id: &str) -> String {
        self.render
            .iter()
            .chain(self.capture.iter())
            .find(|d| d.id == id)
            .map(|d| d.short_name())
            .unwrap_or_else(|| {
                let tail: String = id.chars().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
                format!("Périphérique {tail}")
            })
    }

    fn request_devices(&mut self, force: bool) {
        if self.devices_refreshing && !force {
            return;
        }
        if self.devices_refreshing {
            return;
        }
        self.devices_refreshing = true;
        self.devices_last_request = Instant::now();
        let tx = self.devices_tx.clone();
        thread::spawn(move || {
            let render = enumerate_devices(Flow::Render);
            let capture = enumerate_devices(Flow::Capture);
            let _ = tx.send(DevicesResult { render, capture });
        });
    }

    fn poll_messages(&mut self, ctx: &egui::Context) {
        // --- Périphériques
        let mut results = Vec::new();
        while let Ok(r) = self.devices_rx.try_recv() {
            results.push(r);
        }
        let mut devices_ok = false;
        for r in results {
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
        }

        // --- Boîte de dialogue de fichier
        let mut picked: Option<PathBuf> = None;
        let mut dialog_done = false;
        if let Some(rx) = &self.file_dialog {
            match rx.try_recv() {
                Ok(res) => {
                    picked = res;
                    dialog_done = true;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => dialog_done = true,
            }
        }
        if dialog_done {
            self.file_dialog = None;
        }
        if let Some(path) = picked {
            self.open_file(path);
        }

        // --- Glisser-déposer
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(path) = dropped.into_iter().next() {
            self.open_file(path);
        }

        // --- Événements du moteur
        while let Ok(ev) = self.engine.events.try_recv() {
            match ev {
                EngineEvent::OutputStopped { id, error: Some(e) } => {
                    if let Some(ctl) = self.engine.take_stopped_output(&id) {
                        self.order.retain(|x| x != &id);
                        self.push_failed(id.clone(), ctl, e.clone());
                        self.selected = Some(id.clone());
                        self.set_error(format!("{} : {}", self.device_name(&id), e));
                    }
                }
                EngineEvent::OutputStopped { .. } => {}
                EngineEvent::FileEnded => {}
                EngineEvent::FileError(e) => {
                    self.engine.hub.reset(SourceMode::Idle, 0);
                    self.set_error(format!("Lecture du fichier : {e}"));
                }
                EngineEvent::CaptureStopped { error } => {
                    if let Some(e) = error {
                        self.engine.hub.reset(SourceMode::Idle, 0);
                        self.set_error(format!("Entrée live : {e}"));
                    }
                }
            }
        }

        // --- Rafraîchissement périodique des périphériques
        if !self.devices_refreshing
            && self.devices_last_request.elapsed() > Duration::from_secs(8)
        {
            self.request_devices(false);
        }
    }

    // ------------------------------------------------------------ réglages persistants

    /// Applique les réglages lus sur le disque au démarrage. Appelé une seule
    /// fois, dès que la liste des périphériques est disponible.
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
        if let Some(sel) = &saved.selected {
            if self.order.contains(sel) || self.failed.iter().any(|f| &f.id == sel) {
                self.selected = Some(sel.clone());
            }
        }
        if self.selected.is_none() {
            self.selected = self.order.first().cloned();
        }
        // Si la capture était active à la fermeture, on la relance : c'est ce
        // qui rend le démarrage avec Windows directement utile.
        if saved.capture_running {
            if let Some(target) = self.live_target.clone() {
                self.start_capture(target);
            }
        }
        if unavailable > 0 {
            let plural = if unavailable > 1 { "s" } else { "" };
            self.set_error(format!(
                "{unavailable} sortie{plural} enregistrée{plural} introuvable{plural} au démarrage : rebranchez le périphérique puis cliquez sur « Réessayer »."
            ));
        }
        self.last_saved = Some(saved);
    }

    /// Instantané de tous les réglages à sauvegarder.
    fn current_settings(&self) -> Settings {
        let mut outputs: Vec<OutputEntry> = Vec::new();
        for id in &self.order {
            if let Some(ctl) = self.engine.output_control(id) {
                outputs.push(OutputEntry {
                    device_id: id.clone(),
                    settings: OutputSettings::from_control(&ctl),
                });
            }
        }
        // Les sorties en échec gardent leurs réglages : on les sauvegarde aussi
        // pour pouvoir réessayer après un redémarrage.
        for f in &self.failed {
            outputs.push(OutputEntry {
                device_id: f.id.clone(),
                settings: OutputSettings::from_control(&f.control),
            });
        }
        Settings {
            latency: self.engine.latency,
            stream_mode: self.engine.stream_mode,
            file_loop: self.engine.file_loop.load(Ordering::Relaxed),
            live_gain_db: self.engine.live_gain_db(),
            outputs,
            live_target: self.live_target.clone(),
            capture_running: self.engine.capture_target().is_some(),
            source_tab: self.source_tab,
            selected: self.selected.clone(),
            master_volume: self.master.volume(),
            master_mute: self.master.is_muted(),
        }
    }

    /// Écrit les réglages dès qu'ils ont cessé de changer pendant `AUTOSAVE_DELAY`.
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
        // En cas d'échec on mémorise quand même l'instantané : inutile de
        // réessayer à chaque image, l'utilisateur est prévenu une fois.
        self.last_saved = Some(snap.clone());
        if let Err(e) = snap.save() {
            self.set_error(format!("Sauvegarde des réglages : {e}"));
        }
    }

    // ------------------------------------------------------------ actions

    fn add_output(&mut self, id: String) {
        if self.order.contains(&id) || self.failed.iter().any(|f| f.id == id) {
            self.selected = Some(id);
            return;
        }
        match self.engine.start_output(id.clone()) {
            Ok(_) => {
                self.order.push(id.clone());
                self.selected = Some(id.clone());
                self.smooth_peaks.remove(&id);
            }
            Err(e) => {
                if let Some(ctl) = self.engine.take_stopped_output(&id) {
                    self.push_failed(id.clone(), ctl, e.clone());
                    self.selected = Some(id.clone());
                }
                self.set_error(format!("{} : {}", self.device_name(&id), e));
            }
        }
    }

    fn remove_output(&mut self, id: &str) {
        self.engine.stop_output(id);
        self.order.retain(|x| x != id);
        self.smooth_peaks.remove(id);
        if self.selected.as_deref() == Some(id) {
            self.selected = self
                .order
                .first()
                .cloned()
                .or_else(|| self.failed.first().map(|f| f.id.clone()));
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
                self.selected = Some(id.to_string());
                self.set_info(format!("{} : sortie réactivée.", self.device_name(id)));
            }
            Err(e) => {
                if let Some(f) = self.failed.iter_mut().find(|f| f.id == id) {
                    f.error = e.clone();
                }
                self.set_error(format!("{} : {}", self.device_name(id), e));
            }
        }
    }

    fn remove_failed(&mut self, id: &str) {
        self.engine.discard_failed_output(id);
        self.failed.retain(|f| f.id != id);
        if self.selected.as_deref() == Some(id) {
            self.selected = self
                .order
                .first()
                .cloned()
                .or_else(|| self.failed.first().map(|f| f.id.clone()));
        }
    }

    fn open_file(&mut self, path: PathBuf) {
        self.seek_pending = None;
        self.seek_drag = None;
        match self.engine.play_file(&path) {
            Ok(()) => {
                self.source_tab = SourceTab::File;
            }
            Err(e) => self.set_error(format!("Lecture impossible : {e}")),
        }
    }

    fn pick_file(&mut self) {
        if self.file_dialog.is_some() {
            return;
        }
        let (tx, rx) = unbounded::<Option<PathBuf>>();
        self.file_dialog = Some(rx);
        thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Choisir un fichier audio")
                .add_filter("Fichiers audio", &AUDIO_EXTENSIONS)
                .pick_file();
            let _ = tx.send(picked);
        });
    }

    fn toggle_playback(&mut self) {
        if self.engine.is_decoder_running() {
            self.engine.toggle_pause();
        } else if let Some(path) = self.engine.file_path().map(|p| p.to_path_buf()) {
            self.seek_pending = None;
            self.seek_drag = None;
            if let Err(e) = self.engine.play_file(&path) {
                self.set_error(format!("Lecture impossible : {e}"));
            }
        }
    }

    fn stop_playback(&mut self) {
        self.engine.stop_file();
        self.seek_pending = None;
        self.seek_drag = None;
    }

    fn seek_to_fraction(&mut self, frac: f64) {
        let total = self.engine.hub.total_frames();
        if total == 0 {
            return;
        }
        let frame = (frac.clamp(0.0, 1.0) * total as f64) as u64;
        if self.engine.seek_frames(frame) {
            self.seek_pending = Some((frame, Instant::now()));
        }
    }

    fn default_live_target(&self) -> Option<CaptureTarget> {
        // Par défaut, « Tout le PC » : rien à configurer, et la capture suit
        // automatiquement la sortie par défaut de Windows.
        Some(CaptureTarget::System)
    }

    fn start_capture(&mut self, target: CaptureTarget) {
        match self.engine.start_capture(target.clone()) {
            Ok(()) => {
                self.source_tab = SourceTab::Live;
                self.live_target = Some(target);
                self.seek_pending = None;
                self.seek_drag = None;
            }
            Err(e) => self.set_error(format!("Entrée live : {e}")),
        }
    }

    fn stop_capture(&mut self) {
        self.engine.stop_capture();
        self.engine.hub.reset(SourceMode::Idle, 0);
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.source_tab != SourceTab::File || self.engine.file_path().is_none() {
            return;
        }
        if ctx.wants_keyboard_input() || ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        let (space, left, right) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
            )
        });
        if space {
            self.toggle_playback();
            ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Space);
            });
        }
        if left || right {
            let snap = self.engine.hub.snapshot();
            let delta = 5 * crate::hub::SAMPLE_RATE as i64;
            let target = snap.playhead_frame as i64 + if left { -delta } else { delta };
            let target = target.clamp(0, snap.total_frames as i64) as u64;
            if snap.total_frames > 0 {
                if self.engine.seek_frames(target) {
                    self.seek_pending = Some((target, Instant::now()));
                }
            }
        }
    }

    // ------------------------------------------------------------ barre supérieure

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(18, 11)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // Sous ce seuil, le sous-titre de marque passerait sous les
                    // contrôles de droite : on ne garde que le nom. En dessous de
                    // 800 px, on masque aussi les intitulés FLUX / LATENCE et on
                    // abrège « Basse latence » pour que tout tienne sur une ligne.
                    let full_width = ui.available_width();
                    let show_subtitle = full_width >= 980.0;
                    let compact = full_width < 800.0;
                    if compact {
                        ui.spacing_mut().item_spacing.x = 5.0;
                    }
                    logo(ui, 34.0);
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(RichText::new("DFW Audio Router").size(16.0).color(TEXT).strong());
                        if show_subtitle {
                            ui.label(
                                RichText::new("Multi-sorties · EQ · filtres · entrée virtuelle")
                                    .size(10.5)
                                    .color(DIM),
                            );
                        }
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let refresh = chip(ui, "Actualiser", false, MUTED)
                            .on_hover_text("Relancer la détection des périphériques audio.");
                        if refresh.clicked() {
                            self.request_devices(true);
                        }

                        // Latence
                        ui.add_space(if compact { 4.0 } else { 10.0 });
                        for (mode, label, short) in [
                            (LatencyMode::Safe, "Stable", "Stable"),
                            (LatencyMode::Balanced, "Équilibré", "Équilibré"),
                            (LatencyMode::Low, "Basse latence", "Basse"),
                        ] {
                            let active = self.engine.latency == mode;
                            let shown = if compact { short } else { label };
                            let r = chip(ui, shown, active, ACCENT)
                                .on_hover_text(mode.description());
                            if r.clicked() && !active {
                                if let Err(e) = self.engine.set_latency_mode(mode) {
                                    self.set_error(format!("Latence : {e}"));
                                }
                            }
                        }
                        if !compact {
                            ui.label(RichText::new("LATENCE").size(10.0).color(DIM).strong());
                        }

                        // Mode de flux
                        ui.add_space(if compact { 4.0 } else { 10.0 });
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
                        if !compact {
                            ui.label(RichText::new("FLUX").size(10.0).color(DIM).strong());
                        }
                    });
                });
            });
    }

    // ------------------------------------------------------------ colonne gauche

    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .exact_width(304.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(14, 14)),
            )
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.sidebar_content(ui);
                    });
            });
    }

    /// Volume master : atténue le gain (en dB) de toutes les sorties actives
    /// dans le moteur, sans toucher au volume Windows. Les touches de volume
    /// du clavier, les potentiomètres et le mélangeur Windows pilotent ce même
    /// volume master (le volume Windows est remis à sa valeur de départ).
    fn master_card(&mut self, ui: &mut Ui) {
        let available = self.master.available();
        let volume = self.master.volume();
        let muted = self.master.is_muted();
        let full_name = self.master.device_name();
        let device = match full_name.rfind(" (") {
            Some(p) if full_name.ends_with(')') && p > 0 => full_name[..p].to_string(),
            _ => full_name.clone(),
        };
        card(ACCENT, false).show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_label(ui, "Volume master");
            ui.add_space(1.0);
            ui.horizontal(|ui| {
                let big = if muted {
                    "Muet".to_string()
                } else {
                    format!("{:.0} %", (volume * 100.0).round())
                };
                ui.label(
                    RichText::new(big)
                        .size(23.0)
                        .color(if muted { DIM } else { TEXT })
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, if muted { "Réactiver" } else { "Muet" }, muted, WARN)
                        .on_hover_text(
                            "Coupe le son de toutes les sorties du routeur, sans couper le reste de Windows.",
                        )
                        .clicked()
                    {
                        self.master.toggle_mute();
                    }
                });
            });
            let w = ui.available_width();
            let mut v = volume;
            ui.add_enabled_ui(available, |ui| {
                slider(ui, &mut v, SliderSpec::linear(0.0, 1.0, 1.0), ACCENT, w, 28.0);
            });
            if available && (v - volume).abs() > 1e-4 {
                self.master.set_volume(v);
            }
            ui.add_space(1.0);
            let hint = if available {
                format!(
                    "Atténue toutes les sorties actives, sans baisser le volume Windows. Les touches de volume, potentiomètres et le mélangeur Windows (repère : {device}) règlent ce volume master. Chaque sortie garde son propre volume ci-dessous."
                )
            } else {
                "Atténue toutes les sorties actives, sans baisser le volume Windows. Aucune sortie de lecture par défaut détectée pour suivre les touches de volume.".to_string()
            };
            ui.add(Label::new(RichText::new(hint).size(10.5).color(DIM)).wrap());
        });
        ui.add_space(10.0);
    }

    fn sidebar_content(&mut self, ui: &mut Ui) {
        self.master_card(ui);
        section_label(ui, &format!("Sorties actives · {}", self.order.len()));
        ui.add_space(2.0);

        if self.order.is_empty() && self.failed.is_empty() {
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(14)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Aucune sortie active.")
                            .size(12.5)
                            .color(MUTED)
                            .strong(),
                    );
                    ui.label(
                        RichText::new("Ajoutez une ou plusieurs sorties ci-dessous : le même son sera lu sur toutes, avec des réglages indépendants.")
                            .size(11.0)
                            .color(DIM),
                    );
                });
            ui.add_space(4.0);
        }

        let ids = self.order.clone();
        for id in ids {
            let Some(ctl) = self.engine.output_control(&id) else {
                continue;
            };
            let selected = self.selected.as_deref() == Some(id.as_str());
            let accent = accent_for(&id);
            let name = self.device_name(&id);
            let full = self.device_full_name(&id);
            let mut clicked = false;
            let mut remove = false;

            let resp = card(accent, selected)
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.5, accent);
                        let name_w = (ui.available_width() - 26.0 - 10.0).max(60.0);
                        ui.allocate_ui_with_layout(
                            vec2(name_w, 24.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let r = ui.add(
                                    Label::new(RichText::new(&name).size(13.0).color(TEXT).strong())
                                        .truncate()
                                        .sense(Sense::click()),
                                );
                                let r = r
                                    .on_hover_text(format!("{full}\nCliquez pour régler cette sortie."))
                                    .on_hover_cursor(CursorIcon::PointingHand);
                                if r.clicked() {
                                    clicked = true;
                                }
                            },
                        );
                        if icon_button(ui, "×", DIM)
                            .on_hover_text("Retirer cette sortie")
                            .clicked()
                        {
                            remove = true;
                        }
                    });

                    let info_txt = match ctl.info() {
                        Some(i) => format!(
                            "{} · {} · période {}",
                            i.mode_label,
                            i.format_label,
                            fmt_ms(i.period_ms())
                        ),
                        None => "Démarrage du flux…".to_string(),
                    };
                    ui.label(RichText::new(info_txt).size(10.5).color(DIM));

                    let avail = ui.available_width();
                    let gain = ctl.gain();
                    let muted = ctl.mute();
                    let val_txt = if muted { "muet".to_string() } else { fmt_gain(gain) };
                    let value_w = 64.0;
                    ui.horizontal(|ui| {
                        let mut g = gain;
                        slider(
                            ui,
                            &mut g,
                            SliderSpec::linear(0.0, MAX_GAIN, 1.0),
                            accent,
                            avail - value_w - 8.0,
                            24.0,
                        );
                        if (g - gain).abs() > 1e-6 {
                            ctl.set_gain(g);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(val_txt)
                                    .size(11.0)
                                    .color(if muted { WARN } else { MUTED })
                                    .monospace(),
                            );
                        });
                    });

                    let peak = self
                        .smooth_peaks
                        .entry(id.clone())
                        .or_insert(0.0);
                    let live = ctl.peak();
                    *peak = if live >= *peak { live } else { *peak * 0.86 };
                    mini_meter(ui, *peak, accent, avail, 3.0);
                });
            let _ = resp;

            if remove {
                self.remove_output(&id);
            } else if clicked {
                self.selected = Some(id);
            }
            ui.add_space(2.0);
        }

        // Sorties en échec
        if !self.failed.is_empty() {
            ui.add_space(6.0);
            section_label(ui, "À réessayer");
            ui.add_space(2.0);
            let failed_ids: Vec<String> = self.failed.iter().map(|f| f.id.clone()).collect();
            for id in failed_ids {
                let Some(f) = self.failed.iter().find(|f| f.id == id) else {
                    continue;
                };
                let name = self.device_name(&id);
                let err = f.error.clone();
                let mut retry = false;
                let mut drop_it = false;
                Frame::new()
                    .fill(alpha(DANGER, 14))
                    .stroke(Stroke::new(1.0_f32, alpha(DANGER, 120)))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(12)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(&name)
                                .size(12.5)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.add(
                            Label::new(RichText::new(&err).size(10.5).color(lighten(DANGER, 0.15)))
                                .wrap(),
                        );
                        ui.add_space(2.0);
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

        ui.add_space(10.0);
        let available: Vec<DeviceInfo> = self
            .render
            .iter()
            .filter(|d| !self.order.contains(&d.id) && !self.failed.iter().any(|f| f.id == d.id))
            .cloned()
            .collect();
        section_label(ui, &format!("Ajouter une sortie · {}", available.len()));
        ui.add_space(2.0);

        if available.is_empty() {
            ui.label(
                RichText::new("Toutes les sorties détectées sont déjà actives.")
                    .size(11.5)
                    .color(DIM),
            );
        }

        let mut to_add: Option<String> = None;
        for dev in &available {
            let selected_other = self.selected.is_some();
            let _ = selected_other;
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let text_w = (ui.available_width() - 34.0 - 8.0).max(80.0);
                        ui.allocate_ui_with_layout(
                            vec2(text_w, 40.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.add(
                                    Label::new(
                                        RichText::new(dev.short_name()).size(12.5).color(TEXT),
                                    )
                                    .truncate()
                                    .sense(Sense::hover()),
                                )
                                .on_hover_text(&dev.name);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    let mut fmt = dev.format_label();
                                    if let Some(f) = dev.format {
                                        fmt = crate::audio::format::format_khz(f.sample_rate) + " kHz";
                                    }
                                    ui.label(RichText::new(fmt).size(10.5).color(DIM));
                                    if dev.is_virtual {
                                        badge(ui, "virtuel", VIOLET);
                                    }
                                    if dev.is_default {
                                        badge(ui, "défaut", ACCENT);
                                    }
                                });
                            },
                        );
                        if icon_button(ui, "+", ACCENT)
                            .on_hover_text("Activer cette sortie")
                            .clicked()
                        {
                            to_add = Some(dev.id.clone());
                        }
                    });
                });
            ui.add_space(2.0);
        }
        if let Some(id) = to_add {
            self.add_output(id);
        }

        ui.add_space(10.0);
        section_label(ui, "Lancement");
        ui.add_space(2.0);
        let mut toggle_autostart = false;
        Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if switch(ui, self.autostart, ACCENT).clicked() {
                        toggle_autostart = true;
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new("Démarrer avec Windows").size(12.5).color(TEXT));
                        ui.add(
                            Label::new(
                                RichText::new("Ouvre l'application à l'ouverture de session et restaure les réglages. La croix réduit ensuite la fenêtre en arrière-plan.")
                                    .size(10.5)
                                    .color(DIM),
                            )
                            .wrap(),
                        );
                    });
                });
            });
        if toggle_autostart {
            self.toggle_autostart();
        }

        ui.add_space(8.0);
        ui.label(
            RichText::new("Les réglages sont appliqués en direct et sauvegardés automatiquement.")
                .size(10.5)
                .color(DIM),
        );
        ui.add_space(2.0);
        ui.add(
            Label::new(
                RichText::new("La croix réduit la fenêtre : le son continue en arrière-plan. Clic sur l'icône de la zone de notification pour rouvrir, clic droit › Quitter pour arrêter l'application.")
                    .size(10.5)
                    .color(DIM),
            )
            .wrap(),
        );
    }

    fn toggle_autostart(&mut self) {
        let want = !self.autostart;
        match autostart::set(want) {
            Ok(()) => {
                self.autostart = autostart::is_enabled();
                if self.autostart {
                    self.set_info(
                        "Démarrage avec Windows activé : DFW Audio Router s'ouvrira à chaque ouverture de session.",
                    );
                } else {
                    self.set_info("Démarrage avec Windows désactivé.");
                }
            }
            Err(e) => {
                self.autostart = autostart::is_enabled();
                self.set_error(format!("Démarrage avec Windows : {e}"));
            }
        }
    }

    // ------------------------------------------------------------ zone principale

    fn main_area(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let selected = self.selected.clone();
                        if let Some(id) = selected {
                            if self.order.contains(&id) && self.engine.has_output(&id) {
                                self.detail_view(ui, &id);
                            } else if self.failed.iter().any(|f| f.id == id) {
                                self.failed_view(ui, &id);
                            } else {
                                self.welcome_view(ui);
                            }
                        } else {
                            self.welcome_view(ui);
                        }
                    });
            });
    }

    fn welcome_view(&mut self, ui: &mut Ui) {
        // --- Héro
        card(ACCENT, true)
            .inner_margin(24)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Votre son, sur toutes les sorties à la fois.")
                                .size(26.0)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("DFW Audio Router diffuse une même source vers plusieurs enceintes, casques ou câbles virtuels, avec un volume, un égaliseur et des filtres propres à chaque sortie. Moteur natif WASAPI, sans navigateur ni dépendance externe.")
                                .size(13.0)
                                .color(MUTED),
                        );
                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            badge(ui, "Multi-sorties simultanées", ACCENT);
                            badge(ui, "EQ 3 bandes par sortie", VIOLET);
                            badge(ui, "Passe-haut & passe-bas", WARN);
                            badge(ui, "Entrée virtuelle & loopback", OK);
                            badge(ui, "Latence WASAPI maîtrisée", ACCENT);
                        });
                    });
                });
            });

        ui.add_space(12.0);

        // --- Étapes
        let steps: [(&str, &str, &str); 3] = [
            (
                "1",
                "Ajoutez vos sorties",
                "Dans la colonne de gauche, cliquez sur + devant chaque enceinte, casque ou câble virtuel. Elles reçoivent toutes le même flux.",
            ),
            (
                "2",
                "Choisissez une source",
                "Fichier audio (glisser-déposer accepté) ou entrée live / virtuelle : le son est diffusé immédiatement sur les sorties actives.",
            ),
            (
                "3",
                "Réglez chaque sortie",
                "Volume, EQ, passe-haut, passe-bas, décalage et polarité s'appliquent en direct, indépendamment pour chaque sortie.",
            ),
        ];
        fn step_card(ui: &mut Ui, i: usize, num: &str, title: &str, body: &str) {
            card(PALETTE[i % PALETTE.len()], false)
                .inner_margin(16)
                .show(ui, |ui| {
                    ui.set_min_height(112.0);
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 12.0, alpha(PALETTE[i], 46));
                        ui.painter().text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            num,
                            FontId::proportional(12.5),
                            lighten(PALETTE[i], 0.3),
                        );
                        ui.label(RichText::new(title).size(14.0).color(TEXT).strong());
                    });
                    ui.add_space(2.0);
                    ui.add(Label::new(RichText::new(body).size(11.5).color(MUTED)).wrap());
                });
        }
        if ui.available_width() >= 560.0 {
            ui.columns(3, |cols| {
                for (i, (num, title, body)) in steps.iter().enumerate() {
                    step_card(&mut cols[i], i, num, title, body);
                }
            });
        } else {
            // Fenêtre étroite : les trois étapes s'empilent au lieu de s'écraser.
            for (i, (num, title, body)) in steps.iter().enumerate() {
                if i > 0 {
                    ui.add_space(8.0);
                }
                step_card(ui, i, num, title, body);
            }
        }

        ui.add_space(12.0);

        // --- Entrée virtuelle
        card(OK, false).inner_margin(18).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Entrée virtuelle & loopback").size(15.0).color(TEXT).strong());
                badge(ui, "sans pilote supplémentaire", OK);
            });
            ui.add_space(2.0);
            ui.add(
                Label::new(
                    RichText::new("Une entrée virtuelle se choisit dans l'onglet « Entrée live » d'une sortie : sélectionnez un bus ou câble virtuel, envoyez-y le son d'une autre application, et DFW Audio Router le récupère pour le diffuser sur toutes vos sorties. Le « loopback » capte directement ce que joue une sortie, sans câble. Windows n'autorise pas une application ordinaire à créer un pilote audio noyau : l'application utilise donc les entrées virtuelles déjà installées sur le PC (Voicemeeter, Patchd, VB-Cable, etc.), listées ci-dessous.")
                        .size(12.0)
                        .color(MUTED),
                )
                .wrap(),
            );
            ui.add_space(8.0);

            let virt_out: Vec<&DeviceInfo> = self.render.iter().filter(|d| d.is_virtual).collect();
            let virt_in: Vec<&DeviceInfo> = self.capture.iter().filter(|d| d.is_virtual).collect();
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Sorties virtuelles :").size(11.5).color(DIM));
                if virt_out.is_empty() {
                    ui.label(RichText::new("aucune détectée").size(11.5).color(DIM));
                }
                for d in &virt_out {
                    badge(ui, d.short_name(), VIOLET);
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Entrées virtuelles :").size(11.5).color(DIM));
                if virt_in.is_empty() {
                    ui.label(RichText::new("aucune détectée").size(11.5).color(DIM));
                }
                for d in &virt_in {
                    badge(ui, d.short_name(), OK);
                }
            });
            if self.capture.iter().all(|d| !d.is_virtual) {
                ui.add_space(4.0);
                ui.add(
                    Label::new(
                        RichText::new("Aucune entrée virtuelle détectée : installez un pilote de câble audio virtuel, puis cliquez sur « Actualiser ». Le loopback d'une sortie reste disponible dans tous les cas.")
                            .size(11.0)
                            .color(WARN),
                    )
                    .wrap(),
                );
            }
        });

        ui.add_space(12.0);

        // --- Latence
        card(WARN, false).inner_margin(18).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Latence & légèreté").size(15.0).color(TEXT).strong());
            ui.add_space(2.0);
            ui.add(
                Label::new(
                    RichText::new(format!(
                        "Moteur actuel : {} en mode {}. Chaque sortie affiche sa période WASAPI, son tampon et la marge du moteur ({} ms ici). La latence totale d'une sortie vaut environ marge + tampon de sortie. Le mode « Basse latence » utilise la période minimale du périphérique (IAudioClient3 en partagé, période minimale en exclusif) ; « Stable » élargit les marges en cas de charge CPU. Tout le traitement (EQ, filtres, volume, mélange) s'exécute en f32 natif, dans un seul thread par sortie.",
                        self.engine.latency.label(),
                        self.engine.stream_mode.label(),
                        self.engine.latency.target_frames() * 1000 / crate::hub::SAMPLE_RATE as usize,
                    ))
                    .size(12.0)
                    .color(MUTED),
                )
                .wrap(),
            );
        });
    }

    fn failed_view(&mut self, ui: &mut Ui, id: &str) {
        let Some(f) = self.failed.iter().find(|f| f.id == id) else {
            return;
        };
        let name = self.device_name(id);
        let full = self.device_full_name(id);
        let error = f.error.clone();
        let mut retry = false;
        let mut drop_it = false;
        card(DANGER, true).inner_margin(20).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(&name).size(22.0).color(TEXT).strong());
            ui.label(RichText::new(&full).size(11.5).color(DIM));
            ui.add_space(6.0);
            ui.add(
                Label::new(
                    RichText::new(format!("Cette sortie n'a pas pu démarrer ou s'est interrompue :\n{error}"))
                        .size(13.0)
                        .color(lighten(DANGER, 0.15)),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            ui.add(
                Label::new(
                    RichText::new("Vos réglages (volume, EQ, filtres) sont conservés : rebranchez le périphérique ou revenez en mode partagé, puis réessayez.")
                        .size(12.0)
                        .color(MUTED),
                )
                .wrap(),
            );
            ui.add_space(8.0);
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
        let name = self.device_name(id);
        let full = self.device_full_name(id);
        let mut remove_requested = false;

        // ---------------------------------------------------------- En-tête
        ui.horizontal_wrapped(|ui| {
            let (dot, _) = ui.allocate_exact_size(vec2(14.0, 24.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 6.0, accent);
            ui.label(RichText::new(&name).size(22.0).color(TEXT).strong());
            if let Some(info) = ctl.info() {
                badge(ui, info.mode_label.clone(), accent);
                badge(ui, "48 kHz · stéréo f32", MUTED);
            } else {
                badge(ui, "démarrage…", WARN);
            }
        });
        ui.label(RichText::new(&full).size(11.5).color(DIM));
        if let Some(info) = ctl.info() {
            ui.label(
                RichText::new(format!(
                    "Période WASAPI {} · tampon de sortie {} · marge moteur {} · {} sortie{} active{}",
                    fmt_ms(info.period_ms()),
                    fmt_ms(info.buffer_ms()),
                    fmt_ms(info.target_lag_ms),
                    self.order.len(),
                    if self.order.len() > 1 { "s" } else { "" },
                    if self.order.len() > 1 { "s" } else { "" },
                ))
                .size(11.5)
                .color(DIM),
            );
        }
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            let mute = ctl.mute();
            if small_chip(ui, if mute { "Muet : activé" } else { "Muet" }, mute, WARN)
                .on_hover_text("Coupe cette sortie sans toucher aux autres : le flux continue d'être diffusé.")
                .clicked()
            {
                ctl.set_mute(!mute);
            }
            let invert = ctl.invert();
            if small_chip(ui, "Inverser la phase", invert, VIOLET)
                .on_hover_text("Inverse la polarité (180°) pour corriger une annulation de graves entre deux enceintes.")
                .clicked()
            {
                ctl.set_invert(!invert);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if small_chip(ui, "Retirer cette sortie", false, DANGER)
                    .on_hover_text("Désactive cette sortie. Les autres ne sont pas affectées.")
                    .clicked()
                {
                    remove_requested = true;
                }
            });
        });

        ui.add_space(10.0);

        // ---------------------------------------------------------- Volume & niveau
        card(accent, false).show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_label(ui, "Volume de cette sortie");
            ui.add_space(1.0);
            let gain = ctl.gain();
            let muted = ctl.mute();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if muted { "−∞ dB".to_string() } else { fmt_gain(gain) })
                        .size(23.0)
                        .color(if muted { DIM } else { TEXT })
                        .strong(),
                );
                ui.label(
                    RichText::new(format!("{:.0} % · 0 à 150 %", gain * 100.0))
                        .size(11.5)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, if muted { "Réactiver" } else { "Muet" }, muted, WARN).clicked() {
                        ctl.set_mute(!muted);
                    }
                });
            });
            let w = ui.available_width();
            let mut g = ctl.gain();
            slider(
                ui,
                &mut g,
                SliderSpec::linear(0.0, MAX_GAIN, 1.0),
                accent,
                w,
                28.0,
            );
            if (g - gain).abs() > 1e-6 {
                ctl.set_gain(g);
            }
            ui.add_space(4.0);
            peak_meter(ui, ctl.peak(), accent, 14.0);
            ui.add_space(2.0);
            ui.label(
                RichText::new("Niveau mesuré après volume, EQ et filtres. Double-clic sur un curseur : valeur par défaut.")
                    .size(10.5)
                    .color(DIM),
            );
        });

        ui.add_space(12.0);

        // ---------------------------------------------------------- Source
        card(accent, false).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                section_label(ui, "Source diffusée sur les sorties actives");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if chip(ui, "Entrée live", self.source_tab == SourceTab::Live, accent).clicked() {
                        self.source_tab = SourceTab::Live;
                    }
                    if chip(ui, "Fichier", self.source_tab == SourceTab::File, accent).clicked() {
                        self.source_tab = SourceTab::File;
                    }
                });
            });
            ui.add_space(4.0);
            match self.source_tab {
                SourceTab::File => self.file_source_ui(ui, accent),
                SourceTab::Live => self.live_source_ui(ui, accent),
            }
        });

        ui.add_space(12.0);

        // ---------------------------------------------------------- Traitement
        card(accent, false).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                section_label(ui, "Égaliseur & filtres de cette sortie");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, "Réinitialiser", false, MUTED)
                        .on_hover_text("Remet EQ, filtres, décalage et polarité à zéro (volume et mute conservés).")
                        .clicked()
                    {
                        ctl.reset_processing();
                    }
                });
            });
            ui.add_space(2.0);

            // --- EQ 3 bandes
            ui.horizontal(|ui| {
                ui.label(RichText::new("Égaliseur 3 bandes").size(13.0).color(TEXT).strong());
                let eq_enabled = ctl.eq_enabled();
                if switch(ui, eq_enabled, accent).clicked() {
                    ctl.set_eq_enabled(!eq_enabled);
                }
                let eq_enabled = ctl.eq_enabled();
                ui.label(
                    RichText::new(if eq_enabled { "Actif" } else { "Désactivé" })
                        .size(11.5)
                        .color(if eq_enabled { accent } else { DIM }),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, "À plat", false, MUTED)
                        .on_hover_text("Remet les trois bandes à 0 dB.")
                        .clicked()
                    {
                        ctl.set_low_gain_db(0.0);
                        ctl.set_mid_gain_db(0.0);
                        ctl.set_high_gain_db(0.0);
                    }
                });
            });
            ui.add_space(4.0);
            eq_graph(ui, &ctl.chain_params(), accent, 204.0);
            ui.add_space(6.0);

            let eq_on = ctl.eq_enabled();
            ui.add_enabled_ui(eq_on, |ui| {
                let low = ctl.low_gain_db();
                Self::band_row(ui, "Grave", "120 Hz · shelf", low, |v| ctl.set_low_gain_db(v), accent);
                let mid = ctl.mid_gain_db();
                Self::band_row(ui, "Médium", "1 kHz · cloche", mid, |v| ctl.set_mid_gain_db(v), accent);
                let high = ctl.high_gain_db();
                Self::band_row(ui, "Aigu", "8 kHz · shelf", high, |v| ctl.set_high_gain_db(v), accent);
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);

            // --- Filtres passe-haut / passe-bas
            let avail = ui.available_width();
            let label_col = 138.0;
            let value_col = 70.0;
            let slider_w = (avail - 34.0 - 8.0 - label_col - 8.0 - value_col - 8.0).max(90.0);

            // Passe-haut
            ui.horizontal(|ui| {
                let on = ctl.hpf_enabled();
                if switch(ui, on, WARN).clicked() {
                    ctl.set_hpf_enabled(!on);
                }
                let on = ctl.hpf_enabled();
                ui.allocate_ui_with_layout(
                    vec2(label_col, 26.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new("Passe-haut")
                                .size(12.5)
                                .color(if on { TEXT } else { MUTED })
                                .strong(),
                        );
                        ui.label(RichText::new("20 Hz – 2 kHz").size(10.0).color(DIM));
                    },
                );
                let mut hz = ctl.hpf_hz();
                ui.add_enabled_ui(on, |ui| {
                    slider(
                        ui,
                        &mut hz,
                        SliderSpec::log(HPF_MIN_HZ, HPF_MAX_HZ, 80.0),
                        WARN,
                        slider_w,
                        26.0,
                    );
                });
                if (hz - ctl.hpf_hz()).abs() > 1e-3 {
                    ctl.set_hpf_hz(hz);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(fmt_hz(ctl.hpf_hz()))
                            .size(12.0)
                            .color(if on { lighten(WARN, 0.2) } else { DIM })
                            .monospace(),
                    );
                });
            });

            // Passe-bas
            ui.horizontal(|ui| {
                let on = ctl.lpf_enabled();
                if switch(ui, on, VIOLET).clicked() {
                    ctl.set_lpf_enabled(!on);
                }
                let on = ctl.lpf_enabled();
                ui.allocate_ui_with_layout(
                    vec2(label_col, 26.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new("Passe-bas")
                                .size(12.5)
                                .color(if on { TEXT } else { MUTED })
                                .strong(),
                        );
                        ui.label(RichText::new("2 kHz – 20 kHz").size(10.0).color(DIM));
                    },
                );
                let mut hz = ctl.lpf_hz();
                ui.add_enabled_ui(on, |ui| {
                    slider(
                        ui,
                        &mut hz,
                        SliderSpec::log(LPF_MIN_HZ, LPF_MAX_HZ, 16_000.0),
                        VIOLET,
                        slider_w,
                        26.0,
                    );
                });
                if (hz - ctl.lpf_hz()).abs() > 1e-3 {
                    ctl.set_lpf_hz(hz);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(fmt_hz(ctl.lpf_hz()))
                            .size(12.0)
                            .color(if on { lighten(VIOLET, 0.25) } else { DIM })
                            .monospace(),
                    );
                });
            });

            // Décalage
            ui.horizontal(|ui| {
                ui.add_space(34.0 + 8.0);
                ui.allocate_ui_with_layout(
                    vec2(label_col, 26.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let delay = ctl.delay_ms();
                        ui.label(
                            RichText::new("Décalage")
                                .size(12.5)
                                .color(if delay > 0.05 { TEXT } else { MUTED })
                                .strong(),
                        );
                        ui.label(RichText::new("0 – 200 ms").size(10.0).color(DIM));
                    },
                );
                let mut ms = ctl.delay_ms();
                slider(
                    ui,
                    &mut ms,
                    SliderSpec::linear(0.0, crate::audio::output::MAX_DELAY_MS, 0.0),
                    accent,
                    slider_w,
                    26.0,
                );
                if (ms - ctl.delay_ms()).abs() > 1e-3 {
                    ctl.set_delay_ms(ms);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(fmt_ms(ctl.delay_ms()))
                            .size(12.0)
                            .color(if ctl.delay_ms() > 0.05 { TEXT } else { DIM })
                            .monospace(),
                    );
                });
            });

            ui.add_space(2.0);
            ui.label(
                RichText::new("Le décalage retarde cette sortie pour aligner des enceintes dispersées (il ajoute autant de latence). Double-clic sur un curseur : valeur par défaut.")
                    .size(10.5)
                    .color(DIM),
            );
        });

        ui.add_space(6.0);
        ui.label(
            RichText::new("Tous les réglages sont appliqués en direct, sans redémarrer le flux ni interrompre les autres sorties.")
                .size(10.5)
                .color(DIM),
        );

        if remove_requested {
            self.remove_output(id);
        }
    }

    fn band_row(
        ui: &mut Ui,
        label: &str,
        sub: &str,
        value: f32,
        set: impl FnOnce(f32),
        accent: Color32,
    ) {
        let avail = ui.available_width();
        let label_w = 190.0;
        let value_w = 66.0;
        let slider_w = (avail - label_w - value_w - 16.0).max(90.0);
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                vec2(label_w, 26.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(RichText::new(label).size(12.5).color(TEXT).strong());
                    ui.label(RichText::new(sub).size(10.5).color(DIM));
                },
            );
            let mut v = value;
            slider(
                ui,
                &mut v,
                SliderSpec::linear(-12.0, 12.0, 0.0),
                accent,
                slider_w,
                26.0,
            );
            if (v - value).abs() > 1e-5 {
                set(v);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(fmt_db(v))
                        .size(12.0)
                        .color(if v.abs() > 0.05 { TEXT } else { DIM })
                        .monospace(),
                );
            });
        });
    }

    // ------------------------------------------------------------ source : fichier

    fn file_source_ui(&mut self, ui: &mut Ui, accent: Color32) {
        let path = self.engine.file_path().map(|p| p.to_path_buf());
        let snap = self.engine.hub.snapshot();
        let running = self.engine.is_decoder_running();
        let mut open_requested = false;

        match path {
            None => {
                Frame::new()
                    .fill(Color32::from_rgb(0x0B, 0x0F, 0x15))
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(18, 22))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("Lisez un fichier audio sur toutes les sorties actives")
                                    .size(14.0)
                                    .color(TEXT)
                                    .strong(),
                            );
                            ui.label(
                                RichText::new("MP3 · WAV · FLAC · OGG Vorbis · AAC / M4A — glissez-déposez un fichier ici ou")
                                    .size(11.5)
                                    .color(DIM),
                            );
                            ui.add_space(6.0);
                            if self.file_dialog.is_some() {
                                ui.add_enabled(
                                    false,
                                    egui::Button::new(RichText::new("Fenêtre de sélection ouverte…").size(13.0))
                                        .corner_radius(CornerRadius::same(10))
                                        .min_size(vec2(0.0, 34.0)),
                                );
                            } else if widgets::chip(ui, "Ouvrir un fichier…", true, accent).clicked() {
                                open_requested = true;
                            }
                        });
                    });
            }
            Some(p) => {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| p.display().to_string());
                let ext = file_extension(&p);
                let total = snap.total_frames.max(1);

                // Position affichée : glissement > déplacement en attente > position réelle.
                let now = Instant::now();
                if let Some((_, t)) = self.seek_pending {
                    if now.duration_since(t) > Duration::from_millis(600) {
                        self.seek_pending = None;
                    }
                }
                if let Some((f, _)) = self.seek_pending {
                    let delta = snap.playback_frame as i64 - f as i64;
                    if delta.abs() < 4_800 {
                        self.seek_pending = None;
                    }
                }
                let base_frame = self
                    .seek_pending
                    .map(|(f, _)| f)
                    .unwrap_or(snap.playback_frame);
                let frac = match self.seek_drag {
                    Some(f) => f,
                    None => (base_frame as f64 / total as f64).clamp(0.0, 1.0),
                };

                // Ligne 1 : nom du fichier
                ui.horizontal(|ui| {
                    badge(ui, ext, accent);
                    let buttons_w = 18.0;
                    let name_w = (ui.available_width() - buttons_w - 100.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        vec2(name_w, 24.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                Label::new(RichText::new(&name).size(14.0).color(TEXT).strong())
                                    .truncate()
                                    .sense(Sense::hover()),
                            )
                            .on_hover_text(p.display().to_string());
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.file_dialog.is_some() {
                            ui.label(RichText::new("sélection…").size(11.0).color(DIM));
                        } else if small_chip(ui, "Changer…", false, MUTED).clicked() {
                            open_requested = true;
                        }
                    });
                });

                // Ligne 2 : barre de progression
                let (_, preview, commit) = seek_bar(ui, frac, accent, 24.0);
                if let Some(p) = preview {
                    self.seek_drag = Some(p);
                }
                if let Some(c) = commit {
                    self.seek_drag = None;
                    self.seek_to_fraction(c);
                } else if self.seek_drag.is_some()
                    && !ui.input(|i| i.pointer.primary_down())
                {
                    self.seek_drag = None;
                }

                // Ligne 3 : temps + état
                let cur = (frac * total as f64) as u64;
                let ended = snap.eof && !running;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(fmt_time(cur))
                            .size(11.5)
                            .color(MUTED)
                            .monospace(),
                    );
                    ui.label(RichText::new("/").size(11.5).color(DIM));
                    ui.label(
                        RichText::new(fmt_time(snap.total_frames))
                            .size(11.5)
                            .color(DIM)
                            .monospace(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (status, color) = if snap.paused {
                            ("En pause", WARN)
                        } else if ended {
                            ("Lecture terminée", DIM)
                        } else if running {
                            ("Lecture en cours", accent)
                        } else {
                            ("Prêt", DIM)
                        };
                        let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 3.0, color);
                        ui.label(RichText::new(status).size(11.5).color(color));
                    });
                });

                ui.add_space(4.0);

                // Ligne 4 : transport
                let primary_label = if !running {
                    if ended {
                        "Rejouer"
                    } else {
                        "Lecture"
                    }
                } else if snap.paused {
                    "Lecture"
                } else {
                    "Pause"
                };
                ui.horizontal(|ui| {
                    let btn = egui::Button::new(
                        RichText::new(primary_label)
                            .size(13.5)
                            .color(Color32::from_rgb(0x06, 0x10, 0x14))
                            .strong(),
                    )
                    .fill(accent)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(10))
                    .min_size(vec2(104.0, 34.0));
                    if ui.add(btn).clicked() {
                        self.toggle_playback();
                    }
                    if chip(ui, "Stop", false, MUTED)
                        .on_hover_text("Arrête la lecture et décharge le fichier.")
                        .clicked()
                    {
                        self.stop_playback();
                    }
                    let looping = self.engine.file_loop.load(Ordering::Relaxed);
                    if chip(ui, if looping { "Boucle : oui" } else { "Boucle" }, looping, accent)
                        .on_hover_text("Relance la lecture depuis le début à la fin du fichier.")
                        .clicked()
                    {
                        self.engine.file_loop.store(!looping, Ordering::Relaxed);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("Espace : lecture/pause · ← → : ±5 s")
                                .size(10.5)
                                .color(DIM),
                        );
                    });
                });
            }
        }

        if open_requested {
            self.pick_file();
        }
    }

    // ------------------------------------------------------------ source : entrée live

    fn live_source_ui(&mut self, ui: &mut Ui, accent: Color32) {
        let running = self.engine.capture_target().cloned();
        if self.live_target.is_none() {
            self.live_target = self.default_live_target();
        }
        let current = running.clone().or_else(|| self.live_target.clone());
        let is_running = running.is_some();

        let selected_text = match &current {
            Some(CaptureTarget::System) => "Tout le PC · sortie par défaut".to_string(),
            Some(CaptureTarget::Loopback { device_id }) => {
                format!("Loopback · {}", self.device_name(device_id))
            }
            Some(CaptureTarget::Input { device_id }) => self.device_name(device_id),
            None => "Aucun périphérique détecté".to_string(),
        };

        ui.horizontal(|ui| {
            ui.label(RichText::new("Périphérique source").size(12.0).color(MUTED));
            let mut sel = current.clone();
            ui.add_enabled_ui(!is_running, |ui| {
                egui::ComboBox::from_id_salt("live_target")
                    .width(360.0)
                    .selected_text(RichText::new(selected_text).size(12.5))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut sel,
                            Some(CaptureTarget::System),
                            RichText::new("Tout le PC · jeux, navigateur, Spotify…").size(12.5),
                        );
                        ui.separator();
                        if !self.capture.is_empty() {
                            ui.label(
                                RichText::new("ENTRÉES · micro, bus virtuels")
                                    .size(10.0)
                                    .color(DIM)
                                    .strong(),
                            );
                        }
                        for dev in &self.capture {
                            let label = if dev.is_virtual {
                                format!("{}  ·  entrée virtuelle", dev.name)
                            } else {
                                dev.name.clone()
                            };
                            ui.selectable_value(
                                &mut sel,
                                Some(CaptureTarget::Input {
                                    device_id: dev.id.clone(),
                                }),
                                RichText::new(label).size(12.5),
                            );
                        }
                        if !self.render.is_empty() {
                            ui.separator();
                            ui.label(
                                RichText::new("LOOPBACK · ce que joue une sortie")
                                    .size(10.0)
                                    .color(DIM)
                                    .strong(),
                            );
                        }
                        for dev in &self.render {
                            ui.selectable_value(
                                &mut sel,
                                Some(CaptureTarget::Loopback {
                                    device_id: dev.id.clone(),
                                }),
                                RichText::new(format!("{}  ·  loopback", dev.name)).size(12.5),
                            );
                        }
                    });
            });
            if !is_running {
                self.live_target = sel;
            }
            if is_running {
                ui.label(
                    RichText::new("Arrêtez la capture pour changer de périphérique.")
                        .size(10.5)
                        .color(DIM),
                );
            }
        });

        // Description du choix courant
        let (desc, is_virtual, is_system) = match &current {
            Some(CaptureTarget::System) => (
                "Tout le PC : capture le son de toutes les applications rendu vers la sortie par défaut de Windows (jeux, navigateur, Spotify…), en excluant DFW Audio Router lui-même pour ne jamais recapturer sa propre sortie, puis le rediffuse sur les sorties actives. Si vous changez de sortie par défaut, la capture suit automatiquement."
                    .to_string(),
                false,
                true,
            ),
            Some(CaptureTarget::Loopback { device_id }) => match self
                .render
                .iter()
                .find(|d| &d.id == device_id)
            {
                Some(d) => (
                    format!(
                        "Loopback WASAPI de « {} » : récupère tout ce que les applications jouent sur cette sortie, sans câble.",
                        d.short_name()
                    ),
                    false,
                    false,
                ),
                None => (
                    "Sortie introuvable (débranchée ?) : choisissez une autre source."
                        .to_string(),
                    false,
                    false,
                ),
            },
            Some(CaptureTarget::Input { device_id }) => match self
                .capture
                .iter()
                .find(|d| &d.id == device_id)
            {
                Some(d) => (
                    format!(
                        "{} « {} » : le son capté ici est rediffusé sur les sorties actives avec leurs réglages respectifs.",
                        if d.is_virtual { "Entrée virtuelle" } else { "Entrée réelle" },
                        d.short_name()
                    ),
                    d.is_virtual,
                    false,
                ),
                None => (
                    "Entrée introuvable (débranchée ?) : choisissez une autre source."
                        .to_string(),
                    false,
                    false,
                ),
            },
            None => (
                "Choisissez une entrée ou une sortie en loopback.".to_string(),
                false,
                false,
            ),
        };
        ui.horizontal_wrapped(|ui| {
            if is_virtual {
                badge(ui, "entrée virtuelle", OK);
            }
            if is_system {
                badge(ui, "tout le PC", OK);
            }
            ui.label(RichText::new(desc).size(11.5).color(MUTED));
        });

        ui.add_space(2.0);

        // Bouton démarrer/arrêter + gain d'entrée
        ui.horizontal(|ui| {
            if is_running {
                if chip(ui, "Arrêter la capture", true, DANGER)
                    .on_hover_text("Coupe l'entrée live ; les sorties retombent en silence.")
                    .clicked()
                {
                    self.stop_capture();
                }
            } else {
                let can = current.is_some();
                let btn = egui::Button::new(
                    RichText::new("Démarrer la capture")
                        .size(13.0)
                        .color(Color32::from_rgb(0x06, 0x10, 0x14))
                        .strong(),
                )
                .fill(accent)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(10))
                .min_size(vec2(0.0, 34.0));
                if ui.add_enabled(can, btn).clicked() {
                    if let Some(t) = current.clone() {
                        self.start_capture(t);
                    }
                }
            }

            ui.add_space(6.0);
            ui.label(RichText::new("Gain d'entrée").size(11.5).color(MUTED));
            let avail = ui.available_width();
            let value_w = 70.0;
            let sw = (avail - value_w - 8.0).max(80.0);
            let mut db = self.engine.live_gain_db();
            slider(
                ui,
                &mut db,
                SliderSpec::linear(-24.0, 24.0, 0.0),
                accent,
                sw,
                24.0,
            );
            if (db - self.engine.live_gain_db()).abs() > 1e-4 {
                self.engine.set_live_gain_db(db);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(fmt_db(self.engine.live_gain_db()))
                        .size(11.5)
                        .color(MUTED)
                        .monospace(),
                );
            });
        });

        if let Some(info) = self.engine.capture_info() {
            let origin = if info.is_system {
                format!("Tout le PC via {}", info.device_name)
            } else if info.is_loopback {
                "loopback".to_string()
            } else {
                "entrée directe".to_string()
            };
            ui.label(
                RichText::new(format!(
                    "Capture active · {} · tampon capture {} · {}",
                    info.format_label,
                    fmt_ms(info.buffer_ms),
                    origin
                ))
                .size(11.5)
                .color(accent),
            );
        }

        ui.add_space(2.0);
        ui.add(
            Label::new(
                RichText::new("« Tout le PC » capte directement le son de toutes les applications (jeux, navigateur, Spotify…) rendu vers la sortie par défaut de Windows, sans câble ni réglage dans les applications, et sans recapturer le son déjà réémis par DFW Audio Router. Entrée virtuelle : sélectionnez un bus ou câble virtuel (Patchd, Voicemeeter, VB-Cable…), puis envoyez-y le son d'une autre application (sortie audio de cette appli, ou lecture via le câble). Windows interdit à une application ordinaire de créer un pilote audio noyau : les entrées virtuelles déjà installées sur ce PC sont détectées automatiquement.")
                    .size(11.0)
                    .color(DIM),
            )
            .wrap(),
        );
    }

    // ------------------------------------------------------------ toast

    fn toast_ui(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.toast else {
            return;
        };
        if t.at.elapsed() > Duration::from_secs(8) {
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
                            ui.add(Label::new(RichText::new(&text).size(12.5).color(TEXT)).wrap());
                        });
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(120));
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_window_state(ctx);
        if self.quit_requested {
            return;
        }
        if self.hidden {
            // Fenêtre réduite en arrière-plan : le moteur audio continue dans
            // ses propres threads. On ne redessine rien et on ne demande aucun
            // repaint (eframe se met alors en attente, CPU quasi nul).
            return;
        }
        self.poll_messages(ctx);
        self.handle_shortcuts(ctx);

        self.top_bar(ctx);
        self.sidebar(ctx);
        self.main_area(ctx);
        self.toast_ui(ctx);

        self.autosave_settings();

        // Rafraîchit les VU-mètres et la progression à ~25 images/s.
        ctx.request_repaint_after(Duration::from_millis(40));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Retire l'icône de la zone de notification.
        self.tray = None;
        // Ne jamais écraser le fichier si la restauration n'a pas encore eu lieu.
        if self.pending_restore.is_some() {
            return;
        }
        let snap = self.current_settings();
        if self.last_saved.as_ref() != Some(&snap) {
            let _ = snap.save();
        }
    }
}

// ---------------------------------------------------------------- icône de fenêtre

fn make_icon() -> egui::IconData {
    egui::IconData {
        rgba: crate::icon::rgba(),
        width: crate::icon::SIZE,
        height: crate::icon::SIZE,
    }
}

pub fn run() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // Taille pensée pour tenir sur un écran 1366×768 ou un portable
            // 1080p mis à l'échelle ; les vues défilent si la fenêtre est réduite.
            .with_inner_size([1160.0, 700.0])
            .with_min_inner_size([840.0, 560.0])
            .with_title("DFW Audio Router")
            .with_app_id("dfw-audio-router")
            .with_icon(make_icon()),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "DFW Audio Router",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

// pos2 est utilisé par les imports de widgets via egui ; on garde l'import explicite
// pour les futurs ajouts de dessin dans ce module.
#[allow(dead_code)]
fn _keep_pos2() -> egui::Pos2 {
    pos2(0.0, 0.0)
}

#[allow(dead_code)]
fn _keep_stroke_kind() -> StrokeKind {
    StrokeKind::Inside
}
