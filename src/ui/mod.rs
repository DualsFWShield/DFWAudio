//! Interface graphique native (peak-rust + hôte winit/softbuffer) — routage live
//! multi-sorties et par application individuelle, isolation anti-écho, profils,
//! EQ 5 bandes, crossover 20 Hz–20 kHz (12/24 dB/oct), courbe de volume perceptive.

mod runtime;
mod theme;
mod widgets;

use crate::audio::capture::CaptureTarget;
use crate::audio::devices::{device_matches_cable_name, DeviceInfo};
use crate::audio::isolation::IsolationStatus;
use crate::audio::output::{LatencyMode, StreamMode, TestSignal, MAX_GAIN};
use crate::audio::sessions::pretty_exe_name;
use crate::audio::volume::output_slider_to_gain;
use crate::autostart;
use crate::filter::{
    EqPreset, FilterSlope, EQ_BANDS, EQ_MAX_HZ, EQ_MIN_HZ, HPF_MAX_HZ, HPF_MIN_HZ, LPF_MAX_HZ,
    LPF_MIN_HZ, NOTCH_MAX_DB, NOTCH_MAX_HZ, NOTCH_MAX_Q, NOTCH_MIN_DB, NOTCH_MIN_HZ, NOTCH_MIN_Q,
};
use crate::logger;
use crate::settings::{Profile, Settings};
use crate::tray::TrayAction;
use crate::updater::{self, DownloadEvent, ReleaseUpdate, UpdateStatus};
use crossbeam_channel::{unbounded, Receiver};
use dfw_virtual_cables::embedded::{CableRunMode, CableStatusSnapshot, ServiceState, StatusTone};
use peak_rust::prelude::*;
use peak_rust::render::{ellipsize, line_height, measure, wrap, Weight};
use runtime::{
    match_device_for_rule, run_headless_loop, trim_process_working_set, ActiveView, AppCore,
    HeadlessExit, ToastKind, WakeSignal, APPS_POLL_INTERVAL,
};
use std::collections::HashMap;
use std::error::Error;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use theme::*;
use widgets::*;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon as WinitCursor, Icon as WinitWindowIcon, Window, WindowId};

const FRAME: Duration = Duration::from_micros(16_600);
const MIN_W: f32 = 860.0;
const MIN_H: f32 = 560.0;

type Surface = softbuffer::Surface<Rc<Window>, Rc<Window>>;

enum UserEvent {
    Wake,
}

enum UpdateCheckState {
    Idle,
    Checking,
    Done(Result<UpdateStatus, String>),
    Downloading {
        release: ReleaseUpdate,
        downloaded: u64,
        total: u64,
        cancel: Arc<AtomicBool>,
    },
    Installing {
        latest: String,
    },
    DownloadError {
        release: ReleaseUpdate,
        message: String,
    },
}

const fn colorref(c: Color) -> u32 {
    (c.r as u32) | ((c.g as u32) << 8) | ((c.b as u32) << 16)
}

