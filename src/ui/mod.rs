//! Interface graphique native (egui / eframe) — routage live multi-sorties
//! et par application individuelle, isolation anti-écho, profils, EQ 5 bandes,
//! crossover 20 Hz–20 kHz (12/24 dB/oct), courbe de volume perceptive.

mod runtime;
mod theme;
mod widgets;

use crate::audio::capture::CaptureTarget;
use crate::audio::devices::{device_matches_cable_name, DeviceInfo};
use crate::audio::isolation::IsolationStatus;
use crate::audio::output::{LatencyMode, StreamMode, TestSignal, MAX_GAIN};
use crate::audio::sessions::pretty_exe_name;
use crate::autostart;
use crate::filter::{
    EqPreset, FilterSlope, EQ_BANDS, EQ_MAX_HZ, EQ_MIN_HZ, HPF_MAX_HZ, HPF_MIN_HZ, LPF_MAX_HZ,
    LPF_MIN_HZ,
};
use crate::logger;
use crate::settings::{Profile, Settings};
use crate::tray::TrayAction;
use crate::updater::{self, UpdateStatus};
use crossbeam_channel::{unbounded, Receiver};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Label,
    Layout, Margin, RichText, ScrollArea, Sense, Stroke, StrokeKind, Ui,
};
use runtime::{run_headless, ActiveView, AppCore, HeadlessExit, ToastKind, WakeSignal, APPS_POLL_INTERVAL};
use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use theme::*;
use dfw_virtual_cables::embedded::{CableRunMode, ServiceState, StatusTone};
use widgets::*;

enum UpdateCheckState {
    Idle,
    Checking,
    Done(Result<UpdateStatus, String>),
}

pub struct App {
    #[allow(dead_code)]
    ctx: egui::Context,
    core: AppCore,
    smooth_peaks: HashMap<String, f32>,
    manual_exe_input: String,
    new_cable_name: String,
    alias_edits: HashMap<String, String>,
    new_profile_name: String,

    show_diagnostics: bool,
    update_state: UpdateCheckState,
    update_rx: Option<Receiver<Result<UpdateStatus, String>>>,

    hidden: bool,
    quit_requested: bool,
    main_hwnd: isize,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, saved: Option<Settings>) -> Self {
        theme::apply(&cc.egui_ctx);
        let wake = WakeSignal::new();
        let wake_ctx = cc.egui_ctx.clone();
        wake.set(Arc::new(move || {
            wake_ctx.request_repaint();
        }));
        let main_hwnd = crate::tray::find_main_window();
        let core = AppCore::new(saved, wake, main_hwnd, false);
        Self {
            ctx: cc.egui_ctx.clone(),
            core,
            smooth_peaks: HashMap::new(),
            manual_exe_input: String::new(),
            new_cable_name: String::new(),
            alias_edits: HashMap::new(),
            new_profile_name: String::new(),
            show_diagnostics: false,
            update_state: UpdateCheckState::Idle,
            update_rx: None,
            hidden: false,
            quit_requested: false,
            main_hwnd,
        }
    }

    fn from_core(cc: &eframe::CreationContext<'_>, mut core: AppCore) -> Self {
        theme::apply(&cc.egui_ctx);
        let wake_ctx = cc.egui_ctx.clone();
        core.wake.set(Arc::new(move || {
            wake_ctx.request_repaint();
        }));
        let main_hwnd = crate::tray::find_main_window();
        if main_hwnd != 0 {
            crate::tray::set_main_window(main_hwnd);
            core.virtual_cables.set_main_window(main_hwnd);
        }
        // Complète l'énumération (entrées + capacités matérielles) en arrière-plan
        // sans interrompre les sorties audio déjà actives.
        core.request_devices(true, false);
        core.request_apps();
        Self {
            ctx: cc.egui_ctx.clone(),
            core,
            smooth_peaks: HashMap::new(),
            manual_exe_input: String::new(),
            new_cable_name: String::new(),
            alias_edits: HashMap::new(),
            new_profile_name: String::new(),
            show_diagnostics: false,
            update_state: UpdateCheckState::Idle,
            update_rx: None,
            hidden: false,
            quit_requested: false,
            main_hwnd,
        }
    }

    // ------------------------------------------------------------ fenêtre & arrière-plan

    fn handle_window_state(&mut self, ctx: &egui::Context) {
        if self.main_hwnd == 0 {
            let found = crate::tray::find_main_window();
            if found != 0 {
                self.main_hwnd = found;
                crate::tray::set_main_window(found);
                self.core.virtual_cables.set_main_window(found);
            }
        }

        // Sauvegarde en mémoire de la géométrie (arrondie au pixel) quand visible.
        if !self.hidden {
            ctx.input(|i| {
                if let Some(r) = i.viewport().inner_rect {
                    if r.width() >= 640.0 && r.height() >= 420.0 {
                        self.core.window_size = Some([r.width().round(), r.height().round()]);
                    }
                }
                if let Some(r) = i.viewport().outer_rect {
                    if r.min.x > -3000.0 && r.min.y > -3000.0 {
                        self.core.window_pos = Some([r.min.x.round(), r.min.y.round()]);
                    }
                }
            });
        }

        let mut actions = Vec::new();
        if let Some(tray) = &self.core.tray {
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
                    self.core.master.toggle_mute();
                }
                TrayAction::ToggleIsolation => {
                    self.core.toggle_isolation(false);
                }
                TrayAction::SelectProfile(name) => {
                    self.core.apply_profile_by_name(&name, false);
                    self.smooth_peaks.clear();
                }
                TrayAction::Quit => {
                    self.quit_requested = true;
                }
            }
        }

        if self.quit_requested {
            if !self.core.shutdown_done {
                self.core.shutdown();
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
            self.core.save_if_dirty();
        }
        if close_requested && !self.hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hidden = true;
            crate::tray::minimize_window(self.main_hwnd);
            self.core.save_if_dirty();
        }
    }

    fn poll_foreground_events(&mut self) {
        self.core.drain_apps();
        if !self.core.apps_refreshing && self.core.apps_last_poll.elapsed() >= APPS_POLL_INTERVAL {
            self.core.request_apps();
        }

        // Résultat vérification mise à jour
        if let Some(rx) = &self.update_rx {
            if let Ok(res) = rx.try_recv() {
                self.update_state = UpdateCheckState::Done(res);
                self.update_rx = None;
            }
        }
    }

    // ------------------------------------------------------------ dialogues profils

    fn export_profile_dialog(&mut self) {
        let name = self
            .core
            .active_profile
            .clone()
            .unwrap_or_else(|| "dfw-audio-profil".into());
        let prof = self.core.snapshot_profile(name.clone());
        let json = prof.to_json();
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Exporter le profil audio")
            .set_file_name(&format!("{name}.json"))
            .add_filter("Profil JSON", &["json"])
            .save_file()
        {
            match std::fs::write(&path, json.as_bytes()) {
                Ok(()) => self
                    .core
                    .set_info(format!("Profil exporté vers {}", path.display())),
                Err(e) => self.core.set_error(format!("Export impossible : {e}")),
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
                    self.core.set_error(format!("Lecture impossible : {e}"));
                    return;
                }
            };
            match Profile::from_json(&text) {
                Ok(prof) => {
                    let name = prof.name.clone();
                    if let Some(existing) = self.core.profiles.iter_mut().find(|p| p.name == name) {
                        *existing = prof;
                    } else {
                        self.core.profiles.push(prof);
                    }
                    self.core.apply_profile_by_name(&name, false);
                    self.smooth_peaks.clear();
                }
                Err(e) => self.core.set_error(e),
            }
        }
    }

    // ------------------------------------------------------------ actions sorties / routes

    fn add_output(&mut self, id: String) {
        if self.core.order.contains(&id) {
            self.core.view = ActiveView::Output(id);
            return;
        }
        if self.core.failed.iter().any(|f| f.id == id) {
            self.core.view = ActiveView::Failed(id);
            return;
        }
        match self.core.engine.start_output(id.clone()) {
            Ok(_) => {
                self.core.order.push(id.clone());
                self.core.view = ActiveView::Output(id.clone());
                self.smooth_peaks.remove(&id);
                self.core.maybe_auto_isolate(false);
            }
            Err(e) => {
                if let Some(ctl) = self.core.engine.take_stopped_output(&id) {
                    self.core.push_failed(
                        id.clone(),
                        ctl,
                        e.clone(),
                        std::time::Instant::now() + runtime::failed_retry_delay(0),
                    );
                    self.core.view = ActiveView::Failed(id.clone());
                }
                let name = self.core.device_name(&id);
                self.core.set_error(format!("{name} : {e}"));
            }
        }
    }

    fn remove_output(&mut self, id: &str) {
        self.core.engine.stop_output(id);
        self.core.order.retain(|x| x != id);
        self.smooth_peaks.remove(id);
        self.alias_edits.remove(id);
        if matches!(&self.core.view, ActiveView::Output(cur) if cur == id) {
            self.core.view = self
                .core
                .order
                .first()
                .cloned()
                .map(ActiveView::Output)
                .unwrap_or(ActiveView::Sources);
        }
    }

    fn move_output(&mut self, id: &str, delta: isize) {
        let Some(idx) = self.core.order.iter().position(|x| x == id) else {
            return;
        };
        let next =
            (idx as isize + delta).clamp(0, (self.core.order.len() - 1) as isize) as usize;
        if next != idx {
            self.core.order.swap(idx, next);
        }
    }

    fn remove_failed(&mut self, id: &str) {
        self.core.remove_failed(id);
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
                            self.core.request_devices(true, false);
                            self.core.request_apps();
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
                            .core
                            .active_profile
                            .clone()
                            .unwrap_or_else(|| "Profils".into());
                        let active_name_opt = self.core.active_profile.clone();
                        egui::ComboBox::from_id_salt("profiles_menu")
                            .width(126.0)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .selected_text(RichText::new(prof_label).size(12.0))
                            .show_ui(ui, |ui| {
                                ui.set_min_width(220.0);
                                let mut close_popup = false;
                                if self.core.profiles.is_empty() {
                                    ui.label(RichText::new("Aucun profil").size(11.0).color(DIM));
                                } else {
                                    for p in &self.core.profiles {
                                        let active = self.core.active_profile.as_deref() == Some(p.name.as_str());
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
                            self.core.apply_profile_by_name(&n, false);
                            self.smooth_peaks.clear();
                        }
                        if do_update_active {
                            if let Some(n) = active_name_opt {
                                self.core.save_current_as_profile(n);
                                self.new_profile_name.clear();
                            }
                        }
                        if do_save {
                            let n = self.new_profile_name.clone();
                            self.core.save_current_as_profile(n);
                            self.new_profile_name.clear();
                        }
                        if let Some(n) = do_del {
                            self.core.delete_profile(&n);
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
                            let active = self.core.engine.latency == mode;
                            let r = chip(ui, if compact { short } else { label }, active, ACCENT)
                                .on_hover_text(mode.description());
                            if r.clicked() && !active {
                                if let Err(e) = self.core.engine.set_latency_mode(mode) {
                                    self.core.set_error(format!("Latence : {e}"));
                                }
                            }
                        }

                        // Mode de flux
                        ui.add_space(if compact { 2.0 } else { 6.0 });
                        for (mode, label) in [
                            (StreamMode::Exclusive, "Exclusif"),
                            (StreamMode::Shared, "Partagé"),
                        ] {
                            let active = self.core.engine.stream_mode == mode;
                            let r = chip(ui, label, active, VIOLET)
                                .on_hover_text(mode.description());
                            if r.clicked() && !active {
                                if let Err(e) = self.core.engine.set_stream_mode(mode) {
                                    self.core.set_error(format!("Mode de flux : {e}"));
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
        let volume = self.core.master.volume();
        let muted = self.core.master.is_muted();
        let tracking = self.core.master.available();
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
                        self.core.master.toggle_mute();
                    }
                });
            });
            let w = ui.available_width();
            let mut v = volume;
            // Toujours actif même sans sortie par défaut Windows.
            slider(ui, &mut v, SliderSpec::linear(0.0, 1.0, 1.0), ACCENT, w, 26.0);
            if (v - volume).abs() > 1e-4 {
                self.core.master.set_volume(v);
            }
            let hint = if tracking {
                format!(
                    "Courbe perceptive (x^2,4) · synchronisé clavier & curseur Windows ({}).",
                    self.core.master.device_name()
                )
            } else {
                "Courbe perceptive (x^2,4) · contrôle interne actif.".to_string()
            };
            ui.add(Label::new(RichText::new(hint).size(10.0).color(DIM)).wrap());
        });
    }

    fn isolation_card(&mut self, ui: &mut Ui) {
        let status = self.core.isolation.status(&self.core.render, &self.core.order);
        let vc_driver_ready = self.core.virtual_cables.snapshot().driver_installed;
        let show_cable_shortcut = matches!(
            &status,
            IsolationStatus::AlreadyIsolated {
                is_virtual: false,
                ..
            } | IsolationStatus::DoublePlaybackRisk {
                suggested_sink: None,
                ..
            }
        );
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
                let use_dfw_cable = vc_driver_ready
                    && suggested_sink
                        .as_ref()
                        .map(|s| !s.is_virtual)
                        .unwrap_or(true);
                if use_dfw_cable {
                    (
                        WARN,
                        "Double lecture détectée",
                        format!(
                            "« {default_name} » est la sortie par défaut Windows ET une sortie DFW → double lecture. Cliquez pour créer et isoler via le câble virtuel « DFW Audio »."
                        ),
                        Some(("Isoler", true)),
                    )
                } else {
                    let text = match suggested_sink {
                        Some(s) => format!(
                            "« {default_name} » est la sortie par défaut Windows ET une sortie DFW → double lecture. Cliquez pour isoler via « {} »{}.",
                            s.name,
                            if s.is_virtual { "" } else { " (mis en muet)" }
                        ),
                        None => format!(
                            "« {default_name} » reçoit le son brut ET traité. Installez le câble virtuel intégré dans « Sources & Applis »."
                        ),
                    };
                    (
                        WARN,
                        "Double lecture détectée",
                        text,
                        suggested_sink.as_ref().map(|_| ("Isoler", true)),
                    )
                }
            }
            IsolationStatus::NoDefaultDevice => (
                DIM,
                "Isolation indisponible",
                "Aucune sortie par défaut Windows détectée.".to_string(),
                None,
            ),
        };

        let mut clicked_action = false;
        let mut open_cables = false;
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
                if show_cable_shortcut && !matches!(self.core.view, ActiveView::Sources) {
                    ui.add_space(3.0);
                    if small_chip(ui, "+ Câble virtuel DFW", false, VIOLET).clicked() {
                        open_cables = true;
                    }
                }
            });
        if clicked_action {
            self.core.toggle_isolation(false);
        }
        if open_cables {
            self.core.view = ActiveView::Sources;
        }
    }

    fn sidebar_content(&mut self, ui: &mut Ui) {
        self.master_card(ui);
        ui.add_space(8.0);
        self.isolation_card(ui);
        ui.add_space(10.0);

        // Navigation principale : Sources & Applis
        let is_sources = matches!(self.core.view, ActiveView::Sources);
        let src_routes = self.core.engine.routes().len();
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
                        self.core.view = ActiveView::Sources;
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
            self.core.view = ActiveView::Sources;
        }

        ui.add_space(10.0);
        section_label(ui, &format!("Sorties actives · {}", self.core.order.len()));
        ui.add_space(2.0);

        if self.core.order.is_empty() && self.core.failed.is_empty() {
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

        let ids = self.core.order.clone();
        let mut to_remove: Option<String> = None;
        let mut to_select: Option<String> = None;
        let mut to_move: Option<(String, isize)> = None;

        for (idx, id) in ids.iter().enumerate() {
            let Some(ctl) = self.core.engine.output_control(id) else {
                continue;
            };
            let selected = matches!(&self.core.view, ActiveView::Output(cur) if cur == id);
            let accent = accent_for(id);
            let name = self.core.output_display_name(id);
            let full = self.core.device_full_name(id);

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

                    let dev_info = self.core.device_info(id);
                    let live_info = ctl.info();
                    let quality_line = match (dev_info, &live_info) {
                        (_, Some(info)) if info.mode_label.starts_with("Exclusif") => format!(
                            "{} · {} · {}",
                            info.compact_format_label,
                            info.mode_label,
                            fmt_ms(info.period_ms())
                        ),
                        (Some(dev), Some(info)) => format!(
                            "{} · {} · {}",
                            dev.compact_quality_summary(),
                            info.mode_label,
                            fmt_ms(info.period_ms())
                        ),
                        (Some(dev), None) => format!("{} · démarrage…", dev.compact_quality_summary()),
                        (None, Some(info)) => format!(
                            "{} · {} · {}",
                            info.compact_format_label,
                            info.mode_label,
                            fmt_ms(info.period_ms())
                        ),
                        (None, None) => "démarrage…".to_string(),
                    };
                    let mut hover_tip = full.clone();
                    if let Some(info) = &live_info {
                        hover_tip.push_str(&format!(
                            "\nFlux actif : {} ({})",
                            info.format_label, info.mode_label
                        ));
                        hover_tip.push_str(&format!(
                            "\nDSP interne : {} kHz · 64 bits",
                            crate::audio::format::format_khz(info.sample_rate)
                        ));
                    }
                    if let Some(dev) = dev_info {
                        hover_tip.push_str(&format!("\nQualité Windows : {}", dev.quality_summary()));
                        if let Some(sup) = dev.supported_summary() {
                            hover_tip.push_str(&format!("\nFormats supportés : {sup}"));
                        }
                    }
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
            self.core.view = ActiveView::Output(id);
        }

        // Sorties en échec
        if !self.core.failed.is_empty() {
            ui.add_space(6.0);
            section_label(ui, "À réessayer · reconnexion auto");
            let fids: Vec<String> = self.core.failed.iter().map(|f| f.id.clone()).collect();
            for id in fids {
                let name = self.core.output_display_name(&id);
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
                            self.core.view = ActiveView::Failed(id.clone());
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
                    self.core.retry_failed(&id, false);
                } else if drop_it {
                    self.remove_failed(&id);
                }
                ui.add_space(2.0);
            }
        }

        // Ajouter une sortie
        ui.add_space(8.0);
        let available: Vec<DeviceInfo> = self
            .core
            .render
            .iter()
            .filter(|d| !self.core.order.contains(&d.id) && !self.core.failed.iter().any(|f| f.id == d.id))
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
                    if switch(ui, self.core.autostart, ACCENT).clicked() {
                        self.toggle_autostart();
                    }
                    ui.label(RichText::new("Démarrer avec Windows").size(11.5).color(TEXT));
                });
                ui.horizontal(|ui| {
                    if switch(ui, self.core.start_minimized, ACCENT).clicked() {
                        self.core.start_minimized = !self.core.start_minimized;
                        autostart::sync_if_enabled(self.core.start_minimized);
                    }
                    ui.label(RichText::new("Démarrer réduit en tray").size(11.5).color(TEXT));
                });
                ui.horizontal(|ui| {
                    let tip = "Supprime le délai artificiel Windows Explorer (~10 s) au démarrage de session (HKCU\\...\\Explorer\\Serialize\\StartupDelayInMSec = 0 et WaitForIdleState = 0, sans droits admin). S'applique à toutes vos apps en démarrage HKCU\\Run.";
                    if switch(ui, self.core.fast_boot, OK)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        self.toggle_fast_boot();
                    }
                    ui.label(RichText::new("Démarrage immédiat (sans délai)").size(11.5).color(TEXT))
                        .on_hover_text(tip);
                });
                ui.horizontal(|ui| {
                    if switch(ui, self.core.auto_isolate, OK).clicked() {
                        self.core.auto_isolate = !self.core.auto_isolate;
                    }
                    ui.label(RichText::new("Isoler automatiquement").size(11.5).color(TEXT));
                });
                ui.horizontal(|ui| {
                    if switch(ui, self.core.global_hotkeys, VIOLET).clicked() {
                        self.core.global_hotkeys = !self.core.global_hotkeys;
                        if let Some(tray) = &self.core.tray {
                            tray.set_hotkeys_enabled(self.core.global_hotkeys);
                        }
                    }
                    ui.label(RichText::new("Raccourci Ctrl+Alt+M (muet)").size(11.5).color(TEXT));
                });
            });
    }

    fn toggle_autostart(&mut self) {
        let want = !self.core.autostart;
        match autostart::set(want, self.core.start_minimized) {
            Ok(()) => {
                self.core.autostart = autostart::is_enabled();
                self.core.set_info(if self.core.autostart {
                    "Démarrage avec Windows activé."
                } else {
                    "Démarrage avec Windows désactivé."
                });
            }
            Err(e) => {
                self.core.autostart = autostart::is_enabled();
                self.core.set_error(format!("Démarrage avec Windows : {e}"));
            }
        }
    }

    fn toggle_fast_boot(&mut self) {
        let want = !self.core.fast_boot;
        match autostart::set_fast_boot(want) {
            Ok(()) => {
                self.core.fast_boot = autostart::is_fast_boot_enabled();
                self.core.set_info(if self.core.fast_boot {
                    "Délai Windows au démarrage supprimé (StartupDelayInMSec = 0)."
                } else {
                    "Délai Windows par défaut restauré."
                });
            }
            Err(e) => {
                self.core.fast_boot = autostart::is_fast_boot_enabled();
                self.core.set_error(format!("Démarrage immédiat : {e}"));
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
                    .show(ui, |ui| match self.core.view.clone() {
                        ActiveView::Sources => self.sources_view(ui),
                        ActiveView::Output(id) => {
                            if self.core.engine.has_output(&id) {
                                self.detail_view(ui, &id);
                            } else {
                                self.core.view = ActiveView::Sources;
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
        } = self.core.isolation.status(&self.core.render, &self.core.order)
        {
            let vc_driver_ready = self.core.virtual_cables.snapshot().driver_installed;
            let use_dfw_cable = vc_driver_ready
                && suggested_sink
                    .as_ref()
                    .map(|s| !s.is_virtual)
                    .unwrap_or(true);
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
                                    "Windows continue d'envoyer le son brut vers « {default_name} » pendant que DFW Audio Router diffuse sa version traitée dessus. Pour entendre uniquement le son traité, créez le câble virtuel intégré ci-dessous (sans pilote audio custom) ou basculez vers une sortie secondaire mise en muet."
                                ))
                                .size(11.5)
                                .color(MUTED),
                            )
                            .wrap(),
                        );
                    });
                    if use_dfw_cable {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if chip(ui, "Créer et isoler via « DFW Audio »", true, WARN).clicked() {
                                click_iso = true;
                            }
                        });
                    } else if let Some(sink) = &suggested_sink {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if chip(ui, format!("Isoler via {}", sink.name), true, WARN).clicked() {
                                click_iso = true;
                            }
                        });
                    }
                });
            });
            if click_iso {
                self.core.toggle_isolation(false);
            }
            ui.add_space(10.0);
        }

        // --- Routes actives
        section_label(ui, "Routes actives (matrice sources -> sorties)");
        ui.add_space(2.0);
        let app_override = self.core.engine.has_individual_app_routes();
        let routes = self.core.engine.routes();
        let out_ids = self.core.order.clone();

        for route in &routes {
            let status = self.core.engine.route_status(&route.id);
            let title = match &route.target {
                CaptureTarget::Input { device_id } => format!("Entrée · {}", self.core.device_name(device_id)),
                CaptureTarget::Loopback { device_id } => {
                    format!("Loopback · {}", self.core.device_name(device_id))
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
                        self.core.engine.set_route_enabled(&route.id, !route.enabled);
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
                                self.core.engine.remove_route(&route.id);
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
                            self.core.engine.set_route_mute(&route.id, !route.mute);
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
                            self.core
                                .engine
                                .set_route_all_outputs(&route.id, !route.route_to_all);
                        }
                        for oid in &out_ids {
                            let active = route.route_to_all
                                || route.outputs.iter().any(|x| x == oid);
                            let name = self.core.output_display_name(oid);
                            if small_chip(ui, name, active, accent_for(oid)).clicked() {
                                self.core.engine.toggle_route_output(&route.id, oid, &out_ids);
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
                        self.core.engine.set_route_gain_db(&route.id, db);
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
                        self.core.request_apps();
                    }
                });
            });
            let apps = self.core.engine.cached_apps.clone();
            let existing_ids: Vec<String> = self.core.engine.routes().into_iter().map(|r| r.id).collect();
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
                                self.core.add_app_route(app.exe_name.clone(), app.display_name.clone());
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
                        self.core.add_app_route(exe, disp);
                        self.manual_exe_input.clear();
                    }
                }
            });
        });

        ui.add_space(10.0);

        // --- Câbles virtuels intégrés (USB Audio Class 2.0 via usbip-win2)
        self.virtual_cables_card(ui);

        ui.add_space(10.0);

        // --- Entrées virtuelles, micros et loopbacks
        card(VIOLET, false).inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_label(ui, "Ajouter une entrée virtuelle, micro ou loopback");
            ui.add_space(3.0);
            let mut add_target: Option<CaptureTarget> = None;
            ui.horizontal_wrapped(|ui| {
                for dev in &self.core.capture {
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
                for dev in &self.core.render {
                    if small_chip(ui, format!("+ Loopback {}", dev.short_name()), false, WARN).clicked()
                    {
                        add_target = Some(CaptureTarget::Loopback {
                            device_id: dev.id.clone(),
                        });
                    }
                }
            });
            if let Some(t) = add_target {
                self.core.add_endpoint_route(t);
            }
        });
    }

    fn virtual_cables_card(&mut self, ui: &mut Ui) {
        let snap = self.core.virtual_cables.snapshot();
        let tone_color = |t: StatusTone| match t {
            StatusTone::Ok => OK,
            StatusTone::Pending => WARN,
            StatusTone::Error => DANGER,
        };
        let active_iso_id = self
            .core
            .isolation
            .active_sink()
            .map(|s| s.device_id.clone());

        let mut create_name: Option<(String, bool)> = None;
        let mut remove_cable: Option<(String, String)> = None;
        let mut isolate_id: Option<String> = None;
        let mut add_input_id: Option<String> = None;
        let mut do_download = false;
        let mut do_refresh = false;
        let mut do_resync = false;
        let mut do_install_svc = false;
        let mut do_start_svc = false;
        let mut do_uninstall_svc = false;

        card(VIOLET, !snap.cables.is_empty()).inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                section_label(ui, "Câbles virtuels intégrés (USB Audio 2.0)");
                let (mode_lbl, mode_col) = match snap.run_mode {
                    CableRunMode::Service => ("Service Windows", OK),
                    CableRunMode::OnDemand => ("À la demande", ACCENT),
                };
                badge(ui, mode_lbl, mode_col);
                if snap.driver_installed {
                    badge(ui, "usbip-win2 OK", OK);
                } else {
                    badge(ui, "Pilote usbip-win2 requis", WARN);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_chip(ui, "Actualiser", false, VIOLET).clicked() {
                        do_refresh = true;
                    }
                    if snap.driver_installed && !snap.cables.is_empty() {
                        if small_chip(ui, "Resynchroniser", false, ACCENT).clicked() {
                            do_resync = true;
                        }
                    }
                });
            });

            ui.label(
                RichText::new("Crée des câbles audio virtuels 24 bits · 48 kHz sans pilote audio custom, via usbip-win2 et le pilote USB Audio 2.0 natif de Windows.")
                    .size(11.0)
                    .color(DIM),
            );

            if let Some(msg) = &snap.busy_message {
                ui.add_space(3.0);
                badge(ui, msg.clone(), WARN);
            }
            if let Some((tone, text)) = &snap.sync_status {
                ui.add_space(2.0);
                ui.label(RichText::new(text).size(10.5).color(tone_color(*tone)));
            }
            if !snap.server_error.is_empty() {
                ui.add_space(2.0);
                ui.add(
                    Label::new(RichText::new(&snap.server_error).size(10.5).color(DANGER)).wrap(),
                );
            }

            if !snap.driver_installed {
                ui.add_space(6.0);
                Frame::new()
                    .fill(alpha(WARN, 18))
                    .stroke(Stroke::new(1.0_f32, alpha(WARN, 110)))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("Le transport usbip-win2 n'est pas encore installé sur ce PC.")
                                .size(11.5)
                                .color(lighten(WARN, 0.2))
                                .strong(),
                        );
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            if !snap.driver_busy {
                                if chip(ui, "Télécharger et installer usbip-win2", true, WARN).clicked()
                                {
                                    do_download = true;
                                }
                            } else {
                                badge(ui, "Téléchargement en cours…", WARN);
                            }
                            if small_chip(ui, "Vérifier", false, OK).clicked() {
                                do_refresh = true;
                            }
                        });
                        if let Some((tone, notice)) = &snap.driver_notice {
                            ui.add_space(3.0);
                            ui.add(
                                Label::new(RichText::new(notice).size(10.5).color(tone_color(*tone)))
                                    .wrap(),
                            );
                        }
                    });
            } else if let Some((tone, notice)) = &snap.driver_notice {
                ui.add_space(4.0);
                ui.add(Label::new(RichText::new(notice).size(10.5).color(tone_color(*tone))).wrap());
            }

            ui.add_space(8.0);
            let has_dfw_iso = snap
                .cables
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case("DFW Audio"));
            let controls_enabled = snap.driver_installed && snap.busy_message.is_none();

            if !has_dfw_iso {
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(controls_enabled, |ui| {
                        if chip(
                            ui,
                            "+ Créer câble d'isolation « DFW Audio »",
                            true,
                            VIOLET,
                        )
                        .clicked()
                        {
                            create_name = Some(("DFW Audio".to_string(), true));
                        }
                    });
                });
                ui.add_space(4.0);
            }

            ui.horizontal(|ui| {
                ui.label(RichText::new("Nouveau câble :").size(11.0).color(MUTED));
                let edit = ui.add_enabled(
                    controls_enabled,
                    egui::TextEdit::singleline(&mut self.new_cable_name)
                        .desired_width(200.0)
                        .hint_text("ex. Jeux, Discord…"),
                );
                let enter_pressed = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let clicked = ui
                    .add_enabled_ui(controls_enabled, |ui| small_chip(ui, "+ Créer", true, VIOLET))
                    .inner
                    .clicked();
                if (clicked || enter_pressed) && !self.new_cable_name.trim().is_empty() {
                    create_name = Some((self.new_cable_name.trim().to_string(), false));
                    self.new_cable_name.clear();
                }
            });

            if !snap.cables.is_empty() {
                ui.add_space(8.0);
                for cable in &snap.cables {
                    let render_match = self
                        .core
                        .render
                        .iter()
                        .find(|d| device_matches_cable_name(d, &cable.name))
                        .map(|d| d.id.clone());
                    let capture_match = self
                        .core
                        .capture
                        .iter()
                        .find(|d| device_matches_cable_name(d, &cable.name))
                        .map(|d| d.id.clone());
                    let is_iso_sink = render_match
                        .as_ref()
                        .map(|id| active_iso_id.as_deref() == Some(id.as_str()))
                        .unwrap_or(false);

                    Frame::new()
                        .fill(alpha(VIOLET, 14))
                        .stroke(Stroke::new(1.0_f32, alpha(VIOLET, 80)))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                                ui.painter().circle_filled(dot.center(), 3.5, VIOLET);
                                ui.label(
                                    RichText::new(&cable.name)
                                        .size(12.5)
                                        .color(TEXT)
                                        .strong(),
                                );
                                badge(ui, "24b · 48 kHz", VIOLET);
                                ui.label(
                                    RichText::new(format!("1-{}", cable.id))
                                        .size(10.0)
                                        .color(DIM)
                                        .monospace(),
                                );
                                if is_iso_sink {
                                    badge(ui, "puits actif", OK);
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if small_chip(ui, "Supprimer", false, DANGER).clicked() {
                                        remove_cable =
                                            Some((cable.serial.clone(), cable.name.clone()));
                                    }
                                    if let Some(cid) = capture_match.clone() {
                                        if small_chip(ui, "+ Router entrée", false, OK).clicked() {
                                            add_input_id = Some(cid);
                                        }
                                    }
                                    if let Some(rid) = render_match.clone() {
                                        if !is_iso_sink
                                            && !self.core.order.contains(&rid)
                                            && small_chip(ui, "Isoler dessus", false, ACCENT)
                                                .clicked()
                                        {
                                            isolate_id = Some(rid);
                                        }
                                    }
                                });
                            });
                        });
                    ui.add_space(3.0);
                }
            }

            if snap.driver_installed {
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Service Windows : garde les câbles actifs dès le démarrage sans demande UAC.")
                            .size(10.5)
                            .color(DIM),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match (snap.service_state, snap.run_mode) {
                            (ServiceState::NotInstalled, _) => {
                                if small_chip(ui, "Installer le service", false, OK).clicked() {
                                    do_install_svc = true;
                                }
                            }
                            (ServiceState::Stopped, _) => {
                                if small_chip(ui, "Désinstaller", false, DANGER).clicked() {
                                    do_uninstall_svc = true;
                                }
                                if small_chip(ui, "Démarrer le service", true, OK).clicked() {
                                    do_start_svc = true;
                                }
                            }
                            (ServiceState::Running, CableRunMode::Service) => {
                                if small_chip(ui, "Désinstaller le service", false, DANGER)
                                    .clicked()
                                {
                                    do_uninstall_svc = true;
                                }
                                badge(ui, "Actif au démarrage", OK);
                            }
                            (ServiceState::Running, CableRunMode::OnDemand) => {
                                if small_chip(ui, "Désinstaller", false, DANGER).clicked() {
                                    do_uninstall_svc = true;
                                }
                                badge(ui, "Service actif (externe)", WARN);
                            }
                            (ServiceState::Pending, _) => {
                                badge(ui, "Transition…", WARN);
                            }
                        }
                    });
                });
            }
        });

        if do_download {
            self.core.virtual_cables.download_and_install_driver();
        }
        if do_refresh {
            self.core.virtual_cables.refresh_environment();
            self.core.request_devices(true, false);
        }
        if do_resync {
            self.core.virtual_cables.resync();
        }
        if let Some((name, auto_iso)) = create_name {
            self.core.create_virtual_cable(name, auto_iso);
        }
        if let Some((serial, name)) = remove_cable {
            self.core.delete_virtual_cable(&serial, &name);
        }
        if let Some(rid) = isolate_id {
            self.core.isolate_on_device_id(&rid, false);
        }
        if let Some(cid) = add_input_id {
            self.core
                .add_endpoint_route(CaptureTarget::Input { device_id: cid });
        }
        if do_install_svc {
            self.core.virtual_cables.install_service();
        }
        if do_start_svc {
            self.core.virtual_cables.start_service();
        }
        if do_uninstall_svc {
            self.core.virtual_cables.uninstall_service();
        }
    }

    fn failed_view(&mut self, ui: &mut Ui, id: &str) {
        let Some(f) = self.core.failed.iter().find(|f| f.id == id) else {
            return;
        };
        let name = self.core.output_display_name(id);
        let full = self.core.device_full_name(id);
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
            self.core.retry_failed(id, false);
        } else if drop_it {
            self.remove_failed(id);
        }
    }

    fn detail_view(&mut self, ui: &mut Ui, id: &str) {
        let Some(ctl) = self.core.engine.output_control(id) else {
            return;
        };
        let accent = accent_for(id);
        let full = self.core.device_full_name(id);
        let mut remove_requested = false;

        // Alias editable
        let default_name = self.core.device_name(id);
        let dev_snapshot = self.core.device_info(id).cloned();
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
            let live_info = ctl.info();
            if let Some(info) = &live_info {
                badge(ui, info.mode_label.clone(), accent);
                badge(ui, format!("Flux : {}", info.format_label), OK);
            } else {
                badge(ui, "démarrage…", WARN);
            }
            if let Some(dev) = &dev_snapshot {
                let show_win_cur = live_info
                    .as_ref()
                    .map(|i| !i.mode_label.starts_with("Exclusif"))
                    .unwrap_or(true);
                if show_win_cur {
                    if let Some(cur) = dev.format {
                        badge(ui, format!("Sortie : {}", cur.quality_label()), OK);
                    }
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
        if let Some(dev) = self.core.device_info(id) {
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
                    "DSP {} kHz · 64 bits · {} · période {} · tampon {} · marge {}",
                    crate::audio::format::format_khz(info.sample_rate),
                    info.format_label,
                    fmt_ms(info.period_ms()),
                    fmt_ms(info.buffer_ms()),
                    fmt_ms(info.target_lag_ms),
                ))
                .size(11.0)
                .color(DIM),
            );
        }

        // Sources reçues
        let app_ov = self.core.engine.has_individual_app_routes();
        let incoming: Vec<String> = self
            .core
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
        let Some(t) = &self.core.toast else {
            return;
        };
        if t.at.elapsed() > Duration::from_secs(7) {
            self.core.toast = None;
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
        self.core.poll_background_events(false, self.hidden);
        if self.hidden {
            self.core.drain_apps();
            self.core.autosave_settings();
            if self.core.pending_restore.is_some() {
                ctx.request_repaint_after(Duration::from_millis(200));
            } else {
                if let Some(wait) = self.core.next_failed_retry_wait() {
                    ctx.request_repaint_after(wait);
                }
                if self.core.engine.has_individual_app_routes() {
                    if !self.core.apps_refreshing
                        && self.core.apps_last_poll.elapsed() >= Duration::from_millis(2500)
                    {
                        self.core.request_apps();
                    }
                    ctx.request_repaint_after(Duration::from_millis(2500));
                }
            }
            return;
        }
        self.poll_foreground_events();
        self.top_bar(ctx);
        self.sidebar(ctx);
        self.main_area(ctx);
        self.diagnostics_window(ctx);
        self.toast_ui(ctx);
        self.core.autosave_settings();
        ctx.request_repaint_after(Duration::from_millis(40));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Ne jamais rappeler `current_settings()` après `engine.shutdown()`,
        // sinon `outputs` serait vide et écraserait `settings.json`.
        self.core.shutdown();
    }
}