/// Colore la barre de titre et la bordure Windows 11/10 via DWM pour fondre
/// l'entête système dans le bandeau supérieur de l'application (`PANEL`).
fn apply_titlebar_theme(hwnd: isize) {
    #[cfg(windows)]
    if hwnd != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
        };
        let h = HWND(hwnd as _);
        let dark: i32 = 1;
        let caption = colorref(PANEL);
        let text = colorref(TEXT);
        let border = colorref(BORDER);
        unsafe {
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_CAPTION_COLOR,
                (&caption as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_TEXT_COLOR,
                (&text as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_BORDER_COLOR,
                (&border as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

fn fmt_mb(bytes: u64) -> String {
    format!("{:.1} Mo", bytes as f64 / (1024.0 * 1024.0)).replace('.', ",")
}

// ---------------------------------------------------------------- petits utilitaires de mise en page

/// Texte cliquable sur une ligne (tronqué), renvoie la réponse d'interaction.
fn link_text(
    ui: &mut Ui,
    width: f32,
    s: &str,
    size: f32,
    weight: Weight,
    color: Color,
) -> Response {
    let id = ui.id();
    let width = width.max(0.0);
    let rect = ui.allocate(vec2(width, line_height(size).max(20.0)));
    let mut resp = ui.interact(id, rect);
    let shown = ellipsize(s, size, weight, width);
    let ink = if resp.hovered {
        color.mix(TEXT, 0.5)
    } else {
        color
    };
    ui.text_in(rect, &shown, size, weight, ink, Align::Left);
    if resp.hovered {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.changed = resp.clicked;
    resp
}

/// Bloc compact : réserve la hauteur, dessine le fond puis le contenu dans une
/// colonne intérieure (padding horizontal `pad_x`, vertical `pad_y`).
fn panel_block<R>(
    ui: &mut Ui,
    height: f32,
    fill: Color,
    border: Color,
    radius: f32,
    pad: f32,
    f: impl FnOnce(&mut Ui) -> R,
) -> R {
    let outer = ui.allocate(vec2(ui.available_width(), height));
    ui.fill(outer, radius, fill);
    ui.stroke(outer, radius, 1.0, border);
    let inner = Rect::new(
        outer.x + pad,
        outer.y + pad,
        (outer.w - pad * 2.0).max(0.0),
        (outer.h - pad * 2.0).max(0.0),
    );
    ui.at(inner, f)
}

/// Ligne compacte : fond arrondi et contenu dans une `row` centrée verticalement.
fn panel_row<R>(
    ui: &mut Ui,
    height: f32,
    fill: Color,
    border: Color,
    radius: f32,
    pad_x: f32,
    f: impl FnOnce(&mut Ui) -> R,
) -> R {
    let outer = ui.allocate(vec2(ui.available_width(), height));
    ui.fill(outer, radius, fill);
    ui.stroke(outer, radius, 1.0, border);
    let inner = Rect::new(
        outer.x + pad_x,
        outer.y,
        (outer.w - pad_x * 2.0).max(0.0),
        outer.h,
    );
    ui.row_at(inner, f)
}

/// Titre de vue (22 px) suivi d'un sous-titre replié.
fn view_header(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.paragraph(title, 22.0, Weight::Semibold, TEXT, Align::Left);
    ui.paragraph(subtitle, 12.0, Weight::Regular, MUTED, Align::Left);
}

/// Dimensions logiques de la fenêtre (pour mémoriser la géométrie).
fn window_logical_geometry(window: &Window) -> (Option<[f32; 2]>, Option<[f32; 2]>) {
    let scale = window.scale_factor() as f32;
    let size = window.inner_size();
    let size_l = if size.width >= 1 && size.height >= 1 {
        let w = (size.width as f32 / scale).round();
        let h = (size.height as f32 / scale).round();
        (w >= 640.0 && h >= 420.0).then_some([w, h])
    } else {
        None
    };
    let pos_l = window.outer_position().ok().and_then(|p| {
        let x = (p.x as f32 / scale).round();
        let y = (p.y as f32 / scale).round();
        (x > -3000.0 && y > -3000.0).then_some([x, y])
    });
    (size_l, pos_l)
}

/// Ligne « libellé + interrupteur » ; renvoie la nouvelle valeur si basculé.
fn toggle_row(ui: &mut Ui, label: &str, value: bool, tip: Option<&str>) -> Option<bool> {
    let w = ui.available_width();
    let label_w = (w - 46.0 - 8.0).max(40.0);
    ui.row(|ui| {
        let rect = text_fixed(ui, label_w, label, 11.5, Weight::Regular, TEXT);
        if let Some(t) = tip {
            let id = ui.id();
            let resp = ui.sense(id, rect);
            ui.tooltip(&resp, t);
        }
        push_right(ui, 46.0);
        compact_toggle(ui, value)
    })
}

// ---------------------------------------------------------------- hôte winit

struct Host<'a> {
    runtime: Option<Runtime>,
    core: &'a mut AppCore,
    window: Option<(Rc<Window>, Surface)>,
    modifiers: ModifiersState,
    clipboard: Option<arboard::Clipboard>,
    last_frame: Instant,
    last_tick: Instant,
    opened_at: Instant,
    animating: bool,
    /// Le contenu de la fenêtre a été perdu et doit être représenté.
    exposed: bool,
    error: Option<Box<dyn Error>>,

    smooth_peaks: HashMap<String, f32>,
    frame_vc_snapshot: Option<CableStatusSnapshot>,
    frame_isolation: IsolationStatus,
    frame_interval: Duration,
    pending_pointer: Option<Vec2>,
    redraw_requested: bool,
    scroll_pending: f32,
    scroll_last_time: Instant,
    manual_exe_input: String,
    new_cable_name: String,
    new_switch_pattern: String,
    alias_edits: HashMap<String, String>,
    new_profile_name: String,
    profile_menu_open: bool,
    escape_pressed: bool,
    show_diagnostics: bool,
    update_state: UpdateCheckState,
    update_silent: bool,
    update_rx: Option<Receiver<Result<UpdateStatus, String>>>,
    download_rx: Option<Receiver<DownloadEvent>>,
    ui_hidden: bool,
    awaiting_destroy: bool,
    destroy_deadline: Option<Instant>,
    headless_next_wake: Instant,
    quit_requested: bool,
    main_hwnd: isize,
}

fn bind_wake_proxy(wake: &WakeSignal, proxy: EventLoopProxy<UserEvent>) {
    let proxy = Arc::new(parking_lot::Mutex::new(proxy));
    wake.set(Arc::new(move || {
        let _ = proxy.lock().send_event(UserEvent::Wake);
    }));
}

impl<'a> Host<'a> {
    fn from_core(core: &'a mut AppCore, proxy: EventLoopProxy<UserEvent>) -> Self {
        // Branche le proxy sur le WakeSignal EXISTANT afin que tous les threads
        // (moteur audio, master volume, tray, hotplug, câbles virtuels) réveillent
        // la nouvelle fenêtre à chaque réouverture depuis le tray.
        bind_wake_proxy(&core.wake, proxy);
        let main_hwnd = crate::tray::find_main_window();
        if main_hwnd != 0 {
            crate::tray::set_main_window(main_hwnd);
            core.virtual_cables.set_main_window(main_hwnd);
        }
        // Complète l'énumération (entrées + capacités matérielles) en arrière-plan
        // sans interrompre les sorties audio déjà actives.
        core.request_devices(true, false);
        core.request_apps();
        let now = Instant::now();
        Self {
            runtime: Some(Runtime::new(theme())),
            core,
            window: None,
            modifiers: ModifiersState::empty(),
            clipboard: arboard::Clipboard::new().ok(),
            last_frame: now,
            last_tick: now - Duration::from_secs(1),
            opened_at: now,
            animating: false,
            exposed: true,
            error: None,
            smooth_peaks: HashMap::new(),
            frame_vc_snapshot: None,
            frame_isolation: IsolationStatus::NoDefaultDevice,
            frame_interval: FRAME,
            pending_pointer: None,
            redraw_requested: false,
            scroll_pending: 0.0,
            scroll_last_time: now,
            manual_exe_input: String::new(),
            new_cable_name: String::new(),
            new_switch_pattern: String::new(),
            alias_edits: HashMap::new(),
            new_profile_name: String::new(),
            profile_menu_open: false,
            escape_pressed: false,
            show_diagnostics: false,
            update_state: UpdateCheckState::Idle,
            update_silent: false,
            update_rx: None,
            download_rx: None,
            ui_hidden: false,
            awaiting_destroy: false,
            destroy_deadline: None,
            headless_next_wake: now,
            quit_requested: false,
            main_hwnd,
        }
    }

    /// Masque puis libère la fenêtre, la surface `softbuffer`, le `Runtime`
    /// `peak-rust` (canvas + cache de glyphes) et le presse-papiers.
    /// `winit` détruit le HWND au tour suivant via `DESTROY_MSG_ID` : il faut
    /// rester dans l'`EventLoop` jusqu'à `WindowEvent::Destroyed`.
    fn destroy_ui(&mut self) {
        if let Some((window, surface)) = self.window.take() {
            if window.is_minimized() != Some(true) {
                let (size, pos) = window_logical_geometry(&window);
                if size.is_some() {
                    self.core.window_size = size;
                }
                if pos.is_some() {
                    self.core.window_pos = pos;
                }
            }
            window.set_visible(false);
            drop(surface);
            drop(window);
            self.awaiting_destroy = true;
        }
        self.core.save_if_dirty();
        self.runtime = None;
        self.clipboard = None;
        self.animating = false;
        self.exposed = false;
        self.modifiers = ModifiersState::empty();
        self.smooth_peaks.clear();
        self.smooth_peaks.shrink_to_fit();
        self.alias_edits.clear();
        self.alias_edits.shrink_to_fit();
        self.core.capture.clear();
        self.core.capture.shrink_to_fit();
        self.frame_vc_snapshot = None;
        self.pending_pointer = None;
        self.redraw_requested = false;
        self.scroll_pending = 0.0;
        widgets::clear_ui_caches();
        self.main_hwnd = 0;
        crate::tray::set_main_window(0);
        self.core.virtual_cables.set_main_window(0);
    }

    fn hide_to_tray(&mut self) {
        if self.ui_hidden {
            return;
        }
        self.ui_hidden = true;
        self.destroy_ui();
        self.headless_next_wake = Instant::now();
        if !self.awaiting_destroy {
            trim_process_working_set();
            logger::info("Fenêtre détruite (mode arrière-plan tray, RAM libérée).");
        }
    }

    fn begin_quit(&mut self, events: &ActiveEventLoop) {
        self.quit_requested = true;
        if self.window.is_some() {
            self.destroy_ui();
            self.destroy_deadline = Some(Instant::now() + Duration::from_millis(300));
        } else if self.awaiting_destroy {
            self.destroy_deadline
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(300));
        } else {
            events.exit();
        }
    }

    fn reopen_ui(&mut self, events: &ActiveEventLoop) {
        self.ui_hidden = false;
        self.destroy_deadline = None;
        self.runtime = Some(Runtime::new(theme()));
        self.clipboard = arboard::Clipboard::new().ok();
        self.core.request_devices(true, false);
        self.core.request_apps();
        if let Err(e) = self.open(events) {
            self.error = Some(e);
            events.exit();
        }
    }

    fn open(&mut self, events: &ActiveEventLoop) -> Result<(), Box<dyn Error>> {
        let (size, pos) = (
            self.core.window_size.unwrap_or([1200.0, 720.0]),
            self.core.window_pos,
        );
        let icon = WinitWindowIcon::from_rgba(
            crate::icon::rgba(),
            crate::icon::SIZE,
            crate::icon::SIZE,
        )
        .ok();
        let mut attributes = Window::default_attributes()
            .with_title("DFW Audio Router")
            .with_inner_size(LogicalSize::new(size[0], size[1]))
            .with_min_inner_size(LogicalSize::new(MIN_W, MIN_H))
            .with_resizable(true)
            .with_visible(false)
            .with_window_icon(icon);
        if let Some(mon) = events.primary_monitor() {
            if let Some(mhz) = mon.refresh_rate_millihertz() {
                let hz = (mhz as f64 / 1000.0).clamp(60.0, 165.0);
                self.frame_interval = Duration::from_secs_f64(1.0 / hz);
            }
            let scale = mon.scale_factor() as f32;
            let mpos = mon.position();
            let msize = mon.size();
            let (mx, my) = (mpos.x as f32 / scale, mpos.y as f32 / scale);
            let (mw, mh) = (msize.width as f32 / scale, msize.height as f32 / scale);
            // Position enregistrée ramenée dans l'écran principal si la configuration a changé.
            let (x, y) = match pos {
                Some(p) => (
                    p[0].clamp(mx, (mx + mw - 160.0).max(mx)),
                    p[1].clamp(my, (my + mh - 120.0).max(my)),
                ),
                None => (
                    mx + (mw - size[0]) * 0.5,
                    my + (mh - size[1]) * 0.5,
                ),
            };
            attributes = attributes.with_position(LogicalPosition::new(x, y));
        } else if let Some(p) = pos {
            attributes = attributes.with_position(LogicalPosition::new(p[0], p[1]));
        }
        let window = Rc::new(events.create_window(attributes)?);
        let context = softbuffer::Context::new(window.clone())?;
        let surface = softbuffer::Surface::new(&context, window.clone())?;

        if let Ok(handle) = window.window_handle() {
            if let RawWindowHandle::Win32(h) = handle.as_raw() {
                let hwnd = h.hwnd.get() as isize;
                self.main_hwnd = hwnd;
                apply_titlebar_theme(hwnd);
                crate::tray::set_main_window(hwnd);
                self.core.virtual_cables.set_main_window(hwnd);
                window.set_visible(true);
                crate::tray::focus_window(hwnd);
            }
        } else {
            window.set_visible(true);
        }

        window.request_redraw();
        self.window = Some((window, surface));
        self.exposed = true;
        self.opened_at = Instant::now();
        if self.core.auto_check_updates && !self.core.update_checked_once {
            self.core.update_checked_once = true;
            self.start_update_check(true);
        }
        Ok(())
    }

    fn redraw(&mut self) -> Result<(), Box<dyn Error>> {
        let Some(mut runtime) = self.runtime.take() else {
            return Ok(());
        };
        let Some((window, _)) = self.window.as_ref() else {
            self.runtime = Some(runtime);
            return Ok(());
        };
        let size = window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            // Réduite dans la barre des tâches : rien à dessiner.
            self.runtime = Some(runtime);
            self.animating = false;
            return Ok(());
        };
        let scale = window.scale_factor() as f32;
        let now = Instant::now();
        let dt = if self.animating || self.scroll_pending.abs() > 0.25 {
            (now - self.last_frame).as_secs_f32().min(0.05)
        } else {
            // Réveil depuis l'inactivité : avancer d'une seule image nominale.
            self.frame_interval.as_secs_f32()
        };
        self.last_frame = now;

        // Flush des déplacements souris coalescés (évite 1000 Hz d'événements en file).
        if let Some(pos) = self.pending_pointer.take() {
            runtime.event(Event::PointerMoved(pos));
        }

        // Lissage exponentiel de la molette au rythme natif du moniteur (tau = 28 ms).
        let scroll_dt = now.duration_since(self.scroll_last_time).as_secs_f32().min(0.05);
        self.scroll_last_time = now;
        let mut scroll_animating = false;
        if self.scroll_pending.abs() > 0.25 {
            let alpha = 1.0 - (-scroll_dt / 0.028).exp();
            let step = self.scroll_pending * alpha;
            runtime.event(Event::Scroll(step));
            self.scroll_pending -= step;
            if self.scroll_pending.abs() <= 0.25 {
                runtime.event(Event::Scroll(self.scroll_pending));
                self.scroll_pending = 0.0;
            } else {
                scroll_animating = true;
            }
        }

        self.frame_vc_snapshot = Some(self.core.virtual_cables.snapshot());
        self.frame_isolation = self.core.isolation.status_fast(&self.core.render, &self.core.order);

        let output = runtime.frame(
            size.width as f32 / scale,
            size.height as f32 / scale,
            scale,
            dt,
            |ui| self.build_ui(ui),
        );
        self.runtime = Some(runtime);
        self.redraw_requested = false;
        self.animating = output.animating || scroll_animating;
        if let (Some(text), Some(clipboard)) = (output.copied, self.clipboard.as_mut()) {
            // Un presse-papiers occupé ne doit pas arrêter l'application.
            let _ = clipboard.set_text(text);
        }

        let cursor = match output.cursor {
            CursorIcon::Default => WinitCursor::Default,
            CursorIcon::Pointer => WinitCursor::Pointer,
            CursorIcon::Text => WinitCursor::Text,
        };
        if let Some((window, surface)) = self.window.as_mut() {
            window.set_cursor(cursor);
            if output.redrawn || self.exposed {
                surface.resize(width, height)?;
                let mut buffer = surface.buffer_mut()?;
                let Some(runtime) = self.runtime.as_ref() else {
                    return Ok(());
                };
                let canvas = runtime.canvas();
                let (cw, ch) = (canvas.width(), canvas.height());
                let (bw, bh) = (size.width as usize, size.height as usize);
                if cw == bw && ch == bh {
                    // Chemin rapide plat (auto-vectorisable) quand les dimensions correspondent.
                    for (out, p) in buffer.iter_mut().zip(canvas.pixels().chunks_exact(4)) {
                        *out = u32::from(p[0]) << 16 | u32::from(p[1]) << 8 | u32::from(p[2]);
                    }
                } else if cw > 0 && ch > 0 {
                    for y in 0..bh {
                        let row = &mut buffer[y * bw..][..bw];
                        let source = y.min(ch - 1) * cw;
                        for (x, out) in row.iter_mut().enumerate() {
                            let i = (source + x.min(cw - 1)) * 4;
                            let p = &canvas.pixels()[i..i + 3];
                            *out = u32::from(p[0]) << 16
                                | u32::from(p[1]) << 8
                                | u32::from(p[2]);
                        }
                    }
                }
                window.pre_present_notify();
                buffer.present()?;
                self.exposed = false;
            }
        }
        Ok(())
    }

    fn request_redraw_coalesced(&mut self) {
        if !self.redraw_requested {
            if let Some((window, _)) = &self.window {
                window.request_redraw();
                self.redraw_requested = true;
            }
        }
    }

    fn send(&mut self, event: Event) {
        if let Some(runtime) = self.runtime.as_mut() {
            if let Some(pos) = self.pending_pointer.take() {
                runtime.event(Event::PointerMoved(pos));
            }
            runtime.event(event);
        }
        self.request_redraw_coalesced();
    }

    fn keyboard(&mut self, key: &WinitKey, text: Option<&str>) {
        if matches!(key, WinitKey::Named(NamedKey::Escape)) {
            self.escape_pressed = true;
        }
        let shift = self.modifiers.shift_key();
        let command = self.modifiers.control_key() || self.modifiers.super_key();
        if command && !self.modifiers.alt_key() {
            if let WinitKey::Character(c) = key {
                match c.to_lowercase().as_str() {
                    "a" => self.send(Event::Key(Key::SelectAll)),
                    "c" => self.send(Event::Key(Key::Copy)),
                    "x" => self.send(Event::Key(Key::Cut)),
                    "v" => {
                        if let Some(t) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) {
                            self.send(Event::Paste(t));
                        }
                    }
                    _ => {}
                }
                return;
            }
        }
        // Ctrl sous Windows/Linux, Option sur macOS.
        let word = self.modifiers.control_key() || self.modifiers.alt_key();
        let named = match key {
            WinitKey::Named(NamedKey::ArrowLeft) if shift => Some(Key::SelectLeft),
            WinitKey::Named(NamedKey::ArrowRight) if shift => Some(Key::SelectRight),
            WinitKey::Named(NamedKey::Home) if shift => Some(Key::SelectHome),
            WinitKey::Named(NamedKey::End) if shift => Some(Key::SelectEnd),
            WinitKey::Named(NamedKey::ArrowLeft) if word => Some(Key::WordLeft),
            WinitKey::Named(NamedKey::ArrowRight) if word => Some(Key::WordRight),
            WinitKey::Named(NamedKey::Backspace) if word => Some(Key::DeleteWordBack),
            WinitKey::Named(NamedKey::Delete) if word => Some(Key::DeleteWordForward),
            WinitKey::Named(NamedKey::Enter) if shift => Some(Key::NewLine),
            WinitKey::Named(NamedKey::Enter) => Some(Key::Enter),
            WinitKey::Named(NamedKey::Backspace) => Some(Key::Backspace),
            WinitKey::Named(NamedKey::Delete) => Some(Key::Delete),
            WinitKey::Named(NamedKey::ArrowLeft) => Some(Key::Left),
            WinitKey::Named(NamedKey::ArrowRight) => Some(Key::Right),
            WinitKey::Named(NamedKey::ArrowUp) => Some(Key::Up),
            WinitKey::Named(NamedKey::ArrowDown) => Some(Key::Down),
            WinitKey::Named(NamedKey::Home) => Some(Key::Home),
            WinitKey::Named(NamedKey::End) => Some(Key::End),
            WinitKey::Named(NamedKey::Tab) if shift => Some(Key::BackTab),
            WinitKey::Named(NamedKey::Tab) => Some(Key::Tab),
            WinitKey::Named(NamedKey::Escape) => Some(Key::Escape),
            WinitKey::Named(NamedKey::Space) => Some(Key::Space),
            _ => None,
        };
        if let Some(k) = named {
            self.send(Event::Key(k));
        }
        // Espace est à la fois touche d'activation et caractère.
        if matches!(
            key,
            WinitKey::Character(_) | WinitKey::Named(NamedKey::Space)
        ) {
            if let Some(t) = text {
                self.send(Event::Text(t.to_string()));
            }
        }
    }

    // ------------------------------------------------------------ racine

    fn build_ui(&mut self, ui: &mut Ui) {
        let screen = ui.screen();
        let (w, h) = (screen.w, screen.h);
        if self.profile_menu_open {
            self.profiles_modal(ui);
            return;
        }
        if self.show_diagnostics && self.escape_pressed {
            self.show_diagnostics = false;
        }
        self.escape_pressed = false;
        if w < 10.0 || h < 10.0 {
            return;
        }

        // Fonds : barre supérieure, colonne gauche, séparateurs.
        ui.fill(Rect::new(0.0, 0.0, w, 56.0), 0.0, PANEL);
        ui.fill(Rect::new(0.0, 55.5, w, 1.0), 0.0, BORDER);
        let side_h = (h - 56.0).max(0.0);
        ui.fill(Rect::new(0.0, 56.0, 308.0, side_h), 0.0, PANEL);
        ui.fill(Rect::new(307.5, 56.0, 1.0, side_h), 0.0, BORDER);

        self.top_bar(ui, Rect::new(14.0, 0.0, (w - 28.0).max(0.0), 56.0), w);

        let sb_h = (h - 56.0 - 24.0).max(0.0);
        ui.at(Rect::new(14.0, 68.0, 280.0, sb_h), |ui| {
            ui.scroll(sb_h, false, |ui| self.sidebar_content(ui));
        });

        let main_area = Rect::new(326.0, 72.0, (w - 326.0 - 18.0).max(0.0), (h - 88.0).max(0.0));
        // Un défilement propre à chaque vue : changer de page repart en haut.
        let view_key = if self.show_diagnostics {
            "diag".to_string()
        } else {
            match &self.core.view {
                ActiveView::Sources => "sources".to_string(),
                ActiveView::Output(id) => format!("out:{id}"),
                ActiveView::Failed(id) => format!("failed:{id}"),
            }
        };
        ui.at(main_area, |ui| {
            let scroll_h = main_area.h;
            ui.keyed(("main_scroll", view_key.as_str()), |ui| {
                ui.scroll(scroll_h, false, |ui| {
                    if self.show_diagnostics {
                        self.diagnostics_view(ui);
                        return;
                    }
                    match self.core.view.clone() {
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
                    }
                });
            });
        });

        self.toast_ui(ui, w, h);
    }

    // ------------------------------------------------------------ barre supérieure

    fn top_bar(&mut self, ui: &mut Ui, area: Rect, w: f32) {
        let compact = w < 960.0;
        let show_subtitle = w >= 1180.0;
        let lat_labels: [&str; 3] = if compact {
            ["Basse", "Équil.", "Stable"]
        } else {
            ["Basse", "Équilibré", "Stable"]
        };
        let lat_modes = [LatencyMode::Low, LatencyMode::Balanced, LatencyMode::Safe];
        let stream_labels = ["Partagé", "Exclusif"];
        let stream_modes = [StreamMode::Shared, StreamMode::Exclusive];
        let raw_profile = self
            .core
            .active_profile
            .clone()
            .unwrap_or_else(|| "Profils".into());
        let prof_short = ellipsize(
            &raw_profile,
            12.0,
            Weight::Medium,
            if compact { 46.0 } else { 68.0 },
        );
        let prof_btn = format!("{prof_short} ▾");
        let update_chip_label: Option<String> = match &self.update_state {
            UpdateCheckState::Done(Ok(UpdateStatus::Available(rel))) => {
                Some(ellipsize(&format!("MAJ {}", rel.tag), 12.0, Weight::Medium, 92.0).into_owned())
            }
            UpdateCheckState::Downloading {
                downloaded, total, ..
            } => {
                let pct = if *total > 0 {
                    ((*downloaded as f64 / *total as f64) * 100.0).round() as u32
                } else {
                    0
                };
                Some(format!("MAJ {pct} %"))
            }
            UpdateCheckState::DownloadError { .. } => Some("MAJ !".to_string()),
            _ => None,
        };

        let stream_w = topbar_segmented_w(&stream_labels, compact);
        let lat_w = topbar_segmented_w(&lat_labels, compact);
        let prof_w = topbar_btn_w(&prof_btn);
        let refresh_w = topbar_btn_w("Actualiser");
        let update_w = update_chip_label.as_deref().map(topbar_btn_w).unwrap_or(0.0);
        let info_w = topbar_btn_w("Infos");
        let quit_w = topbar_btn_w("Quitter");
        let n_children = 9 + usize::from(update_chip_label.is_some());
        let right_w = stream_w
            + lat_w
            + prof_w
            + refresh_w
            + update_w
            + info_w
            + quit_w
            + 3.0
            + (n_children - 1) as f32 * 8.0;

        let block_w = if show_subtitle {
            222.0
        } else if compact {
            130.0
        } else {
            150.0
        };
        ui.row_at(area, |ui| {
            logo(ui, 32.0);
            let rect = ui.allocate(vec2(block_w, 36.0));
            ui.text_in(
                Rect::new(rect.x, rect.y, rect.w, 20.0),
                "DFW Audio Router",
                15.5,
                Weight::Semibold,
                TEXT,
                Align::Left,
            );
            if show_subtitle {
                let sub = format!(
                    "v{} · Live multi-sorties & par application",
                    env!("CARGO_PKG_VERSION")
                );
                ui.text_in(
                    Rect::new(rect.x, rect.y + 20.0, rect.w, 14.0),
                    &sub,
                    10.0,
                    Weight::Regular,
                    DIM,
                    Align::Left,
                );
            }
            push_right(ui, right_w + 8.0);

            // Groupe 1 : Mode WASAPI
            let clicked_stream = ui.keyed("tb_stream", |ui| {
                topbar_segmented(
                    ui,
                    &[
                        (
                            stream_labels[0],
                            self.core.engine.stream_mode == StreamMode::Shared,
                            VIOLET,
                            StreamMode::Shared.description(),
                        ),
                        (
                            stream_labels[1],
                            self.core.engine.stream_mode == StreamMode::Exclusive,
                            WARN,
                            StreamMode::Exclusive.description(),
                        ),
                    ],
                    compact,
                )
            });
            if let Some(i) = clicked_stream {
                let mode = stream_modes[i];
                if self.core.engine.stream_mode != mode {
                    if mode == StreamMode::Exclusive {
                        if let Some(name) = self.core.default_output_active_name() {
                            self.core.set_error(format!(
                                "Mode exclusif impossible : « {name} » est la sortie par défaut Windows et cela bloquerait toutes les autres applications. Retirez-la des sorties actives ou utilisez le mode partagé."
                            ));
                        } else if let Err(e) = self.core.engine.set_stream_mode(mode) {
                            self.core.set_error(format!("Mode de flux : {e}"));
                        }
                    } else if let Err(e) = self.core.engine.set_stream_mode(mode) {
                        self.core.set_error(format!("Mode de flux : {e}"));
                    }
                }
            }

            topbar_sep(ui);

            // Groupe 2 : Latence
            let clicked_lat = ui.keyed("tb_latency", |ui| {
                topbar_segmented(
                    ui,
                    &[
                        (
                            lat_labels[0],
                            self.core.engine.latency == LatencyMode::Low,
                            ACCENT,
                            LatencyMode::Low.description(),
                        ),
                        (
                            lat_labels[1],
                            self.core.engine.latency == LatencyMode::Balanced,
                            ACCENT,
                            LatencyMode::Balanced.description(),
                        ),
                        (
                            lat_labels[2],
                            self.core.engine.latency == LatencyMode::Safe,
                            ACCENT,
                            LatencyMode::Safe.description(),
                        ),
                    ],
                    compact,
                )
            });
            if let Some(i) = clicked_lat {
                let mode = lat_modes[i];
                if self.core.engine.latency != mode {
                    if let Err(e) = self.core.engine.set_latency_mode(mode) {
                        self.core.set_error(format!("Latence : {e}"));
                    }
                }
            }

            topbar_sep(ui);

            // Groupe 3 : Profil
            let r = topbar_btn(ui, &prof_btn, self.profile_menu_open, OK, true);
            let tip = format!("Profils : {raw_profile} (charger, enregistrer, importer/exporter)");
            ui.tooltip(&r, &tip);
            if r.clicked {
                self.profile_menu_open = true;
            }

            topbar_sep(ui);

            // Groupe 4 : Actions & navigation
            let r = topbar_btn(ui, "Actualiser", false, ACCENT, false);
            ui.tooltip(&r, "Actualiser les périphériques et les applications audio.");
            if r.clicked {
                self.core.request_devices(true, false);
                self.core.request_apps();
            }
            if let Some(lbl) = &update_chip_label {
                let r = topbar_btn(ui, lbl, true, WARN, true);
                ui.tooltip(&r, "Mise à jour disponible — cliquez pour télécharger et installer.");
                if r.clicked {
                    self.show_diagnostics = true;
                }
            }
            let r = topbar_btn(ui, "Infos", self.show_diagnostics, INFO, true);
            ui.tooltip(&r, "Journal de diagnostic, à propos et vérification des mises à jour.");
            if r.clicked {
                self.show_diagnostics = !self.show_diagnostics;
            }
            let r = topbar_btn(ui, "Quitter", false, DANGER, true);
            ui.tooltip(
                &r,
                "Arrête proprement le moteur et restaure la sortie par défaut Windows.",
            );
            if r.clicked {
                self.quit_requested = true;
            }
        });
    }

    // ------------------------------------------------------------ colonne gauche

    fn master_card(&mut self, ui: &mut Ui) {
        let volume = self.core.master.volume();
        let muted = self.core.master.is_muted();
        let tracking = self.core.master.available();
        ui.keyed("master_card", |ui| {
            fast_card(ui, |ui| {
                section_label(ui, "Volume master · courbe douce");
                let big = if muted {
                    "Muet".to_string()
                } else {
                    format!("{:.0} %", (volume * 100.0).round())
                };
                let chip_lbl = if muted { "Réactiver" } else { "Muet" };
                let cw = small_chip_w(chip_lbl);
                ui.row(|ui| {
                    let _ = text_fixed(
                        ui,
                        78.0,
                        &big,
                        22.0,
                        Weight::Semibold,
                        if muted { DIM } else { TEXT },
                    );
                    if !muted {
                        let _ = text_fixed(ui, 62.0, &fmt_master_db(volume), 12.0, Weight::Regular, MUTED);
                    }
                    push_right(ui, cw);
                    let r = small_chip(ui, chip_lbl, muted, WARN);
                    ui.tooltip(&r, "Raccourci global : Ctrl+Alt+M");
                    if r.clicked {
                        self.core.master.toggle_mute();
                    }
                });
                let w = ui.available_width();
                let mut v = volume;
                let _ = Slider::new(&mut v, 0.0..=1.0).width(w).show(ui);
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
                text(ui, &hint, 10.0, Weight::Regular, DIM);
            })
        });
    }

    fn isolation_card(&mut self, ui: &mut Ui) {
        let status = self.frame_isolation.clone();
        let vc_driver_ready = self
            .frame_vc_snapshot
            .as_ref()
            .is_some_and(|s| s.driver_installed);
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
        let accent: Color;
        let title: &str;
        let body: String;
        let action: Option<(&str, bool)>;
        match &status {
            IsolationStatus::AlreadyIsolated {
                sink_name,
                is_virtual,
                managed,
            } => {
                accent = OK;
                title = if *is_virtual {
                    "Isolé (câble virtuel)"
                } else {
                    "Isolé (sortie muette)"
                };
                body = format!(
                    "Sortie Windows par défaut : « {sink_name} » (hors sorties DFW, aucun écho)."
                );
                action = if *managed { Some(("Restaurer", false)) } else { None };
            }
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
                accent = WARN;
                title = "Double lecture détectée";
                if use_dfw_cable {
                    body = format!(
                        "« {default_name} » est la sortie par défaut Windows ET une sortie DFW → double lecture. Cliquez pour créer et isoler via le câble virtuel « DFW Audio »."
                    );
                    action = Some(("Isoler", true));
                } else {
                    body = match suggested_sink {
                        Some(s) => format!(
                            "« {default_name} » est la sortie par défaut Windows ET une sortie DFW → double lecture. Cliquez pour isoler via « {} »{}.",
                            s.name,
                            if s.is_virtual { "" } else { " (mis en muet)" }
                        ),
                        None => format!(
                            "« {default_name} » reçoit le son brut ET traité. Installez le câble virtuel intégré dans « Sources & Applis »."
                        ),
                    };
                    action = suggested_sink.as_ref().map(|_| ("Isoler", true));
                }
            }
            IsolationStatus::NoDefaultDevice => {
                accent = DIM;
                title = "Isolation indisponible";
                body = "Aucune sortie par défaut Windows détectée.".to_string();
                action = None;
            }
        }

        let mut clicked_action = false;
        let mut open_cables = false;
        ui.keyed("isolation_card", |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                let action_w = action.map(|(l, _)| small_chip_w(l)).unwrap_or(0.0);
                let title_w = (w - 10.0 - 8.0 - if action.is_some() { action_w + 8.0 } else { 0.0 })
                    .max(60.0);
                ui.row(|ui| {
                    dot(ui, 10.0, accent);
                    let _ = text_fixed(
                        ui,
                        title_w,
                        title,
                        11.5,
                        Weight::Semibold,
                        lighten(accent, 0.25),
                    );
                    if let Some((lbl, highlight)) = action {
                        push_right(ui, action_w);
                        if small_chip(ui, lbl, highlight, accent).clicked {
                            clicked_action = true;
                        }
                    }
                });
                text(ui, &body, 10.5, Weight::Regular, MUTED);
                if show_cable_shortcut
                    && (!matches!(self.core.view, ActiveView::Sources) || self.show_diagnostics)
                {
                    if small_chip(ui, "+ Câble virtuel DFW", false, VIOLET).clicked {
                        open_cables = true;
                    }
                }
            })
        });
        if clicked_action {
            self.core.toggle_isolation(false);
        }
        if open_cables {
            self.core.view = ActiveView::Sources;
            self.show_diagnostics = false;
        }
    }

    fn sidebar_content(&mut self, ui: &mut Ui) {
        self.master_card(ui);
        self.isolation_card(ui);

        if let Some(sw) = self.core.active_switch.clone() {
            let mut suspend = false;
            ui.keyed("active_switch_card", |ui| {
                fast_card(ui, |ui| {
                    let w = ui.available_width();
                    let cw = small_chip_w("Revenir");
                    let tw = (w - 10.0 - 8.0 - cw - 8.0).max(50.0);
                    ui.row(|ui| {
                        dot(ui, 10.0, ACCENT);
                        let _ = text_fixed(
                            ui,
                            tw,
                            "Bascule active",
                            11.5,
                            Weight::Semibold,
                            lighten(ACCENT, 0.25),
                        );
                        push_right(ui, cw);
                        if small_chip(ui, "Revenir", false, ACCENT).clicked {
                            suspend = true;
                        }
                    });
                    text(
                        ui,
                        &format!(
                            "Son redirigé vers « {} » (retour auto dès déconnexion).",
                            sw.device_name
                        ),
                        10.5,
                        Weight::Regular,
                        MUTED,
                    );
                })
            });
            if suspend {
                self.core.suspend_active_switch(false);
            }
        }

        // Navigation principale : Sources & Applis
        let is_sources = !self.show_diagnostics && matches!(self.core.view, ActiveView::Sources);
        let src_routes = self.core.engine.routes().len();
        let nav_label = format!("{src_routes} route{}", if src_routes > 1 { "s" } else { "" });
        let nav_clicked = ui.keyed("nav_sources", |ui| {
            let id = ui.id();
            let avail_w = ui.available_width();
            let rect = ui.allocate(vec2(avail_w, 68.0));
            let resp = ui.interact(id, rect);
            let hover = ui
                .animate(
                    id,
                    0,
                    if resp.hovered { 1.0 } else { 0.0 },
                    SpringKind::Snappy,
                )
                .clamp(0.0, 1.0);
            let fill = if is_sources {
                alpha(ACCENT, 20).mix(CARD_HI, 0.35)
            } else {
                CARD.mix(CARD_HI, hover)
            };
            let stroke = if is_sources {
                alpha(ACCENT, 195)
            } else {
                BORDER.mix(alpha(ACCENT, 130), hover * 0.75)
            };
            ui.fill(rect, 14.0, fill);
            ui.stroke(rect, 14.0, 1.0, stroke);
            let bw = badge_w(&nav_label);
            let title_w = (rect.w - 32.0 - bw - 8.0).max(60.0);
            ui.text_in(
                Rect::new(rect.x + 16.0, rect.y + 13.0, title_w, 20.0),
                "Sources & Applis",
                13.0,
                Weight::Semibold,
                if is_sources { ACCENT } else { TEXT },
                Align::Left,
            );
            draw_badge(
                ui,
                Rect::new(rect.right() - 16.0 - bw, rect.y + 13.0, bw, 20.0),
                &nav_label,
                ACCENT,
            );
            let sub = ellipsize(
                "Routage par application, Tout le PC et câbles virtuels",
                10.0,
                Weight::Regular,
                (rect.w - 32.0).max(60.0),
            );
            ui.text_in(
                Rect::new(rect.x + 16.0, rect.y + 39.0, (rect.w - 32.0).max(60.0), 16.0),
                &sub,
                10.0,
                Weight::Regular,
                DIM,
                Align::Left,
            );
            if ui.focus_ring_visible(id) {
                ui.stroke(rect.expand(2.0), 16.0, 2.0, ACCENT);
            }
            resp.clicked
        });
        if nav_clicked {
            self.core.view = ActiveView::Sources;
            self.show_diagnostics = false;
        }

        section_label(ui, &format!("Sorties actives · {}", self.core.order.len()));

        if self.core.order.is_empty() && self.core.failed.is_empty() {
            panel_block(ui, 56.0, CARD, BORDER, 10.0, 12.0, |ui| {
                text(
                    ui,
                    "Aucune sortie active. Ajoutez vos enceintes, casques ou caisson ci-dessous.",
                    11.0,
                    Weight::Regular,
                    DIM,
                );
            });
        }

        let ids = self.core.order.clone();
        let mut to_remove: Option<String> = None;
        let mut to_select: Option<String> = None;
        let mut to_move: Option<(String, isize)> = None;
        let n_ids = ids.len();

        for (idx, id) in ids.iter().enumerate() {
            let Some(ctl) = self.core.engine.output_control(id) else {
                continue;
            };
            let selected =
                !self.show_diagnostics && matches!(&self.core.view, ActiveView::Output(cur) if cur == id);
            let accent = accent_for(id);
            let name = self.core.output_display_name(id);
            let full = self.core.device_full_name(id);
            let dev_info = self.core.device_info(id).cloned();
            let live_info = ctl.info();
            let quality_line = match (&dev_info, &live_info) {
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
            if let Some(dev) = &dev_info {
                hover_tip.push_str(&format!("\nQualité Windows : {}", dev.quality_summary()));
                if let Some(sup) = dev.supported_summary() {
                    hover_tip.push_str(&format!("\nFormats supportés : {sup}"));
                }
            }

            ui.keyed(("out_card", id.as_str()), |ui| {
                fast_card(ui, |ui| {
                    let w = ui.available_width();
                    let n_btns = 1 + usize::from(idx > 0) + usize::from(idx + 1 < n_ids);
                    let right_w = n_btns as f32 * 26.0 + (n_btns - 1) as f32 * 8.0;
                    let name_w = (w - 10.0 - 8.0 - right_w - 6.0).max(40.0);
                    ui.row(|ui| {
                        dot(ui, 10.0, accent);
                        let r = link_text(
                            ui,
                            name_w,
                            &name,
                            12.5,
                            Weight::Semibold,
                            if selected { lighten(accent, 0.35) } else { TEXT },
                        );
                        ui.tooltip(&r, &hover_tip);
                        if r.clicked {
                            to_select = Some(id.clone());
                        }
                        push_right(ui, right_w);
                        if idx > 0 {
                            let r = icon_button(ui, "^", DIM);
                            ui.tooltip(&r, "Monter");
                            if r.clicked {
                                to_move = Some((id.clone(), -1));
                            }
                        }
                        if idx + 1 < n_ids {
                            let r = icon_button(ui, "v", DIM);
                            ui.tooltip(&r, "Descendre");
                            if r.clicked {
                                to_move = Some((id.clone(), 1));
                            }
                        }
                        let r = icon_button(ui, "×", DIM);
                        ui.tooltip(&r, "Retirer cette sortie");
                        if r.clicked {
                            to_remove = Some(id.clone());
                        }
                    });

                    let q_id = ui.id();
                    let q_rect = text_fixed(ui, w, &quality_line, 10.0, Weight::Regular, DIM);
                    if ui.interact(q_id, q_rect).clicked {
                        to_select = Some(id.clone());
                    }

                    let gain = ctl.gain();
                    let muted = ctl.mute();
                    let val_txt = if muted {
                        "muet".to_string()
                    } else {
                        fmt_gain(gain)
                    };
                    let slider_w = (w - 66.0).max(60.0);
                    ui.row(|ui| {
                        let mut g = gain;
                        let _ = Slider::new(&mut g, 0.0..=MAX_GAIN)
                            .width(slider_w)
                            .show(ui);
                        if (g - gain).abs() > 1e-6 {
                            ctl.set_gain(g);
                        }
                        let _ = text_right(
                            ui,
                            58.0,
                            &val_txt,
                            10.5,
                            Weight::Medium,
                            if muted {
                                WARN
                            } else if gain > 1.005 {
                                if ctl.limiter() { ACCENT } else { WARN }
                            } else {
                                MUTED
                            },
                        );
                    });

                    let peak = self.smooth_peaks.entry(id.clone()).or_insert(0.0);
                    let live = ctl.peak();
                    *peak = if live >= *peak {
                        live
                    } else {
                        let decayed = *peak * 0.86;
                        if decayed < 1e-4 { 0.0 } else { decayed }
                    };
                    mini_meter(ui, *peak, accent, w, 3.0);
                })
            });
        }
        if let Some(id) = to_remove {
            self.remove_output(&id);
        } else if let Some((id, d)) = to_move {
            self.move_output(&id, d);
        } else if let Some(id) = to_select {
            self.core.view = ActiveView::Output(id);
            self.show_diagnostics = false;
        }

        // Sorties en échec (reconnexion automatique).
        if !self.core.failed.is_empty() {
            section_label(ui, "À réessayer · reconnexion auto");
            let fids: Vec<String> = self.core.failed.iter().map(|f| f.id.clone()).collect();
            for id in fids {
                let name = self.core.output_display_name(&id);
                let mut retry = false;
                let mut drop_it = false;
                let mut open = false;
                ui.keyed(("failed_card", id.as_str()), |ui| {
                    fast_card(ui, |ui| {
                        let w = ui.available_width();
                        let r = link_text(ui, w, &name, 12.0, Weight::Semibold, TEXT);
                        if r.clicked {
                            open = true;
                        }
                        ui.row(|ui| {
                            if small_chip(ui, "Réessayer", true, ACCENT).clicked {
                                retry = true;
                            }
                            if small_chip(ui, "Retirer", false, DANGER).clicked {
                                drop_it = true;
                            }
                        });
                    })
                });
                if open {
                    self.core.view = ActiveView::Failed(id.clone());
                    self.show_diagnostics = false;
                } else if retry {
                    self.core.retry_failed(&id, false);
                } else if drop_it {
                    self.core.remove_failed(&id);
                }
            }
        }

        // Ajouter une sortie.
        let available: Vec<DeviceInfo> = self
            .core
            .render
            .iter()
            .filter(|d| {
                !self.core.order.contains(&d.id) && !self.core.failed.iter().any(|f| f.id == d.id)
            })
            .cloned()
            .collect();
        section_label(ui, &format!("Ajouter une sortie · {}", available.len()));
        let mut to_add: Option<String> = None;
        for dev in &available {
            let clicked = ui.keyed(("avail_card", dev.id.as_str()), |ui| {
                panel_row(ui, 46.0, CARD, BORDER, 10.0, 10.0, |ui| {
                    let inner_w = ui.available_width();
                    let text_w = (inner_w - 26.0 - 8.0).max(60.0);
                    let block = ui.allocate(vec2(text_w, 40.0));
                    let short = dev.short_name();
                    let shown = ellipsize(&short, 12.0, Weight::Medium, text_w);
                    ui.text_in(
                        Rect::new(block.x, block.y + 2.0, text_w, 16.0),
                        &shown,
                        12.0,
                        Weight::Medium,
                        TEXT,
                        Align::Left,
                    );
                    let q = dev.compact_quality_summary();
                    let q_shown = ellipsize(&q, 10.0, Weight::Regular, (text_w - 4.0).max(20.0));
                    let qw = measure(&q_shown, 10.0, Weight::Regular).ceil();
                    ui.text_in(
                        Rect::new(block.x, block.y + 21.0, (qw + 2.0).min(text_w), 14.0),
                        &q_shown,
                        10.0,
                        Weight::Regular,
                        DIM,
                        Align::Left,
                    );
                    let mut bx = block.x + qw + 6.0;
                    for (flag, lbl, col) in [
                        (dev.is_virtual, "virtuel", VIOLET),
                        (dev.is_default, "défaut", ACCENT),
                    ] {
                        if flag {
                            let bw = badge_w(lbl);
                            if bx + bw <= block.right() {
                                draw_badge(ui, Rect::new(bx, block.y + 20.0, bw, 18.0), lbl, col);
                                bx += bw + 4.0;
                            }
                        }
                    }
                    let r = icon_button(ui, "+", ACCENT);
                    ui.tooltip(&r, "Ajouter cette sortie");
                    r.clicked
                })
            });
            if clicked {
                to_add = Some(dev.id.clone());
            }
        }
        if let Some(id) = to_add {
            self.add_output(id);
        }

        // Système.
        section_label(ui, "Système");
        let start_tip = "Supprime le délai artificiel Windows Explorer (~10 s) au démarrage de session (HKCU\\...\\Explorer\\Serialize\\StartupDelayInMSec = 0 et WaitForIdleState = 0, sans droits admin). S'applique à toutes vos apps en démarrage HKCU\\Run.";
        ui.keyed("system_card", |ui| {
            fast_card(ui, |ui| {
                if toggle_row(ui, "Démarrer avec Windows", self.core.autostart, None).is_some() {
                    self.toggle_autostart();
                }
                if toggle_row(ui, "Démarrer réduit en tray", self.core.start_minimized, None).is_some()
                {
                    self.core.start_minimized = !self.core.start_minimized;
                    autostart::sync_if_enabled(self.core.start_minimized);
                }
                if toggle_row(
                    ui,
                    "Démarrage immédiat (sans délai)",
                    self.core.fast_boot,
                    Some(start_tip),
                )
                .is_some()
                {
                    self.toggle_fast_boot();
                }
                if toggle_row(ui, "Isoler automatiquement", self.core.auto_isolate, None).is_some()
                {
                    self.core.auto_isolate = !self.core.auto_isolate;
                }
                if toggle_row(
                    ui,
                    "Raccourci Ctrl+Alt+M (muet)",
                    self.core.global_hotkeys,
                    None,
                )
                .is_some()
                {
                    self.core.global_hotkeys = !self.core.global_hotkeys;
                    if let Some(tray) = &self.core.tray {
                        tray.set_hotkeys_enabled(self.core.global_hotkeys);
                    }
                }
                if toggle_row(
                    ui,
                    "Vérifier les mises à jour",
                    self.core.auto_check_updates,
                    Some("Vérifie discrètement les nouvelles versions sur GitHub Releases à l'ouverture."),
                )
                .is_some()
                {
                    self.core.auto_check_updates = !self.core.auto_check_updates;
                }
            })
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

    // ------------------------------------------------------------ actions sorties / routes

    fn add_output(&mut self, id: String) {
        if self.core.order.contains(&id) {
            self.core.view = ActiveView::Output(id);
            self.show_diagnostics = false;
            return;
        }
        if self.core.failed.iter().any(|f| f.id == id) {
            self.core.view = ActiveView::Failed(id);
            self.show_diagnostics = false;
            return;
        }
        match self.core.engine.start_output(id.clone()) {
            Ok(_) => {
                self.core.order.push(id.clone());
                self.core.view = ActiveView::Output(id.clone());
                self.show_diagnostics = false;
                self.smooth_peaks.remove(&id);
                self.core.maybe_auto_isolate(false);
            }
            Err(e) => {
                if let Some(ctl) = self.core.engine.take_stopped_output(&id) {
                    self.core.push_failed(
                        id.clone(),
                        ctl,
                        e.clone(),
                        Instant::now() + runtime::failed_retry_delay(0),
                    );
                    self.core.view = ActiveView::Failed(id.clone());
                    self.show_diagnostics = false;
                }
                let name = self.core.device_name(&id);
                self.core.set_error(format!("{name} : {e}"));
            }
        }
    }

    fn remove_output(&mut self, id: &str) {
        self.core.engine.stop_output_detached(id);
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

    fn start_update_check(&mut self, silent: bool) {
        if matches!(
            self.update_state,
            UpdateCheckState::Checking
                | UpdateCheckState::Downloading { .. }
                | UpdateCheckState::Installing { .. }
        ) {
            return;
        }
        let (tx, rx) = unbounded();
        self.update_rx = Some(rx);
        self.update_silent = silent;
        if !silent {
            self.update_state = UpdateCheckState::Checking;
        }
        let wake = self.core.wake.clone();
        thread::spawn(move || {
            let _ = tx.send(updater::check_latest_release());
            wake.wake();
        });
    }

    fn start_update_download(&mut self, release: ReleaseUpdate) {
        let Some(asset) = release.asset.clone() else {
            updater::open_url(&release.html_url);
            return;
        };
        let total = asset.size;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_t = cancel.clone();
        let (tx, rx) = unbounded();
        let wake = self.core.wake.clone();
        self.download_rx = Some(rx);
        self.update_state = UpdateCheckState::Downloading {
            release,
            downloaded: 0,
            total,
            cancel,
        };
        thread::spawn(move || {
            let res = updater::download_update(&asset, &cancel_t, |downloaded, total| {
                let _ = tx.send(DownloadEvent::Progress { downloaded, total });
                wake.wake();
            });
            match res {
                Ok(ev) => {
                    let _ = tx.send(ev);
                }
                Err(e) => {
                    let _ = tx.send(DownloadEvent::Error(e));
                }
            }
            wake.wake();
        });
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
                    self.alias_edits.clear();
                }
                Err(e) => self.core.set_error(e),
            }
        }
    }

    // ------------------------------------------------------------ modale des profils

    fn profiles_modal(&mut self, ui: &mut Ui) {
        let screen = ui.screen();
        let (w, h) = (screen.w, screen.h);
        ui.fill(Rect::new(0.0, 0.0, w, h), 0.0, alpha(BG, 226));
        let pw = (w - 32.0).clamp(280.0, 470.0);
        let list_n = self.core.profiles.len().max(1) as f32;
        let ph = (h - 48.0)
            .min(430.0 + list_n.min(4.0) * 38.0)
            .max(300.0)
            .min(h - 24.0);
        let panel = Rect::new((w - pw) * 0.5, (h - ph) * 0.5, pw, ph);
        ui.fill(panel, 18.0, CARD);
        ui.stroke(panel, 18.0, 1.5, alpha(ACCENT, 95));

        let mut close = self.escape_pressed;
        self.escape_pressed = false;
        let mut load: Option<String> = None;
        let mut del: Option<String> = None;
        let mut update_active = false;
        let mut do_save = false;
        let mut do_export = false;
        let mut do_import = false;

        let inner = panel.shrink(24.0);
        let profiles: Vec<(String, bool)> = self
            .core
            .profiles
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    self.core.active_profile.as_deref() == Some(p.name.as_str()),
                )
            })
            .collect();
        let active_name = self.core.active_profile.clone();

        ui.at(inner, |ui| {
            let full_w = ui.available_width();
            ui.row(|ui| {
                let cw = small_chip_w("Fermer");
                let _ = text_fixed(ui, (full_w - cw - 8.0).max(80.0), "Profils", 20.0, Weight::Semibold, TEXT);
                push_right(ui, cw);
                if small_chip(ui, "Fermer", false, MUTED).clicked {
                    close = true;
                }
            });
            text(
                ui,
                "Choisissez un profil à appliquer immédiatement (sorties, routage, EQ, isolation).",
                11.5,
                Weight::Regular,
                MUTED,
            );

            if profiles.is_empty() {
                panel_block(ui, 44.0, CARD_HI, BORDER, 10.0, 12.0, |ui| {
                    text(ui, "Aucun profil enregistré.", 11.5, Weight::Regular, DIM);
                });
            } else {
                let list_h = ((profiles.len() as f32) * 38.0).clamp(40.0, 152.0);
                ui.scroll(list_h, false, |ui| {
                    for (name, active) in &profiles {
                        let (clicked_load, clicked_del) =
                            ui.keyed(("prof_row", name.as_str()), |ui| {
                                panel_row(
                                    ui,
                                    34.0,
                                    if *active { alpha(ACCENT, 32) } else { CARD_HI },
                                    if *active { alpha(ACCENT, 160) } else { BORDER },
                                    9.0,
                                    10.0,
                                    |ui| {
                                        let iw = ui.available_width();
                                        let bw = 26.0;
                                        let r = link_text(
                                            ui,
                                            (iw - bw - 8.0).max(40.0),
                                            name,
                                            12.5,
                                            if *active {
                                                Weight::Semibold
                                            } else {
                                                Weight::Medium
                                            },
                                            if *active { lighten(ACCENT, 0.35) } else { TEXT },
                                        );
                                        push_right(ui, bw);
                                        let d = icon_button(ui, "×", DIM);
                                        ui.tooltip(&d, "Supprimer ce profil");
                                        (r.clicked, d.clicked)
                                    },
                                )
                            });
                        if clicked_del {
                            del = Some(name.clone());
                        } else if clicked_load {
                            load = Some(name.clone());
                        }
                    }
                });
            }

            if let Some(active) = &active_name {
                let label = format!("Mettre à jour « {active} »");
                if Button::new(&label)
                    .secondary()
                    .full_width()
                    .show(ui)
                    .clicked
                {
                    update_active = true;
                }
            }

            ui.divider();
            text(ui, "Enregistrer l'état actuel :", 10.5, Weight::Regular, DIM);
            let scw = small_chip_w("Sauver");
            let mut submitted = false;
            ui.row(|ui| {
                let tf_w = (full_w - scw - 8.0).max(80.0);
                let resp = TextField::new(&mut self.new_profile_name)
                    .placeholder("Nom du profil")
                    .width(tf_w)
                    .show(ui);
                if resp.clicked {
                    submitted = true;
                }
                if small_chip(ui, "Sauver", false, ACCENT).clicked {
                    submitted = true;
                }
            });
            if submitted && !self.new_profile_name.trim().is_empty() {
                do_save = true;
            }
            ui.row(|ui| {
                if small_chip(ui, "Exporter…", false, MUTED).clicked {
                    do_export = true;
                }
                if small_chip(ui, "Importer…", false, MUTED).clicked {
                    do_import = true;
                }
            });
            if Button::new("Fermer").outline().full_width().show(ui).clicked {
                close = true;
            }
        });

        // Clic en dehors du panneau : fermeture.
        if let (Some(p), true) = (ui.input().pointer, ui.input().pressed) {
            if !panel.contains(p) {
                close = true;
            }
        }

        if update_active {
            if let Some(n) = self.core.active_profile.clone() {
                self.core.save_current_as_profile(n);
                self.new_profile_name.clear();
            }
        }
        if do_save {
            let n = self.new_profile_name.trim().to_string();
            if !n.is_empty() {
                self.core.save_current_as_profile(n);
                self.new_profile_name.clear();
                close = true;
            }
        }
        if let Some(n) = del {
            self.core.delete_profile(&n);
        }
        if let Some(n) = load {
            self.core.apply_profile_by_name(&n, false);
            self.smooth_peaks.clear();
            self.alias_edits.clear();
            self.new_profile_name.clear();
            close = true;
        }
        if do_export {
            self.export_profile_dialog();
            close = true;
        }
        if do_import {
            self.import_profile_dialog();
            close = true;
        }
        if close {
            self.profile_menu_open = false;
        }
    }

    // ------------------------------------------------------------ toast

    fn toast_ui(&mut self, ui: &mut Ui, w: f32, h: f32) {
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
        let max_text_w = (w - 120.0).clamp(180.0, 440.0);
        let lines = wrap(&text, 12.0, Weight::Regular, max_text_w);
        let text_w = lines
            .iter()
            .map(|l| measure(l, 12.0, Weight::Regular))
            .fold(0.0f32, f32::max)
            .max(80.0);
        let bw = text_w + 64.0;
        let bh = 20.0 + lines.len() as f32 * 18.0;
        let rect = Rect::new(w - 18.0 - bw, h - 16.0 - bh, bw, bh);
        ui.fill(rect, 12.0, Color::hex(0x171E29));
        ui.stroke(rect, 12.0, 1.0, alpha(color, 190));
        ui.fill(
            Rect::from_center(vec2(rect.x + 23.0, rect.y + 19.0), 8.0, 8.0),
            4.0,
            color,
        );
        for (i, line) in lines.iter().enumerate() {
            let y = rect.y + 10.0 + i as f32 * 18.0;
            ui.text_in(
                Rect::new(rect.x + 38.0, y, rect.w - 50.0, 18.0),
                line,
                12.0,
                Weight::Regular,
                TEXT,
                Align::Left,
            );
        }
    }

    // ------------------------------------------------------------ vue Sources & Applis

    fn sources_view(&mut self, ui: &mut Ui) {
        view_header(
            ui,
            "Sources & Routage par application",
            "Aiguillez chaque application (Discord, Spotify, jeu, navigateur…) ou le reste du PC vers une ou plusieurs sorties avec leurs propres EQ et filtres.",
        );

        // Bannière d'isolation si risque de double lecture.
        if let IsolationStatus::DoublePlaybackRisk {
            default_name,
            suggested_sink,
            ..
        } = self.frame_isolation.clone()
        {
            let vc_driver_ready = self
                .frame_vc_snapshot
                .as_ref()
                .is_some_and(|s| s.driver_installed);
            let use_dfw_cable = vc_driver_ready
                && suggested_sink
                    .as_ref()
                    .map(|s| !s.is_virtual)
                    .unwrap_or(true);
            let body = format!(
                "Windows continue d'envoyer le son brut vers « {default_name} » pendant que DFW Audio Router diffuse sa version traitée dessus. Pour entendre uniquement le son traité, créez le câble virtuel intégré ci-dessous (sans pilote audio custom) ou basculez vers une sortie secondaire mise en muet."
            );
            let chip_label: Option<String> = if use_dfw_cable {
                Some("Créer et isoler via « DFW Audio »".to_string())
            } else {
                suggested_sink
                    .as_ref()
                    .map(|s| format!("Isoler via {}", s.name))
            };
            let w = ui.available_width();
            let pad = 14.0;
            let inner_w = (w - pad * 2.0).max(80.0);
            let chip_shown = chip_label
                .as_ref()
                .map(|l| ellipsize(l, 12.5, Weight::Medium, (inner_w * 0.42).max(120.0)).into_owned());
            let cw = chip_shown.as_ref().map(|l| chip_w(l)).unwrap_or(0.0);
            let title_w = (inner_w - if chip_shown.is_some() { cw + 8.0 } else { 0.0 }).max(80.0);
            let lines = wrapped_lines(&body, 11.5, Weight::Regular, inner_w);
            let bh = pad * 2.0 + 32.0 + 8.0 + lines as f32 * line_height(11.5);
            let mut click_iso = false;
            panel_block(ui, bh, alpha(WARN, 22), alpha(WARN, 140), 12.0, pad, |ui| {
                ui.row(|ui| {
                    let _ = text_fixed(
                        ui,
                        title_w,
                        "Double lecture détectée sur votre sortie par défaut",
                        13.5,
                        Weight::Semibold,
                        lighten(WARN, 0.2),
                    );
                    if let Some(lbl) = &chip_shown {
                        push_right(ui, cw);
                        if chip(ui, lbl, true, WARN).clicked {
                            click_iso = true;
                        }
                    }
                });
                text(ui, &body, 11.5, Weight::Regular, MUTED);
            });
            if click_iso {
                self.core.toggle_isolation(false);
            }
        }

        // --- Routes actives
        section_label(ui, "Routes actives (matrice sources -> sorties)");
        let app_override = self.core.engine.has_individual_app_routes();
        let routes = self.core.engine.routes();
        let out_ids = self.core.order.clone();

        for route in &routes {
            let status = self.core.engine.route_status(&route.id);
            let title = match &route.target {
                CaptureTarget::Input { device_id } => {
                    format!("Entrée · {}", self.core.device_name(device_id))
                }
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
            let status_lbl = if !route.enabled {
                "en pause"
            } else if status.is_waiting {
                "en attente"
            } else {
                "active"
            };
            let status_col = if route.enabled && !status.is_waiting {
                accent
            } else {
                DIM
            };
            let mute_lbl = if route.mute { "Muet" } else { "Mute" };
            let delete_r = !route.target.is_system();

            ui.keyed(("route_card", route.id.as_str()), |ui| {
                fast_card(ui, |ui| {
                    let w = ui.available_width();
                    let bw = badge_w(status_lbl);
                    let mute_w = small_chip_w(mute_lbl);
                    let del_w = small_chip_w("Supprimer");
                    let right_w = if delete_r { del_w + 8.0 + mute_w } else { mute_w };
                    let title_w = (w - 46.0 - 8.0 - 8.0 - bw - 8.0 - right_w - 8.0).max(60.0);
                    ui.row(|ui| {
                        if let Some(v) = compact_toggle(ui, route.enabled) {
                            self.core.engine.set_route_enabled(&route.id, v);
                        }
                        let _ = text_fixed(ui, title_w, &title, 13.5, Weight::Semibold, TEXT);
                        let _ = badge(ui, status_lbl, status_col);
                        push_right(ui, right_w);
                        if delete_r {
                            if small_chip(ui, "Supprimer", false, DANGER).clicked {
                                self.core.engine.remove_route(&route.id);
                            }
                        }
                        if small_chip(ui, mute_lbl, route.mute, WARN).clicked {
                            self.core.engine.set_route_mute(&route.id, !route.mute);
                        }
                    });
                    let _ = text_fixed(ui, w, &status.detail, 10.5, Weight::Regular, DIM);

                    if let CaptureTarget::App {
                        exe_name,
                        display_name,
                    } = &route.target
                    {
                        let dedicated =
                            self.core.is_dedicated_route_active(exe_name);
                        let lbl = if dedicated {
                            "Routage vers un câble virtuel exclusif en cours"
                        } else {
                            "Router vers un câble virtuel dédié"
                        };
                        ui.row(|ui| {
                            if small_chip(ui, lbl, dedicated, if dedicated { WARN } else { OK })
                                .clicked
                            {
                                self.core.toggle_dedicated_app_route(
                                    exe_name.clone(),
                                    display_name.clone(),
                                );
                            }
                        });
                    }

                    ui.wrap(|ui| {
                        let _ = text_fixed(ui, 46.0, "Vers :", 11.0, Weight::Regular, MUTED);
                        if out_ids.is_empty() {
                            text(
                                ui,
                                "(ajoutez une sortie dans la colonne de gauche)",
                                11.0,
                                Weight::Regular,
                                DIM,
                            );
                        } else {
                            if small_chip(ui, "Toutes", route.route_to_all, accent).clicked {
                                self.core
                                    .engine
                                    .set_route_all_outputs(&route.id, !route.route_to_all);
                            }
                            for oid in &out_ids {
                                let active = route.route_to_all
                                    || route.outputs.iter().any(|x| x == oid);
                                let raw = self.core.output_display_name(oid);
                                let name =
                                    ellipsize(&raw, 11.5, Weight::Medium, 112.0).into_owned();
                                if small_chip(ui, &name, active, accent_for(oid)).clicked {
                                    self.core
                                        .engine
                                        .toggle_route_output(&route.id, oid, &out_ids);
                                }
                            }
                        }
                    });

                    ui.row(|ui| {
                        let _ = text_fixed(ui, 78.0, "Gain route", 11.0, Weight::Regular, MUTED);
                        let mut db = route.gain_db;
                        let _ = Slider::new(&mut db, -24.0..=24.0)
                            .width(180.0)
                            .show(ui);
                        if (db - route.gain_db).abs() > 1e-4 {
                            self.core.engine.set_route_gain_db(&route.id, db);
                        }
                        let _ = text_right(ui, 64.0, &fmt_db(db), 11.0, Weight::Medium, MUTED);
                    });
                })
            });
        }

        // --- Applications audio détectées
        ui.keyed("apps_card", |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                ui.row(|ui| {
                    let cw = small_chip_w("Rafraîchir");
                    let rect = text_fixed(ui, (w - cw - 8.0).max(80.0), "Applications audio détectées", 10.5, Weight::Semibold, DIM);
                    let _ = rect;
                    push_right(ui, cw);
                    if small_chip(ui, "Rafraîchir", false, OK).clicked {
                        self.core.request_apps();
                    }
                });
                let apps = self.core.engine.cached_apps.clone();
                let existing_ids: Vec<String> =
                    self.core.engine.routes().into_iter().map(|r| r.id).collect();
                if apps.is_empty() {
                    text(
                        ui,
                        "Aucune session audio tierce détectée pour l'instant. Lancez un son (Spotify, Discord, navigateur…) ou ajoutez un .exe ci-dessous.",
                        11.5,
                        Weight::Regular,
                        DIM,
                    );
                } else {
                    for app in apps {
                        let rid = format!("app:{}", app.exe_name.to_lowercase());
                        let already = existing_ids.contains(&rid);
                        let right_lbl = if already {
                            None
                        } else {
                            Some("+ Router cette appli")
                        };
                        let right_w = if already {
                            badge_w("routée")
                        } else {
                            small_chip_w(right_lbl.unwrap_or(""))
                        };
                        let active_bw = if app.active { badge_w("audio actif") } else { 0.0 };
                        let extra = if app.active { active_bw + 8.0 } else { 0.0 };
                        let budget = (w - 32.0 - right_w - extra).max(80.0);
                        let disp_w = measure(&app.display_name, 12.5, Weight::Semibold)
                            .min(budget * 0.6)
                            .max(40.0);
                        let exe_str = format!("({})", app.exe_name);
                        let exe_w = (budget - disp_w - 8.0)
                            .min(measure(&exe_str, 10.5, Weight::Regular))
                            .max(30.0);
                        let dedicated =
                            self.core.is_dedicated_route_active(&app.exe_name);
                        ui.keyed(("app_row", app.exe_name.as_str()), |ui| {
                            ui.row(|ui| {
                                dot(ui, 8.0, if app.active { OK } else { DIM });
                                let _ = text_fixed(
                                    ui,
                                    disp_w,
                                    &app.display_name,
                                    12.5,
                                    Weight::Semibold,
                                    TEXT,
                                );
                                let _ = text_fixed(
                                    ui,
                                    exe_w,
                                    &exe_str,
                                    10.5,
                                    Weight::Regular,
                                    DIM,
                                );
                                if app.active {
                                    let _ = badge(ui, "audio actif", OK);
                                }
                                push_right(ui, right_w);
                                if already {
                                    let _ = badge(ui, "routée", ACCENT);
                                } else if small_chip(
                                    ui,
                                    right_lbl.unwrap_or(""),
                                    true,
                                    OK,
                                )
                                .clicked
                                {
                                    self.core.add_app_route(
                                        app.exe_name.clone(),
                                        app.display_name.clone(),
                                    );
                                }
                            });
                            ui.row(|ui| {
                                let lbl = if dedicated {
                                    "Routage vers un câble virtuel exclusif en cours"
                                } else {
                                    "Router vers un câble virtuel dédié"
                                };
                                if small_chip(
                                    ui,
                                    lbl,
                                    dedicated,
                                    if dedicated { WARN } else { OK },
                                )
                                .clicked
                                {
                                    self.core.toggle_dedicated_app_route(
                                        app.exe_name.clone(),
                                        app.display_name.clone(),
                                    );
                                }
                            });
                        });
                    }
                }
                let mut add_clicked = false;
                ui.row(|ui| {
                    let _ = text_fixed(ui, 96.0, "Ajouter par .exe :", 11.0, Weight::Regular, MUTED);
                    let resp = TextField::new(&mut self.manual_exe_input)
                        .placeholder("ex. spotify.exe")
                        .width(180.0)
                        .show(ui);
                    if resp.clicked {
                        add_clicked = true;
                    }
                    if small_chip(ui, "Ajouter", false, OK).clicked {
                        add_clicked = true;
                    }
                });
                if add_clicked {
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
            })
        });

        // --- Bascule automatique (Device Switcher)
        self.device_switcher_card(ui);

        // --- Câbles virtuels intégrés
        self.virtual_cables_card(ui);

        // --- Entrées virtuelles, micros et loopbacks
        ui.keyed("inputs_card", |ui| {
            fast_card(ui, |ui| {
                section_label(ui, "Ajouter une entrée virtuelle, micro ou loopback");
                let mut add_target: Option<CaptureTarget> = None;
                ui.wrap(|ui| {
                    for dev in &self.core.capture {
                        let raw = if dev.is_virtual {
                            format!("+ {} (virtuel)", dev.short_name())
                        } else {
                            format!("+ {}", dev.short_name())
                        };
                        let lbl = ellipsize(&raw, 11.5, Weight::Medium, 190.0).into_owned();
                        if small_chip(ui, &lbl, false, VIOLET).clicked {
                            add_target = Some(CaptureTarget::Input {
                                device_id: dev.id.clone(),
                            });
                        }
                    }
                    for dev in &self.core.render {
                        let raw = format!("+ Loopback {}", dev.short_name());
                        let lbl = ellipsize(&raw, 11.5, Weight::Medium, 190.0).into_owned();
                        if small_chip(ui, &lbl, false, WARN).clicked {
                            add_target = Some(CaptureTarget::Loopback {
                                device_id: dev.id.clone(),
                            });
                        }
                    }
                });
                if let Some(t) = add_target {
                    self.core.add_endpoint_route(t);
                }
            })
        });
    }

    fn device_switcher_card(&mut self, ui: &mut Ui) {
        let mut add_rule: Option<(String, Option<String>, Option<String>)> = None;
        let mut remove_id: Option<String> = None;
        let mut toggle_id: Option<String> = None;
        let mut move_rule: Option<(String, isize)> = None;
        let mut cycle_profile_id: Option<String> = None;
        let mut toggle_global = false;

        ui.keyed("switcher_card", |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                ui.row(|ui| {
                    let tw = (w - 46.0 - 8.0).max(80.0);
                    let _ = text_fixed(
                        ui,
                        tw,
                        "BASCULE AUTOMATIQUE (DEVICE SWITCHER)",
                        10.5,
                        Weight::Semibold,
                        DIM,
                    );
                    push_right(ui, 46.0);
                    if compact_toggle(ui, self.core.device_switcher_enabled).is_some() {
                        toggle_global = true;
                    }
                });
                text(
                    ui,
                    "Lorsqu'un appareil correspondant se connecte (ex. casque Nothing), le son bascule uniquement sur lui puis revient aux sorties précédentes à sa déconnexion. Les profils Bluetooth Stéréo (A2DP) sont privilégiés automatiquement.",
                    11.0,
                    Weight::Regular,
                    DIM,
                );

                let mut submitted = false;
                ui.row(|ui| {
                    let _ = text_fixed(ui, 82.0, "Mot-clé :", 11.0, Weight::Regular, MUTED);
                    let resp = TextField::new(&mut self.new_switch_pattern)
                        .placeholder("ex. Nothing, Sony, AirPods…")
                        .width(200.0)
                        .show(ui);
                    if resp.clicked {
                        submitted = true;
                    }
                    if small_chip(ui, "+ Ajouter", true, ACCENT).clicked {
                        submitted = true;
                    }
                });
                if submitted && !self.new_switch_pattern.trim().is_empty() {
                    let pat = self.new_switch_pattern.trim().to_string();
                    add_rule = Some((pat, None, None));
                    self.new_switch_pattern.clear();
                }

                // Ajout rapide 1-clic depuis les sorties physiques actuellement connectées.
                let phys_devs: Vec<DeviceInfo> = self
                    .core
                    .render
                    .iter()
                    .filter(|d| !d.is_virtual)
                    .cloned()
                    .collect();
                if !phys_devs.is_empty() {
                    ui.wrap(|ui| {
                        let _ = text_fixed(ui, 76.0, "Rapide :", 10.5, Weight::Regular, DIM);
                        for dev in &phys_devs {
                            let short = dev.short_name();
                            let lbl = ellipsize(&format!("+ {short}"), 11.0, Weight::Medium, 170.0)
                                .into_owned();
                            if small_chip(ui, &lbl, false, MUTED).clicked {
                                add_rule = Some((
                                    short.clone(),
                                    Some(dev.id.clone()),
                                    Some(short),
                                ));
                            }
                        }
                    });
                }

                let rules = self.core.switch_rules.clone();
                if rules.is_empty() {
                    text(
                        ui,
                        "Aucune règle définie. Ajoutez « Nothing » pour rediriger automatiquement tout le son vers votre casque dès qu'il se connecte.",
                        11.0,
                        Weight::Regular,
                        DIM,
                    );
                } else {
                    let n_rules = rules.len();
                    for (idx, rule) in rules.iter().enumerate() {
                        let matched = match_device_for_rule(rule, &self.core.render);
                        let is_active = self
                            .core
                            .active_switch
                            .as_ref()
                            .is_some_and(|s| s.rule_id == rule.id);
                        let suppressed = self.core.is_rule_suppressed(&rule.id);
                        let (status_lbl, status_col) = if !rule.enabled {
                            ("off", DIM)
                        } else if is_active {
                            ("actif", OK)
                        } else if suppressed {
                            ("suspendu", WARN)
                        } else if matched.is_some() {
                            ("connecté", ACCENT)
                        } else {
                            ("en attente", DIM)
                        };
                        let mode_lbl = rule
                            .profile
                            .as_deref()
                            .map(|p| format!("Profil : {p}"))
                            .unwrap_or_else(|| "Son seul".to_string());
                        let mode_short =
                            ellipsize(&mode_lbl, 11.0, Weight::Medium, 120.0).into_owned();
                        let rank_txt = format!("#{}", idx + 1);

                        ui.keyed(("sw_rule", rule.id.as_str()), |ui| {
                            panel_row(
                                ui,
                                40.0,
                                if is_active { alpha(OK, 20) } else { CARD_HI },
                                if is_active { alpha(OK, 130) } else { BORDER },
                                9.0,
                                10.0,
                                |ui| {
                                    let iw = ui.available_width();
                                    let bw = badge_w(status_lbl);
                                    let mw = small_chip_w(&mode_short);
                                    let n_btns = 1
                                        + usize::from(idx > 0)
                                        + usize::from(idx + 1 < n_rules);
                                    let btns_w =
                                        n_btns as f32 * 26.0 + (n_btns - 1) as f32 * 8.0;
                                    let right_w = bw + 8.0 + mw + 8.0 + btns_w;
                                    let label_w =
                                        (iw - 46.0 - 24.0 - 16.0 - right_w - 8.0).max(50.0);
                                    if compact_toggle(ui, rule.enabled).is_some() {
                                        toggle_id = Some(rule.id.clone());
                                    }
                                    let _ = text_fixed(
                                        ui,
                                        24.0,
                                        &rank_txt,
                                        10.5,
                                        Weight::Semibold,
                                        DIM,
                                    );
                                    let title = if rule.match_text.eq_ignore_ascii_case(&rule.name)
                                    {
                                        rule.name.clone()
                                    } else {
                                        format!("{} ({})", rule.name, rule.match_text)
                                    };
                                    let _ = text_fixed(
                                        ui,
                                        label_w,
                                        &title,
                                        12.0,
                                        Weight::Medium,
                                        if rule.enabled { TEXT } else { DIM },
                                    );
                                    push_right(ui, right_w);
                                    let _ = badge(ui, status_lbl, status_col);
                                    let mr = small_chip(
                                        ui,
                                        &mode_short,
                                        rule.profile.is_some(),
                                        ACCENT,
                                    );
                                    ui.tooltip(
                                        &mr,
                                        "Cliquez pour basculer entre « Son seul » et un profil enregistré.",
                                    );
                                    if mr.clicked {
                                        cycle_profile_id = Some(rule.id.clone());
                                    }
                                    if idx > 0 {
                                        let r = icon_button(ui, "^", DIM);
                                        ui.tooltip(&r, "Monter la priorité");
                                        if r.clicked {
                                            move_rule = Some((rule.id.clone(), -1));
                                        }
                                    }
                                    if idx + 1 < n_rules {
                                        let r = icon_button(ui, "v", DIM);
                                        ui.tooltip(&r, "Descendre la priorité");
                                        if r.clicked {
                                            move_rule = Some((rule.id.clone(), 1));
                                        }
                                    }
                                    let r = icon_button(ui, "×", DANGER);
                                    ui.tooltip(&r, "Supprimer cette règle");
                                    if r.clicked {
                                        remove_id = Some(rule.id.clone());
                                    }
                                },
                            )
                        });
                    }
                }
            })
        });

        if toggle_global {
            self.core.device_switcher_enabled = !self.core.device_switcher_enabled;
            self.core.evaluate_device_switcher(false);
            self.core.save_if_dirty();
        }
        if let Some((pat, did, name)) = add_rule {
            self.core.add_switch_rule(pat, did, name);
        }
        if let Some(id) = toggle_id {
            self.core.toggle_switch_rule(&id);
        }
        if let Some((id, delta)) = move_rule {
            self.core.move_switch_rule(&id, delta);
        }
        if let Some(id) = cycle_profile_id {
            self.core.cycle_switch_rule_profile(&id);
        }
        if let Some(id) = remove_id {
            self.core.remove_switch_rule(&id);
        }
    }

    fn virtual_cables_card(&mut self, ui: &mut Ui) {
        let snap = self
            .frame_vc_snapshot
            .clone()
            .unwrap_or_else(|| self.core.virtual_cables.snapshot());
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

        let controls_enabled = snap.driver_installed && snap.busy_message.is_none();
        let has_sync_error = matches!(snap.sync_status, Some((StatusTone::Error, _)));

        ui.keyed("vc_card", |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                ui.wrap(|ui| {
                    section_label(ui, "Câbles virtuels intégrés (USB Audio 2.0)");
                    let (mode_lbl, mode_col) = match snap.run_mode {
                        CableRunMode::Service => ("Service Windows", OK),
                        CableRunMode::OnDemand => ("À la demande", ACCENT),
                    };
                    let _ = badge(ui, mode_lbl, mode_col);
                    if snap.driver_installed {
                        let _ = badge(ui, "usbip-win2 OK", OK);
                    } else {
                        let _ = badge(ui, "Pilote usbip-win2 requis", WARN);
                    }
                    if small_chip(ui, "Actualiser", false, VIOLET).clicked {
                        do_refresh = true;
                    }
                    if controls_enabled
                        && !snap.cables.is_empty()
                        && small_chip(ui, "Resynchroniser", false, ACCENT).clicked
                    {
                        do_resync = true;
                    }
                });
                text(
                    ui,
                    "Crée des câbles audio virtuels 24 bits · 48 kHz sans pilote audio custom, via usbip-win2 et le pilote USB Audio 2.0 natif de Windows.",
                    11.0,
                    Weight::Regular,
                    DIM,
                );

                if let Some(msg) = &snap.busy_message {
                    panel_row(ui, 30.0, alpha(WARN, 18), alpha(WARN, 120), 8.0, 10.0, |ui| {
                        let iw = ui.available_width();
                        let _ = text_fixed(ui, iw, msg, 11.0, Weight::Medium, WARN);
                    });
                }
                if let Some((tone, txt)) = &snap.sync_status {
                    text(ui, txt, 10.5, Weight::Regular, tone_color(*tone));
                }
                if !has_sync_error {
                    if let Some(warn) = self.core.vc_endpoint_warning.clone() {
                        text(ui, &warn, 10.5, Weight::Regular, DANGER);
                    }
                }
                if !snap.server_error.is_empty() {
                    text(ui, &snap.server_error, 10.5, Weight::Regular, DANGER);
                }

                if !snap.driver_installed {
                    let pad = 12.0;
                    let inner_w = (w - pad * 2.0).max(80.0);
                    let notice_lines = snap
                        .driver_notice
                        .as_ref()
                        .map(|(_, n)| wrapped_lines(n, 10.5, Weight::Regular, inner_w))
                        .unwrap_or(0);
                    let bh = pad * 2.0 + 20.0 + 8.0 + 28.0
                        + if notice_lines > 0 {
                            6.0 + notice_lines as f32 * line_height(10.5)
                        } else {
                            0.0
                        };
                    panel_block(
                        ui,
                        bh,
                        alpha(WARN, 18),
                        alpha(WARN, 120),
                        10.0,
                        pad,
                        |ui| {
                            let _ = text_fixed(
                                ui,
                                inner_w,
                                "Le transport usbip-win2 n'est pas encore installé sur ce PC.",
                                11.5,
                                Weight::Semibold,
                                lighten(WARN, 0.2),
                            );
                            ui.row(|ui| {
                                if !snap.driver_busy {
                                    let lbl = "Télécharger et installer usbip-win2";
                                    let lw = chip_w(lbl);
                                    let rw = small_chip_w("Vérifier");
                                    let lw = lw.min((inner_w - rw - 16.0).max(100.0));
                                    let shown =
                                        ellipsize(lbl, 12.5, Weight::Medium, (lw - 20.0).max(40.0))
                                            .into_owned();
                                    let cw = chip_w(&shown);
                                    if chip(ui, &shown, true, WARN).clicked {
                                        do_download = true;
                                    }
                                    push_right(ui, cw + 8.0 + rw);
                                    if small_chip(ui, "Vérifier", false, OK).clicked {
                                        do_refresh = true;
                                    }
                                } else {
                                    let _ = badge(ui, "Téléchargement en cours…", WARN);
                                }
                            });
                            if let Some((tone, notice)) = &snap.driver_notice {
                                text(ui, notice, 10.5, Weight::Regular, tone_color(*tone));
                            }
                        },
                    );
                } else if let Some((tone, notice)) = &snap.driver_notice {
                    text(ui, notice, 10.5, Weight::Regular, tone_color(*tone));
                }

                let has_dfw_iso = snap
                    .cables
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case("DFW Audio"));

                if !has_dfw_iso && controls_enabled {
                    let lbl = "+ Créer câble d'isolation « DFW Audio »";
                    let shown = ellipsize(lbl, 12.5, Weight::Medium, (w - 20.0).max(120.0)).into_owned();
                    if chip(ui, &shown, true, VIOLET).clicked {
                        create_name = Some(("DFW Audio".to_string(), true));
                    }
                }

                if controls_enabled {
                    let mut create_clicked = false;
                    ui.row(|ui| {
                        let _ = text_fixed(ui, 92.0, "Nouveau câble :", 11.0, Weight::Regular, MUTED);
                        let resp = TextField::new(&mut self.new_cable_name)
                            .placeholder("ex. Jeux, Discord…")
                            .width(200.0)
                            .show(ui);
                        if resp.clicked {
                            create_clicked = true;
                        }
                        if small_chip(ui, "+ Créer", true, VIOLET).clicked {
                            create_clicked = true;
                        }
                    });
                    if create_clicked && !self.new_cable_name.trim().is_empty() {
                        create_name = Some((self.new_cable_name.trim().to_string(), false));
                        self.new_cable_name.clear();
                    }
                } else {
                    let _ = text_fixed(ui, w, "Créez un câble dès que le pilote usbip-win2 est prêt.", 10.5, Weight::Regular, DIM);
                }

                if !snap.cables.is_empty() {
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

                        ui.keyed(("cable_row", cable.serial.as_str()), |ui| {
                            panel_block(
                                ui,
                                92.0,
                                alpha(VIOLET, 16),
                                alpha(VIOLET, 90),
                                10.0,
                                10.0,
                                |ui| {
                                    let iw = ui.available_width();
                                    let id_str = format!("1-{}", cable.id);
                                    let id_w = measure(&id_str, 10.0, Weight::Regular).ceil() + 2.0;
                                    let bw1 = badge_w("24b · 48 kHz");
                                    let iso_bw = if is_iso_sink {
                                        badge_w("puits actif") + 8.0
                                    } else {
                                        0.0
                                    };
                                    let right_w = bw1 + 8.0 + id_w + iso_bw;
                                    let name_w = (iw - 8.0 - 8.0 - right_w - 8.0).max(50.0);
                                    ui.row(|ui| {
                                        dot(ui, 8.0, VIOLET);
                                        let _ = text_fixed(ui, name_w, &cable.name, 12.5, Weight::Semibold, TEXT);
                                        push_right(ui, right_w);
                                        let _ = badge(ui, "24b · 48 kHz", VIOLET);
                                        let _ = text_fixed(ui, id_w, &id_str, 10.0, Weight::Regular, DIM);
                                        if is_iso_sink {
                                            let _ = badge(ui, "puits actif", OK);
                                        }
                                    });
                                    ui.row(|ui| {
                                        if controls_enabled {
                                            if small_chip(ui, "Supprimer", false, DANGER).clicked {
                                                remove_cable =
                                                    Some((cable.serial.clone(), cable.name.clone()));
                                            }
                                        } else {
                                            let _ = badge(ui, "Occupé…", WARN);
                                        }
                                        if let Some(cid) = &capture_match {
                                            if small_chip(ui, "+ Router entrée", false, OK).clicked {
                                                add_input_id = Some(cid.clone());
                                            }
                                        }
                                        if let Some(rid) = &render_match {
                                            if !is_iso_sink
                                                && !self.core.order.contains(rid)
                                                && small_chip(ui, "Isoler dessus", false, ACCENT).clicked
                                            {
                                                isolate_id = Some(rid.clone());
                                            }
                                        }
                                    });
                                },
                            )
                        });
                    }
                }

                if snap.driver_installed {
                    ui.divider();
                    text(
                        ui,
                        "Service Windows : garde les câbles actifs dès le démarrage sans demande UAC.",
                        10.5,
                        Weight::Regular,
                        DIM,
                    );
                    ui.wrap(|ui| {
                        match (snap.service_state, snap.run_mode) {
                            (ServiceState::NotInstalled, _) => {
                                if small_chip(ui, "Installer le service", false, OK).clicked {
                                    do_install_svc = true;
                                }
                            }
                            (ServiceState::Stopped, _) => {
                                if small_chip(ui, "Démarrer le service", true, OK).clicked {
                                    do_start_svc = true;
                                }
                                if small_chip(ui, "Désinstaller", false, DANGER).clicked {
                                    do_uninstall_svc = true;
                                }
                            }
                            (ServiceState::Running, CableRunMode::Service) => {
                                let _ = badge(ui, "Actif au démarrage", OK);
                                if small_chip(ui, "Désinstaller le service", false, DANGER).clicked {
                                    do_uninstall_svc = true;
                                }
                            }
                            (ServiceState::Running, CableRunMode::OnDemand) => {
                                let _ = badge(ui, "Service actif (externe)", WARN);
                                if small_chip(ui, "Désinstaller", false, DANGER).clicked {
                                    do_uninstall_svc = true;
                                }
                            }
                            (ServiceState::Pending, _) => {
                                let _ = badge(ui, "Transition…", WARN);
                            }
                        }
                    });
                }
            })
        });

        if do_download {
            self.core.virtual_cables.download_and_install_driver();
        }
        if do_refresh {
            self.core.refresh_virtual_cables();
        }
        if do_resync {
            self.core.resync_virtual_cables();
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
            self.core.add_endpoint_route(CaptureTarget::Input { device_id: cid });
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

    // ------------------------------------------------------------ sortie en échec

    fn failed_view(&mut self, ui: &mut Ui, id: &str) {
        let Some(f) = self.core.failed.iter().find(|f| f.id == id) else {
            return;
        };
        let name = self.core.output_display_name(id);
        let full = self.core.device_full_name(id);
        let error = f.error.clone();
        let mut retry = false;
        let mut drop_it = false;
        ui.keyed(("failed_view", id), |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                let _ = text_fixed(ui, w, &name, 21.0, Weight::Semibold, TEXT);
                let _ = text_fixed(ui, w, &full, 11.5, Weight::Regular, DIM);
                text(
                    ui,
                    &format!("Sortie indisponible :\n{error}"),
                    12.5,
                    Weight::Regular,
                    lighten(DANGER, 0.15),
                );
                text(
                    ui,
                    "Les réglages sont conservés. DFW Audio Router se reconnectera automatiquement dès que le périphérique redeviendra actif.",
                    11.5,
                    Weight::Regular,
                    MUTED,
                );
                ui.row(|ui| {
                    if chip(ui, "Réessayer", true, ACCENT).clicked {
                        retry = true;
                    }
                    if chip(ui, "Retirer cette sortie", false, DANGER).clicked {
                        drop_it = true;
                    }
                });
            })
        });
        if retry {
            self.core.retry_failed(id, false);
        } else if drop_it {
            self.remove_failed(id);
        }
    }

    // ------------------------------------------------------------ détail d'une sortie

    fn detail_view(&mut self, ui: &mut Ui, id: &str) {
        let Some(ctl) = self.core.engine.output_control(id) else {
            return;
        };
        let accent = accent_for(id);
        let full = self.core.device_full_name(id);
        let default_name = self.core.device_name(id);
        let dev_snapshot = self.core.device_info(id).cloned();
        let live_info = ctl.info();
        let mut remove_requested = false;

        // En-tête : alias éditable, badges d'état et de qualité.
        let mut alias_buf = self
            .alias_edits
            .get(id)
            .cloned()
            .unwrap_or_else(|| ctl.alias().unwrap_or_default());
        let mut alias_changed: Option<String> = None;
        let live_info_hdr = ctl.info();
        ui.keyed(("detail_header", id), |ui| {
            ui.wrap(|ui| {
                dot(ui, 12.0, accent);
                let resp = TextField::new(&mut alias_buf)
                    .placeholder(&default_name)
                    .width(220.0)
                    .show(ui);
                if resp.changed {
                    alias_changed = Some(alias_buf.clone());
                }
                if let Some(info) = &live_info_hdr {
                    let _ = badge(ui, &info.mode_label, accent);
                    let flux = format!("Flux : {}", info.format_label);
                    let fl = ellipsize(&flux, 10.5, Weight::Semibold, 230.0).into_owned();
                    let _ = badge(ui, &fl, OK);
                } else {
                    let _ = badge(ui, "démarrage…", WARN);
                }
                if let Some(dev) = &dev_snapshot {
                    let show_win_cur = live_info_hdr
                        .as_ref()
                        .map(|i| !i.mode_label.starts_with("Exclusif"))
                        .unwrap_or(true);
                    if show_win_cur {
                        if let Some(cur) = dev.format {
                            let lbl = format!("Sortie : {}", cur.quality_label());
                            let _ = badge(ui, &lbl, OK);
                        }
                    }
                    if let (Some(cur), Some(max)) = (dev.format, dev.max_format) {
                        if max.quality_rank() > cur.quality_rank() {
                            let lbl = format!("Max matériel : {}", max.quality_label());
                            let _ = badge(ui, &lbl, VIOLET);
                        }
                    } else if dev.format.is_none() {
                        if let Some(max) = dev.max_format {
                            let lbl = format!("Max matériel : {}", max.quality_label());
                            let _ = badge(ui, &lbl, VIOLET);
                        }
                    }
                }
            });
        });
        if let Some(a) = alias_changed {
            ctl.set_alias(Some(a));
        }
        self.alias_edits.insert(id.to_string(), alias_buf);

        let _ = text_fixed(ui, ui.available_width(), &full, 11.0, Weight::Regular, DIM);
        if let Some(dev) = dev_snapshot.as_ref() {
            if let Some(sup) = dev.supported_summary() {
                let _ = text_fixed(
                    ui,
                    ui.available_width(),
                    &format!("Formats matériels supportés : {sup}"),
                    11.0,
                    Weight::Regular,
                    MUTED,
                );
            }
        }
        if let Some(info) = &live_info {
            let _ = text_fixed(
                ui,
                ui.available_width(),
                &format!(
                    "DSP {} kHz · 64 bits · {} · période {} · tampon {} · marge {}",
                    crate::audio::format::format_khz(info.sample_rate),
                    info.format_label,
                    fmt_ms(info.period_ms()),
                    fmt_ms(info.buffer_ms()),
                    fmt_ms(info.target_lag_ms),
                ),
                11.0,
                Weight::Regular,
                DIM,
            );
        }

        // Sources reçues.
        let app_ov = self.core.engine.has_individual_app_routes();
        let incoming: Vec<String> = self
            .core
            .engine
            .routes()
            .into_iter()
            .filter(|r| r.routes_to(id))
            .map(|r| r.label(app_ov))
            .collect();
        ui.wrap(|ui| {
            let _ = text_fixed(ui, 96.0, "Sources reçues :", 11.0, Weight::Regular, DIM);
            if incoming.is_empty() {
                let _ = text_fixed(ui, 210.0, "aucune route assignée", 11.0, Weight::Regular, WARN);
            } else {
                for name in &incoming {
                    let shown = ellipsize(name, 10.5, Weight::Semibold, 170.0).into_owned();
                    let _ = badge(ui, &shown, OK);
                }
            }
        });

        // Traitements rapides.
        ui.wrap(|ui| {
            let mute = ctl.mute();
            if small_chip(ui, if mute { "Muet : oui" } else { "Muet" }, mute, WARN).clicked {
                ctl.set_mute(!mute);
            }
            let mono = ctl.mono();
            let r = small_chip(ui, if mono { "Mono : oui" } else { "Mono" }, mono, ACCENT);
            ui.tooltip(&r, "Somme G+D (recommandé pour un caisson de basses mono).");
            if r.clicked {
                ctl.set_mono(!mono);
            }
            let invert = ctl.invert();
            if small_chip(ui, "Phase 180°", invert, VIOLET).clicked {
                ctl.set_invert(!invert);
            }
            let lim = ctl.limiter();
            let r = small_chip(
                ui,
                if lim { "Limiteur : oui" } else { "Limiteur" },
                lim,
                OK,
            );
            ui.tooltip(&r, "Limiteur doux anti-écrêtage au-dessus de −1 dBFS.");
            if r.clicked {
                ctl.set_limiter(!lim);
            }
            if small_chip(ui, "Retirer cette sortie", false, DANGER).clicked {
                remove_requested = true;
            }
        });

        // Volume & balance.
        ui.keyed(("vol_card", id), |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                let gain = ctl.gain();
                let muted = ctl.mute();
                let is_boosted = gain > 1.0005;
                let not_unity = (gain - 1.0).abs() > 0.005;
                ui.row(|ui| {
                    let rw = if not_unity { small_chip_w("0 dB") } else { 0.0 };
                    let _ = text_fixed(
                        ui,
                        (w - rw - 8.0).max(80.0),
                        "VOLUME & BALANCE",
                        10.5,
                        Weight::Semibold,
                        DIM,
                    );
                    if not_unity {
                        push_right(ui, rw);
                        if small_chip(ui, "0 dB", false, ACCENT).clicked {
                            ctl.set_gain(1.0);
                        }
                    }
                });
                let big = if muted {
                    "−∞ dB".to_string()
                } else {
                    fmt_gain(gain)
                };
                let pct = if is_boosted {
                    format!("Boost · {:.0} % lin.", output_slider_to_gain(gain) * 100.0)
                } else {
                    format!("{:.0} % · courbe perceptive", gain * 100.0)
                };
                ui.row(|ui| {
                    let _ = text_fixed(
                        ui,
                        116.0,
                        &big,
                        22.0,
                        Weight::Semibold,
                        if muted {
                            DIM
                        } else if is_boosted {
                            lighten(ACCENT, 0.25)
                        } else {
                            TEXT
                        },
                    );
                    let _ = text_fixed(ui, 200.0, &pct, 11.0, Weight::Regular, MUTED);
                    if is_boosted && !ctl.limiter() {
                        let _ = badge(ui, "Limiteur recommandé", WARN);
                    }
                });
                let mut g = gain;
                let _ = Slider::new(&mut g, 0.0..=MAX_GAIN).width(w).show(ui);
                if (g - gain).abs() > 1e-6 {
                    ctl.set_gain(g);
                }
                let bal = ctl.balance();
                let blbl = if bal.abs() < 0.02 {
                    "Centre".to_string()
                } else if bal < 0.0 {
                    format!("G {:.0}%", -bal * 100.0)
                } else {
                    format!("D {:.0}%", bal * 100.0)
                };
                ui.row(|ui| {
                    let _ = text_fixed(ui, 92.0, "Balance G / D", 11.5, Weight::Regular, MUTED);
                    let bw = (w - 92.0 - 8.0 - 74.0 - 8.0).max(80.0);
                    let mut b = bal;
                    let _ = Slider::new(&mut b, -1.0..=1.0).width(bw).show(ui);
                    if (b - bal).abs() > 1e-4 {
                        ctl.set_balance(b);
                    }
                    let _ = text_right(ui, 74.0, &blbl, 11.0, Weight::Medium, MUTED);
                });
                peak_meter(ui, ctl.peak(), accent, 14.0);
            })
        });

        // EQ 5 bandes & filtres crossover.
        ui.keyed(("eq_card", id), |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                let cw = small_chip_w("Réinitialiser");
                ui.row(|ui| {
                    let _ = text_fixed(
                        ui,
                        (w - cw - 8.0).max(80.0),
                        &"EQ 5 bandes & filtres crossover".to_uppercase(),
                        10.5,
                        Weight::Semibold,
                        DIM,
                    );
                    push_right(ui, cw);
                    if small_chip(ui, "Réinitialiser", false, MUTED).clicked {
                        ctl.reset_processing();
                    }
                });

                ui.wrap(|ui| {
                    let eq_on = ctl.eq_enabled();
                    if let Some(v) = compact_toggle(ui, eq_on) {
                        ctl.set_eq_enabled(v);
                    }
                    let _ = text_fixed(ui, 26.0, "EQ", 12.0, Weight::Semibold, TEXT);
                    for preset in EqPreset::ALL {
                        let r = small_chip(ui, preset.label(), false, accent);
                        ui.tooltip(&r, preset.description());
                        if r.clicked {
                            ctl.set_bands(preset.bands());
                            ctl.set_eq_enabled(true);
                            if let Some((on, hz, slope)) = preset.hpf_override() {
                                ctl.set_hpf_enabled(on);
                                ctl.set_hpf_hz(hz);
                                ctl.set_hpf_slope(slope);
                            }
                        }
                    }
                });

                let _ = eq_graph(ui, &ctl.chain_params(), accent, 196.0);

                if !ctl.eq_enabled() {
                    text(
                        ui,
                        "EQ désactivé : activez-le ci-dessus pour régler les 5 bandes (fréquence et gain de chaque bande).",
                        11.5,
                        Weight::Regular,
                        DIM,
                    );
                } else {
                    let band_names = [
                        "B1 · Low shelf",
                        "B2 · Bas-méd.",
                        "B3 · Médium",
                        "B4 · Haut-méd.",
                        "B5 · High shelf",
                    ];
                    let w = ui.available_width();
                    let label_w = 100.0;
                    let freq_w = 108.0;
                    let fval_w = 62.0;
                    let gval_w = 58.0;
                    let gain_w = (w - label_w - freq_w - fval_w - gval_w - 32.0).max(70.0);
                    let mut bands = ctl.bands();
                    let mut changed = false;
                    for i in 0..EQ_BANDS {
                        ui.keyed(("eq_band", i), |ui| {
                            ui.row(|ui| {
                                let _ = text_fixed(ui, label_w, band_names[i], 11.5, Weight::Regular, TEXT);
                                let mut f = bands[i].freq_hz;
                                let _ = slider_log(ui, &mut f, EQ_MIN_HZ, EQ_MAX_HZ, freq_w);
                                if (f - bands[i].freq_hz).abs() > 0.5 {
                                    bands[i].freq_hz = f;
                                    changed = true;
                                }
                                let _ = text_fixed(
                                    ui,
                                    fval_w,
                                    &fmt_hz(bands[i].freq_hz),
                                    10.5,
                                    Weight::Regular,
                                    DIM,
                                );
                                let mut g = bands[i].gain_db;
                                let _ = Slider::new(&mut g, -12.0..=12.0).width(gain_w).show(ui);
                                if (g - bands[i].gain_db).abs() > 1e-4 {
                                    bands[i].gain_db = g;
                                    changed = true;
                                }
                                let gcol = if g.abs() > 0.05 { TEXT } else { DIM };
                                let _ = text_right(ui, gval_w, &fmt_db(bands[i].gain_db), 11.0, Weight::Medium, gcol);
                            });
                        });
                    }
                    if changed {
                        ctl.set_bands(bands);
                    }
                }

                ui.divider();

                // Passe-haut.
                let w = ui.available_width();
                let hpf_on = ctl.hpf_enabled();
                let hpf_slope = ctl.hpf_slope();
                let hpf_slope_lbl = hpf_slope.label();
                let slope_w = small_chip_w(hpf_slope_lbl);
                let val_w = 64.0;
                let filter_sw = (w - 78.0 - 46.0 - slope_w - val_w - 32.0).max(80.0);
                ui.keyed("hpf_row", |ui| {
                    ui.row(|ui| {
                        let _ = text_fixed(
                            ui,
                            78.0,
                            "Passe-haut",
                            12.0,
                            Weight::Semibold,
                            if hpf_on { TEXT } else { MUTED },
                        );
                        if let Some(v) = compact_toggle(ui, hpf_on) {
                            ctl.set_hpf_enabled(v);
                        }
                        if small_chip(ui, hpf_slope_lbl, hpf_on && hpf_slope == FilterSlope::Db24, WARN).clicked {
                            ctl.set_hpf_slope(if hpf_slope == FilterSlope::Db12 {
                                FilterSlope::Db24
                            } else {
                                FilterSlope::Db12
                            });
                        }
                        let cur = ctl.hpf_hz();
                        let mut hz = cur;
                        if hpf_on {
                            let _ = slider_log(ui, &mut hz, HPF_MIN_HZ, HPF_MAX_HZ, filter_sw);
                            if (hz - cur).abs() > 1e-3 {
                                ctl.set_hpf_hz(hz);
                            }
                        } else {
                            let _ = ui.allocate(vec2(filter_sw, 28.0));
                        }
                        let shown = ctl.hpf_hz();
                        let _ = text_right(
                            ui,
                            val_w,
                            &fmt_hz(shown),
                            11.5,
                            Weight::Medium,
                            if hpf_on { lighten(WARN, 0.2) } else { DIM },
                        );
                    });
                });

                // Passe-bas (ideal pour un caisson de basses).
                let lpf_on = ctl.lpf_enabled();
                let lpf_slope = ctl.lpf_slope();
                let lpf_slope_lbl = lpf_slope.label();
                let slope_w = small_chip_w(lpf_slope_lbl);
                let filter_sw = (w - 78.0 - 46.0 - slope_w - val_w - 32.0).max(80.0);
                ui.keyed("lpf_row", |ui| {
                    ui.row(|ui| {
                        let _ = text_fixed(
                            ui,
                            78.0,
                            "Passe-bas",
                            12.0,
                            Weight::Semibold,
                            if lpf_on { TEXT } else { MUTED },
                        );
                        if let Some(v) = compact_toggle(ui, lpf_on) {
                            ctl.set_lpf_enabled(v);
                        }
                        if small_chip(ui, lpf_slope_lbl, lpf_on && lpf_slope == FilterSlope::Db24, VIOLET).clicked {
                            ctl.set_lpf_slope(if lpf_slope == FilterSlope::Db12 {
                                FilterSlope::Db24
                            } else {
                                FilterSlope::Db12
                            });
                        }
                        let cur = ctl.lpf_hz();
                        let mut hz = cur;
                        if lpf_on {
                            let _ = slider_log(ui, &mut hz, LPF_MIN_HZ, LPF_MAX_HZ, filter_sw);
                            if (hz - cur).abs() > 1e-3 {
                                ctl.set_lpf_hz(hz);
                            }
                        } else {
                            let _ = ui.allocate(vec2(filter_sw, 28.0));
                        }
                        let shown = ctl.lpf_hz();
                        let _ = text_right(
                            ui,
                            val_w,
                            &fmt_hz(shown),
                            11.5,
                            Weight::Medium,
                            if lpf_on { lighten(VIOLET, 0.25) } else { DIM },
                        );
                    });
                });

                // Anti-résonance / anti-vibration (barre de son).
                ui.divider();
                let notch_on = ctl.notch_enabled();
                let sweeping = ctl.test_signal() == TestSignal::ResonanceSweep;
                ui.keyed("notch_hdr", |ui| {
                    ui.wrap(|ui| {
                        let _ = text_fixed(
                            ui,
                            110.0,
                            "Anti-résonance",
                            12.0,
                            Weight::Semibold,
                            if notch_on { lighten(DANGER, 0.2) } else { MUTED },
                        );
                        if let Some(v) = compact_toggle(ui, notch_on) {
                            ctl.set_notch_enabled(v);
                        }
                        let sr = small_chip(
                            ui,
                            if sweeping { "Arrêter le balayage" } else { "Balayer (sinus)" },
                            sweeping,
                            if sweeping { DANGER } else { OK },
                        );
                        ui.tooltip(
                            &sr,
                            "Joue un sinus doux à la fréquence du filtre pour trouver exactement la zone qui fait vibrer votre barre de son.",
                        );
                        if sr.clicked {
                            ctl.set_test_signal(if sweeping {
                                TestSignal::Off
                            } else {
                                TestSignal::ResonanceSweep
                            });
                        }
                    });
                });
                text(
                    ui,
                    "Désactivez le filtre pendant le balayage pour entendre la fréquence qui fait vibrer la barre de son, puis réactivez-le pour la couper chirurgicalement.",
                    10.5,
                    Weight::Regular,
                    DIM,
                );
                if notch_on || sweeping {
                    let nw = ui.available_width();
                    let nl_w = 100.0;
                    let nv_w = 68.0;
                    let ns_w = (nw - nl_w - nv_w - 16.0).max(80.0);
                    ui.keyed("notch_freq", |ui| {
                        ui.row(|ui| {
                            let _ = text_fixed(ui, nl_w, "Fréquence", 11.0, Weight::Regular, MUTED);
                            let cur = ctl.notch_hz();
                            let mut hz = cur;
                            let _ = slider_log(ui, &mut hz, NOTCH_MIN_HZ, NOTCH_MAX_HZ, ns_w);
                            if (hz - cur).abs() > 0.2 {
                                ctl.set_notch_hz(hz);
                            }
                            let _ = text_right(
                                ui,
                                nv_w,
                                &fmt_hz(ctl.notch_hz()),
                                11.0,
                                Weight::Medium,
                                TEXT,
                            );
                        });
                    });
                    ui.keyed("notch_db", |ui| {
                        ui.row(|ui| {
                            let _ = text_fixed(ui, nl_w, "Atténuation", 11.0, Weight::Regular, MUTED);
                            let cur = ctl.notch_gain_db();
                            let mut db = cur;
                            let _ = Slider::new(&mut db, NOTCH_MIN_DB..=NOTCH_MAX_DB)
                                .width(ns_w)
                                .show(ui);
                            if (db - cur).abs() > 0.05 {
                                ctl.set_notch_gain_db(db);
                            }
                            let _ = text_right(
                                ui,
                                nv_w,
                                &fmt_db(ctl.notch_gain_db()),
                                11.0,
                                Weight::Medium,
                                lighten(DANGER, 0.2),
                            );
                        });
                    });
                    ui.keyed("notch_q", |ui| {
                        ui.row(|ui| {
                            let rect = text_fixed(ui, nl_w, "Précision Q", 11.0, Weight::Regular, MUTED);
                            let id_t = ui.id();
                            let tr = ui.sense(id_t, rect);
                            ui.tooltip(
                                &tr,
                                "Un Q élevé (8–20) coupe une bande très étroite sans affecter les basses voisines.",
                            );
                            let cur = ctl.notch_q();
                            let mut q = cur;
                            let _ = Slider::new(&mut q, NOTCH_MIN_Q..=NOTCH_MAX_Q)
                                .width(ns_w)
                                .show(ui);
                            if (q - cur).abs() > 0.05 {
                                ctl.set_notch_q(q);
                            }
                            let q_txt = format!("Q {:.1}", ctl.notch_q()).replace('.', ",");
                            let _ = text_right(ui, nv_w, &q_txt, 11.0, Weight::Medium, MUTED);
                        });
                    });
                }

                ui.divider();

                // Décalage temporel.
                let delay_w = (w - 152.0 - 64.0 - 16.0).max(80.0);
                ui.keyed("delay_row", |ui| {
                    ui.row(|ui| {
                        let _ = text_fixed(
                            ui,
                            152.0,
                            "Décalage temporel (0–200 ms)",
                            12.0,
                            Weight::Semibold,
                            MUTED,
                        );
                        let cur = ctl.delay_ms();
                        let mut ms = cur;
                        let _ = Slider::new(&mut ms, 0.0..=crate::audio::output::MAX_DELAY_MS)
                            .width(delay_w)
                            .show(ui);
                        if (ms - cur).abs() > 1e-3 {
                            ctl.set_delay_ms(ms);
                        }
                        let shown = ctl.delay_ms();
                        let _ = text_right(
                            ui,
                            64.0,
                            &fmt_ms(shown),
                            11.5,
                            Weight::Medium,
                            if ms > 0.05 { TEXT } else { DIM },
                        );
                    });
                });
            })
        });

        // Générateur de signal de test.
        ui.keyed(("test_card", id), |ui| {
            fast_card(ui, |ui| {
                ui.wrap(|ui| {
                    section_label(ui, "Test & calibration");
                    let cur = ctl.test_signal();
                    for sig in TestSignal::ALL {
                        if small_chip(
                            ui,
                            sig.label(),
                            cur == sig,
                            if sig == TestSignal::Off { MUTED } else { OK },
                        )
                        .clicked
                        {
                            ctl.set_test_signal(sig);
                        }
                    }
                });
                text(
                    ui,
                    "Envoie le signal de test uniquement sur cette sortie (remplace temporairement le flux entrant) pour régler crossover, délai et polarité.",
                    10.5,
                    Weight::Regular,
                    DIM,
                );
            })
        });

        if remove_requested {
            self.remove_output(id);
        }
    }

    // ------------------------------------------------------------ diagnostic & à propos

    fn diagnostics_view(&mut self, ui: &mut Ui) {
        view_header(
            ui,
            "Diagnostic & À propos",
            "Journal récent, mise à jour et informations techniques de DFW Audio Router.",
        );
        ui.keyed("diag_card", |ui| {
            fast_card(ui, |ui| {
                let w = ui.available_width();
                let install_kind = updater::InstallKind::detect();
                let ver = format!(
                    "DFW Audio Router {} · {}",
                    updater::current_version_display(),
                    install_kind.label()
                );
                let mut check = false;
                let mut open_releases = false;
                let mut start_download: Option<ReleaseUpdate> = None;
                let mut cancel_download = false;
                let is_busy = matches!(
                    self.update_state,
                    UpdateCheckState::Checking
                        | UpdateCheckState::Downloading { .. }
                        | UpdateCheckState::Installing { .. }
                );
                ui.wrap(|ui| {
                    let _ = text_fixed(ui, 260.0, &ver, 14.5, Weight::Semibold, TEXT);
                    if !is_busy && small_chip(ui, "Vérifier les mises à jour", false, ACCENT).clicked {
                        check = true;
                    }
                    if small_chip(ui, "Ouvrir GitHub Releases", false, MUTED).clicked {
                        open_releases = true;
                    }
                });

                match &self.update_state {
                    UpdateCheckState::Idle => {}
                    UpdateCheckState::Checking => {
                        let _ = text_fixed(ui, w, "Vérification en cours…", 11.5, Weight::Regular, MUTED);
                    }
                    UpdateCheckState::Done(Ok(UpdateStatus::UpToDate { current })) => {
                        let _ = text_fixed(
                            ui,
                            w,
                            &format!("À jour ({current})."),
                            11.5,
                            Weight::Regular,
                            OK,
                        );
                    }
                    UpdateCheckState::Done(Ok(UpdateStatus::Available(rel))) => {
                        let asset_line = match &rel.asset {
                            Some(a) => {
                                let mode = if a.is_installer {
                                    "installeur silencieux"
                                } else {
                                    "binaire portable"
                                };
                                if a.size > 0 {
                                    format!("Paquet : {} ({} · {mode})", a.name, fmt_mb(a.size))
                                } else {
                                    format!("Paquet : {} ({mode})", a.name)
                                }
                            }
                            None => "Aucun exécutable Windows joint à cette release.".to_string(),
                        };
                        let notes_h = if rel.notes.is_empty() { 0.0 } else { 104.0 };
                        let bh = 112.0 + if rel.notes.is_empty() { 0.0 } else { notes_h + 10.0 };
                        panel_block(ui, bh, alpha(WARN, 18), alpha(WARN, 130), 10.0, 12.0, |ui| {
                            let iw = ui.available_width();
                            let _ = text_fixed(
                                ui,
                                iw,
                                &format!("Nouvelle version disponible : {}", rel.title),
                                13.0,
                                Weight::Semibold,
                                lighten(WARN, 0.2),
                            );
                            let _ = text_fixed(ui, iw, &asset_line, 11.0, Weight::Regular, MUTED);
                            if !rel.notes.is_empty() {
                                ui.scroll(notes_h, false, |ui| {
                                    text(ui, &rel.notes, 10.5, Weight::Regular, MUTED);
                                });
                            }
                            ui.row(|ui| {
                                let btn_lbl = if rel.asset.is_some() {
                                    "Télécharger et installer"
                                } else {
                                    "Ouvrir la release"
                                };
                                if chip(ui, btn_lbl, true, WARN).clicked {
                                    start_download = Some(rel.clone());
                                }
                                if small_chip(ui, "Voir sur GitHub", false, MUTED).clicked {
                                    updater::open_url(&rel.html_url);
                                }
                            });
                        });
                    }
                    UpdateCheckState::Downloading {
                        release,
                        downloaded,
                        total,
                        ..
                    } => {
                        let frac = if *total > 0 {
                            (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let pct = (frac * 100.0).round() as u32;
                        let prog_txt = if *total > 0 {
                            format!("{} / {} ({pct} %)", fmt_mb(*downloaded), fmt_mb(*total))
                        } else {
                            format!("{} téléchargés…", fmt_mb(*downloaded))
                        };
                        panel_block(ui, 104.0, alpha(ACCENT, 16), alpha(ACCENT, 120), 10.0, 12.0, |ui| {
                            let iw = ui.available_width();
                            let cw = small_chip_w("Annuler");
                            ui.row(|ui| {
                                let _ = text_fixed(
                                    ui,
                                    (iw - cw - 8.0).max(80.0),
                                    &format!("Téléchargement de {}…", release.tag),
                                    12.5,
                                    Weight::Semibold,
                                    TEXT,
                                );
                                push_right(ui, cw);
                                if small_chip(ui, "Annuler", false, DANGER).clicked {
                                    cancel_download = true;
                                }
                            });
                            let bar = ui.allocate(vec2(iw, 10.0));
                            ui.fill(bar, 5.0, CARD_HI);
                            if frac > 0.005 {
                                ui.fill(
                                    Rect::new(bar.x, bar.y, (bar.w * frac).max(8.0), bar.h),
                                    5.0,
                                    ACCENT,
                                );
                            }
                            let _ = text_fixed(ui, iw, &prog_txt, 11.0, Weight::Regular, MUTED);
                        });
                    }
                    UpdateCheckState::Installing { latest } => {
                        let _ = text_fixed(
                            ui,
                            w,
                            &format!("Installation de {latest} et redémarrage en cours…"),
                            12.0,
                            Weight::Semibold,
                            OK,
                        );
                    }
                    UpdateCheckState::DownloadError { release, message } => {
                        panel_block(ui, 92.0, alpha(DANGER, 18), alpha(DANGER, 130), 10.0, 12.0, |ui| {
                            text(
                                ui,
                                &format!("Échec de la mise à jour ({}) : {message}", release.tag),
                                11.0,
                                Weight::Regular,
                                lighten(DANGER, 0.2),
                            );
                            ui.row(|ui| {
                                if small_chip(ui, "Réessayer", true, WARN).clicked {
                                    start_download = Some(release.clone());
                                }
                                if small_chip(ui, "Ouvrir GitHub Releases", false, MUTED).clicked {
                                    updater::open_url(&release.html_url);
                                }
                            });
                        });
                    }
                    UpdateCheckState::Done(Err(e)) => {
                        let _ = text_fixed(
                            ui,
                            w,
                            &format!("Vérification impossible : {e}"),
                            11.0,
                            Weight::Regular,
                            DANGER,
                        );
                    }
                }

                if check {
                    self.start_update_check(false);
                }
                if open_releases {
                    updater::open_url(updater::RELEASES_PAGE);
                }
                if cancel_download {
                    if let UpdateCheckState::Downloading {
                        release, cancel, ..
                    } = &self.update_state
                    {
                        cancel.store(true, Ordering::Relaxed);
                        let rel = release.clone();
                        self.download_rx = None;
                        self.update_state = UpdateCheckState::Done(Ok(UpdateStatus::Available(rel)));
                    }
                }
                if let Some(rel) = start_download {
                    self.start_update_download(rel);
                }

                if let Some(p) = logger::path() {
                    let line = format!("Fichier log : {}", p.display());
                    let _ = text_fixed(ui, w, &line, 10.5, Weight::Regular, DIM);
                }
                ui.divider();

                let cw = small_chip_w("Copier");
                let mut copy = false;
                ui.row(|ui| {
                    let _ = text_fixed(
                        ui,
                        (w - cw - 8.0).max(80.0),
                        &"Journal récent".to_uppercase(),
                        10.5,
                        Weight::Semibold,
                        DIM,
                    );
                    push_right(ui, cw);
                    if small_chip(ui, "Copier", false, MUTED).clicked {
                        copy = true;
                    }
                });
                if copy {
                    ui.copy_text(logger::export_text());
                }
                ui.scroll(260.0, false, |ui| {
                    let sw = ui.available_width();
                    for line in logger::entries().iter().rev() {
                        let _ = text_fixed(ui, sw, line, 10.5, Weight::Regular, MUTED);
                    }
                });
            })
        });
    }
}

impl<'a> Host<'a> {
    fn tick(&mut self, events: &ActiveEventLoop) {
        if self.quit_requested {
            self.begin_quit(events);
            return;
        }

        // Actions venues de l'icône de notification / raccourci global.
        let mut actions = Vec::new();
        if let Some(tray) = &self.core.tray {
            while let Some(a) = tray.try_recv() {
                actions.push(a);
            }
        }
        for action in actions {
            match action {
                TrayAction::Show => {
                    if self.ui_hidden || self.window.is_none() {
                        self.reopen_ui(events);
                        if self.error.is_some() {
                            return;
                        }
                    } else {
                        crate::tray::focus_window(self.main_hwnd);
                        if let Some((window, _)) = &self.window {
                            window.set_minimized(false);
                            window.focus_window();
                            window.request_redraw();
                        }
                    }
                }
                TrayAction::ToggleMasterMute => {
                    self.core.master.toggle_mute();
                }
                TrayAction::ToggleIsolation => {
                    self.core.toggle_isolation(self.ui_hidden);
                }
                TrayAction::SuspendSwitch => {
                    self.core.suspend_active_switch(self.ui_hidden);
                }
                TrayAction::SelectProfile(name) => {
                    self.core.apply_profile_by_name(&name, self.ui_hidden);
                    self.smooth_peaks.clear();
                    self.alias_edits.clear();
                }
                TrayAction::Quit => {
                    self.begin_quit(events);
                    return;
                }
            }
        }

        // Résultat de la vérification de mise à jour.
        if let Some(rx) = &self.update_rx {
            if let Ok(res) = rx.try_recv() {
                let silent = self.update_silent;
                self.update_rx = None;
                self.update_silent = false;
                match res {
                    Ok(UpdateStatus::Available(rel)) => {
                        if silent {
                            self.core.set_info(format!(
                                "Mise à jour {} disponible (bouton Infos).",
                                rel.tag
                            ));
                        }
                        self.update_state = UpdateCheckState::Done(Ok(UpdateStatus::Available(rel)));
                    }
                    other => {
                        if !silent {
                            self.update_state = UpdateCheckState::Done(other);
                        } else {
                            self.update_state = UpdateCheckState::Idle;
                        }
                    }
                }
            }
        }

        // Progression et installation de la mise à jour in-app.
        let mut dl_events = Vec::new();
        if let Some(rx) = &self.download_rx {
            while let Ok(ev) = rx.try_recv() {
                dl_events.push(ev);
            }
        }
        for ev in dl_events {
            match ev {
                DownloadEvent::Progress { downloaded, total } => {
                    if let UpdateCheckState::Downloading {
                        downloaded: d,
                        total: t,
                        ..
                    } = &mut self.update_state
                    {
                        *d = downloaded;
                        *t = total;
                    }
                }
                DownloadEvent::Ready(path) => {
                    self.download_rx = None;
                    let rel_opt = match &self.update_state {
                        UpdateCheckState::Downloading { release, .. } => Some(release.clone()),
                        _ => None,
                    };
                    if let Some(rel) = rel_opt {
                        let is_installer = rel.asset.as_ref().is_some_and(|a| a.is_installer);
                        match updater::launch_update_and_prepare_restart(&path, is_installer) {
                            Ok(()) => {
                                logger::info(format!(
                                    "Mise à jour {} prête ({}), redémarrage…",
                                    rel.tag,
                                    path.display()
                                ));
                                self.update_state = UpdateCheckState::Installing {
                                    latest: rel.tag.clone(),
                                };
                                self.begin_quit(events);
                                return;
                            }
                            Err(e) => {
                                self.core.set_error(format!("Mise à jour : {e}"));
                                self.update_state = UpdateCheckState::DownloadError {
                                    release: rel,
                                    message: e,
                                };
                            }
                        }
                    }
                }
                DownloadEvent::Cancelled => {
                    self.download_rx = None;
                    if let UpdateCheckState::Downloading { release, .. } = &self.update_state {
                        let rel = release.clone();
                        self.update_state =
                            UpdateCheckState::Done(Ok(UpdateStatus::Available(rel)));
                    }
                }
                DownloadEvent::Error(e) => {
                    self.download_rx = None;
                    if let UpdateCheckState::Downloading { release, .. } = &self.update_state {
                        let rel = release.clone();
                        self.core.set_error(format!("Mise à jour : {e}"));
                        self.update_state = UpdateCheckState::DownloadError {
                            release: rel,
                            message: e,
                        };
                    }
                }
            }
        }

        if self.ui_hidden {
            let wait = self.core.step_headless_background();
            self.headless_next_wake = Instant::now() + wait;
            return;
        }

        if let Some((window, _)) = self.window.as_ref() {
            if window.is_minimized() != Some(true) {
                let (size, pos) = window_logical_geometry(window);
                if size.is_some() {
                    self.core.window_size = size;
                }
                if pos.is_some() {
                    self.core.window_pos = pos;
                }
            }
        }
        self.core.poll_background_events(false, false);
        self.core.drain_apps();
        if !self.core.apps_refreshing
            && self.core.apps_last_poll.elapsed() >= APPS_POLL_INTERVAL
        {
            self.core.request_apps();
        }
        self.core.autosave_settings();
        let any_peak_active = self.core.order.iter().any(|id| {
            let live = self
                .core
                .engine
                .output_control(id)
                .map(|c| c.peak())
                .unwrap_or(0.0);
            let smooth = self.smooth_peaks.get(id).copied().unwrap_or(0.0);
            live > 1e-4 || smooth > 1e-4
        });
        let has_toast = self.core.toast.is_some();
        let has_bg_work = self.update_rx.is_some()
            || self.download_rx.is_some()
            || self.core.devices_refreshing
            || self.core.apps_refreshing;
        if any_peak_active || has_toast || has_bg_work || self.scroll_pending.abs() > 0.25 {
            self.request_redraw_coalesced();
        }

        if self.main_hwnd == 0 {
            let found = crate::tray::find_main_window();
            if found != 0 {
                self.main_hwnd = found;
                crate::tray::set_main_window(found);
                self.core.virtual_cables.set_main_window(found);
            }
        }

        // Réduction dans la barre des tâches -> détruit la fenêtre pour libérer la RAM.
        if self.opened_at.elapsed() >= Duration::from_millis(350) {
            let minimized = self
                .window
                .as_ref()
                .and_then(|(window, _)| window.is_minimized());
            if minimized == Some(true) {
                self.hide_to_tray();
            }
        }
    }

    fn about_to_wait_impl(&mut self, events: &ActiveEventLoop) {
        if self.quit_requested {
            if self.window.is_some() {
                self.begin_quit(events);
                return;
            }
            if !self.awaiting_destroy {
                events.exit();
                return;
            }
            if let Some(deadline) = self.destroy_deadline {
                if Instant::now() >= deadline {
                    events.exit();
                    return;
                }
                events.set_control_flow(ControlFlow::WaitUntil(deadline));
            }
            return;
        }
        if self.ui_hidden {
            let now = Instant::now();
            if now >= self.headless_next_wake {
                self.tick(events);
                self.last_tick = Instant::now();
            }
            if self.quit_requested {
                return;
            }
            if self.ui_hidden {
                events.set_control_flow(ControlFlow::WaitUntil(self.headless_next_wake));
                return;
            }
        }
        let interval = Duration::from_millis(40);
        let now = Instant::now();
        if now >= self.last_tick + interval {
            self.tick(events);
            self.last_tick = Instant::now();
        }
        if self.quit_requested || self.ui_hidden {
            return;
        }
        let next_tick = self.last_tick + interval;
        if self.animating {
            let next_frame = self.last_frame + self.frame_interval;
            let wake = next_tick.min(next_frame);
            if Instant::now() >= wake {
                self.request_redraw_coalesced();
                events.set_control_flow(ControlFlow::WaitUntil(next_tick));
            } else {
                events.set_control_flow(ControlFlow::WaitUntil(wake));
            }
        } else {
            events.set_control_flow(ControlFlow::WaitUntil(next_tick));
        }
    }
}

impl ApplicationHandler<UserEvent> for Host<'_> {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.quit_requested {
            self.begin_quit(events);
            return;
        }
        if !self.ui_hidden && self.window.is_none() {
            if let Err(e) = self.open(events) {
                self.error = Some(e);
                events.exit();
                return;
            }
        }
        self.tick(events);
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::Destroyed) {
            self.awaiting_destroy = false;
            self.destroy_deadline = None;
            if self.window.is_none() {
                trim_process_working_set();
                if self.ui_hidden && !self.quit_requested {
                    logger::info("Fenêtre détruite (mode arrière-plan tray, RAM libérée).");
                }
            }
            if self.quit_requested {
                events.exit();
            }
            return;
        }
        if self.ui_hidden || self.window.is_none() || self.quit_requested {
            return;
        }
        let scale = self
            .window
            .as_ref()
            .map_or(1.0, |(w, _)| w.scale_factor() as f32);
        match event {
            WindowEvent::CloseRequested => {
                // Détruit l'UI en restant dans l'EventLoop pour que winit dépile
                // DESTROY_MSG_ID -> DestroyWindow sans jamais figer la fenêtre.
                self.hide_to_tray();
            }
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw() {
                    self.error = Some(e);
                    events.exit();
                }
            }
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Occluded(false)
            | WindowEvent::Focused(true) => {
                self.exposed = true;
                self.request_redraw_coalesced();
            }
            // Le relâchement peut ne jamais arriver quand une autre fenêtre prend le focus.
            WindowEvent::Focused(false) => {
                self.scroll_pending = 0.0;
                self.send(Event::PointerCancel);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pending_pointer = Some(vec2(
                    position.x as f32 / scale,
                    position.y as f32 / scale,
                ));
                self.request_redraw_coalesced();
            }
            WindowEvent::CursorLeft { .. } => {
                self.pending_pointer = None;
                self.send(Event::PointerLeft);
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if matches!(state, ElementState::Pressed) {
                    self.scroll_pending = 0.0;
                }
                self.send(match state {
                    ElementState::Pressed => Event::PointerDown,
                    ElementState::Released => Event::PointerUp,
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                match delta {
                    MouseScrollDelta::LineDelta(_, y) => {
                        let target = -y * 78.0;
                        if self.scroll_pending * target < 0.0 {
                            self.scroll_pending = 0.0;
                        }
                        let immediate = target * 0.35;
                        self.scroll_pending += target * 0.65;
                        self.scroll_last_time = Instant::now();
                        self.send(Event::Scroll(immediate));
                    }
                    MouseScrollDelta::PixelDelta(p) => {
                        self.scroll_pending = 0.0;
                        self.send(Event::Scroll(-(p.y as f32 / scale)));
                    }
                }
            }
            WindowEvent::Touch(touch) => {
                let at = vec2(
                    touch.location.x as f32 / scale,
                    touch.location.y as f32 / scale,
                );
                self.send(Event::PointerMoved(at));
                match touch.phase {
                    TouchPhase::Started => self.send(Event::PointerDown),
                    TouchPhase::Ended => {
                        self.send(Event::PointerUp);
                        self.send(Event::PointerLeft);
                    }
                    TouchPhase::Cancelled => self.send(Event::PointerCancel),
                    TouchPhase::Moved => {}
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                self.keyboard(&event.logical_key, event.text.as_deref());
            }
            _ => {}
        }
    }

    fn user_event(&mut self, events: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wake => self.tick(events),
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        self.about_to_wait_impl(events);
    }

    fn exiting(&mut self, _events: &ActiveEventLoop) {
        // L'arrêt propre de `core` est géré par la boucle principale `ui::run`.
    }
}