fn make_icon() -> egui::IconData {
    egui::IconData {
        rgba: crate::icon::rgba(),
        width: crate::icon::SIZE,
        height: crate::icon::SIZE,
    }
}

fn build_native_options(window_size: Option<[f32; 2]>, window_pos: Option<[f32; 2]>) -> eframe::NativeOptions {
    let size = window_size.unwrap_or([1200.0, 720.0]);
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(size)
        .with_min_inner_size([860.0, 560.0])
        .with_title("DFW Audio Router")
        .with_app_id("dfw-audio-router")
        .with_icon(make_icon());
    if let Some(pos) = window_pos {
        viewport = viewport.with_position(pos);
    }
    eframe::NativeOptions {
        viewport,
        centered: window_pos.is_none(),
        ..Default::default()
    }
}

pub fn run(start_minimized: bool) -> eframe::Result<()> {
    let saved = match Settings::load() {
        Ok(s) => s,
        Err(e) => {
            logger::error(format!("Chargement des réglages : {e}"));
            None
        }
    };
    if start_minimized {
        return match run_headless(saved) {
            HeadlessExit::Quit => Ok(()),
            HeadlessExit::OpenUi(core) => {
                let options = build_native_options(core.window_size, core.window_pos);
                eframe::run_native(
                    "DFW Audio Router",
                    options,
                    Box::new(move |cc| Ok(Box::new(App::from_core(cc, *core)))),
                )
            }
        };
    }
    let options = build_native_options(
        saved.as_ref().and_then(|s| s.window_size),
        saved.as_ref().and_then(|s| s.window_pos),
    );
    eframe::run_native(
        "DFW Audio Router",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, saved)))),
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