/// Lance l'interface graphique. Au démarrage `--minimized`, le moteur tourne
/// dans `run_headless_loop` sans charger `winit`. Une fois la fenêtre ouverte,
/// un unique `EventLoop` reste actif : fermer ou réduire la fenêtre détruit
/// entièrement l'UI (fenêtre Win32, surface `softbuffer`, canvas `peak-rust`)
/// et attend `WindowEvent::Destroyed` sans jamais figer la boucle Win32.
pub fn run(start_minimized: bool) -> Result<(), Box<dyn Error>> {
    let saved = match Settings::load() {
        Ok(s) => s,
        Err(e) => {
            logger::error(format!("Chargement des réglages : {e}"));
            None
        }
    };
    let mut core = AppCore::new(saved, WakeSignal::new(), 0, start_minimized);

    if start_minimized {
        if matches!(run_headless_loop(&mut core), HeadlessExit::Quit) {
            core.shutdown();
            return Ok(());
        }
    }

    let el = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = el.create_proxy();
    let err = {
        let mut host = Host::from_core(&mut core, proxy);
        let run_res = el.run_app(&mut host);
        let host_err = host.error.take();
        drop(host);
        match (run_res, host_err) {
            (_, Some(e)) => Some(e),
            (Err(e), None) => Some(Box::new(e) as Box<dyn Error>),
            (Ok(()), None) => None,
        }
    };
    core.shutdown();
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
