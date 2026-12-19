//! Moteur : possède les threads de sortie, le décodeur de fichier, la capture
//! et le tampon partagé. L'interface ne dialogue avec lui que par méthodes.

use crate::audio::capture::{run_capture, CaptureInfo, CaptureTarget};
use crate::audio::output::{output_thread_main, LatencyMode, OutputControl, StreamMode};
use crate::decoder::{run_file_decoder, SEEK_NONE};
use crate::hub::{Hub, SourceMode};
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

#[derive(Clone, Debug)]
pub enum EngineEvent {
    /// Une sortie s'est arrêtée seule (erreur ou périphérique débranché).
    OutputStopped { id: String, error: Option<String> },
    FileEnded,
    FileError(String),
    CaptureStopped { error: Option<String> },
}

struct OutputHandle {
    control: Arc<OutputControl>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

struct DecoderHandle {
    stop: Arc<AtomicBool>,
    seek: Arc<AtomicU64>,
    path: PathBuf,
    join: Option<JoinHandle<()>>,
}

struct CaptureHandle {
    stop: Arc<AtomicBool>,
    target: CaptureTarget,
    info: Arc<Mutex<Option<CaptureInfo>>>,
    join: Option<JoinHandle<()>>,
}

pub struct Engine {
    pub hub: Arc<Hub>,
    event_tx: Sender<EngineEvent>,
    pub events: Receiver<EngineEvent>,
    outputs: HashMap<String, OutputHandle>,
    /// Sorties qui n'ont pas pu démarrer : on garde leurs réglages pour « Réessayer ».
    failed_controls: HashMap<String, Arc<OutputControl>>,
    decoder: Option<DecoderHandle>,
    capture: Option<CaptureHandle>,
    pub latency: LatencyMode,
    pub stream_mode: StreamMode,
    pub file_loop: Arc<AtomicBool>,
    pub live_gain_db: Arc<AtomicU32>,
    /// Gain master linéaire 0..1 appliqué à toutes les sorties (0 = muet).
    /// Partagé avec le module de volume master : les touches de volume du
    /// clavier le modifient même fenêtre réduite.
    pub master_gain: Arc<AtomicU32>,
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
            hub: Arc::new(Hub::new()),
            event_tx,
            events,
            outputs: HashMap::new(),
            failed_controls: HashMap::new(),
            decoder: None,
            capture: None,
            latency: LatencyMode::Low,
            stream_mode: StreamMode::Shared,
            file_loop: Arc::new(AtomicBool::new(false)),
            live_gain_db: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            master_gain: Arc::new(AtomicU32::new(1.0f32.to_bits())),
        }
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
        Ok(control)
    }

    /// Abandonne les réglages conservés d'une sortie en échec.
    pub fn discard_failed_output(&mut self, device_id: &str) {
        self.failed_controls.remove(device_id);
    }

    fn start_output_with_control(
        &mut self,
        device_id: String,
        control: Arc<OutputControl>,
    ) -> Result<(), String> {
        control.clear_info();
        let stop = Arc::new(AtomicBool::new(false));
        let hub = self.hub.clone();
        let events = self.event_tx.clone();
        let mode = self.stream_mode;
        let latency = self.latency;
        let id_for_thread = device_id.clone();
        let ctl_for_thread = control.clone();
        let stop_for_thread = stop.clone();
        let master_for_thread = self.master_gain.clone();
        let join = thread::Builder::new()
            .name(format!("dfw-out-{}", self.outputs.len()))
            .spawn(move || {
                output_thread_main(
                    id_for_thread,
                    ctl_for_thread,
                    hub,
                    mode,
                    latency,
                    stop_for_thread,
                    events,
                    master_for_thread,
                );
            })
            .map_err(|e| format!("impossible de lancer le thread de sortie : {e}"))?;
        self.outputs.insert(
            device_id,
            OutputHandle {
                control,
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

    /// Arrête une sortie demandée par l'utilisateur (sans événement).
    pub fn stop_output(&mut self, device_id: &str) {
        if let Some(mut handle) = self.outputs.remove(device_id) {
            handle.stop.store(true, Ordering::Release);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            handle.control.clear_info();
        }
    }

    /// Démarre (ou redémarre) une sortie avec un contrôle existant, afin de
    /// conserver volume, EQ et filtres après une erreur ou un changement de mode.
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
        Ok(())
    }

    /// Récupère le contrôle d'une sortie qui s'est arrêtée (erreur, périphérique
    /// débranché, mode refusé). Retourne `None` si la sortie n'a pas échoué.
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

    /// Change le mode de latence et redémarre les sorties actives en conservant
    /// tous leurs réglages (les `Arc<OutputControl>` restent les mêmes).
    pub fn set_latency_mode(&mut self, mode: LatencyMode) -> Result<(), String> {
        if mode == self.latency {
            return Ok(());
        }
        self.latency = mode;
        self.restart_outputs()
    }

    /// Change partagé/exclusif et redémarre les sorties actives.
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
        for id in &ids {
            if let Some(handle) = self.outputs.get(id) {
                kept.push((id.clone(), handle.control.clone()));
            }
        }
        for id in &ids {
            self.stop_output(id);
        }
        let mut first_err: Option<String> = None;
        for (id, control) in kept {
            if let Err(e) = self.start_output_with(id.clone(), control) {
                if first_err.is_none() {
                    first_err = Some(e.clone());
                }
                // La sortie n'a pas pu redémarrer : on prévient l'interface,
                // qui pourra proposer « Réessayer » avec les mêmes réglages.
                let _ = self.event_tx.send(EngineEvent::OutputStopped {
                    id,
                    error: Some(e),
                });
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // ------------------------------------------------------------------ Fichier

    pub fn file_path(&self) -> Option<&Path> {
        self.decoder.as_ref().map(|d| d.path.as_path())
    }

    pub fn is_decoder_running(&self) -> bool {
        self.decoder
            .as_ref()
            .and_then(|d| d.join.as_ref())
            .map(|j| !j.is_finished())
            .unwrap_or(false)
    }

    fn stop_decoder_only(&mut self) {
        if let Some(mut handle) = self.decoder.take() {
            handle.stop.store(true, Ordering::Release);
            handle.seek.store(SEEK_NONE, Ordering::Release);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
        }
    }

    /// Démarre la lecture d'un fichier. Coupe l'entrée live et la lecture précédente.
    pub fn play_file(&mut self, path: &Path) -> Result<(), String> {
        self.stop_capture();
        self.stop_decoder_only();
        self.hub.reset(SourceMode::File, 0);
        self.hub.set_total_frames(0);

        let stop = Arc::new(AtomicBool::new(false));
        let seek = Arc::new(AtomicU64::new(SEEK_NONE));
        let hub = self.hub.clone();
        let events = self.event_tx.clone();
        let lp = self.file_loop.clone();
        let path_buf = path.to_path_buf();
        let thread_path = path_buf.clone();
        let target_lag = self.latency.target_frames();
        let stop_thread = stop.clone();
        let seek_thread = seek.clone();
        let join = thread::Builder::new()
            .name("dfw-decoder".into())
            .spawn(move || {
                run_file_decoder(
                    thread_path,
                    lp,
                    hub,
                    target_lag,
                    seek_thread,
                    stop_thread,
                    events,
                );
            })
            .map_err(|e| format!("impossible de lancer le décodeur : {e}"))?;

        self.decoder = Some(DecoderHandle {
            stop,
            seek,
            path: path_buf,
            join: Some(join),
        });
        Ok(())
    }

    /// Arrête la lecture et remet la source au repos (silence).
    pub fn stop_file(&mut self) {
        self.stop_decoder_only();
        self.hub.reset(SourceMode::Idle, 0);
        self.hub.set_total_frames(0);
    }

    /// Bascule pause/lecture. Retourne `true` si le décodeur tourne encore.
    pub fn toggle_pause(&mut self) -> bool {
        if self.is_decoder_running() {
            self.hub.toggle_paused();
            true
        } else {
            false
        }
    }

    /// Demande un déplacement (en frames 48 kHz). Sans effet si le flux est terminé.
    pub fn seek_frames(&mut self, frame: u64) -> bool {
        if let Some(handle) = &self.decoder {
            if self.is_decoder_running() {
                let total = self.hub.total_frames();
                let target = if total > 0 { frame.min(total) } else { frame };
                handle.seek.store(target, Ordering::Release);
                return true;
            }
        }
        false
    }

    // ------------------------------------------------------------------ Entrée live / virtuelle

    /// Démarre la capture : entrée (micro, bus virtuel), loopback d'une sortie,
    /// ou « Tout le PC » (loopback de la sortie par défaut, suivi automatique).
    pub fn start_capture(&mut self, target: CaptureTarget) -> Result<(), String> {
        self.stop_decoder_only();
        self.stop_capture();
        self.hub.reset(SourceMode::Live, 0);
        self.hub.set_total_frames(0);

        let stop = Arc::new(AtomicBool::new(false));
        let info = Arc::new(Mutex::new(None));
        let hub = self.hub.clone();
        let gain = self.live_gain_db.clone();
        let latency = self.latency;
        let events = self.event_tx.clone();
        let stop_thread = stop.clone();
        let target_thread = target.clone();
        let info_thread = info.clone();
        let join = thread::Builder::new()
            .name("dfw-capture".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_capture(
                        &target_thread,
                        latency,
                        &hub,
                        &gain,
                        &stop_thread,
                        &info_thread,
                    )
                }));
                *info_thread.lock() = None;
                if stop_thread.load(Ordering::Acquire) {
                    return;
                }
                let err = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e),
                    Err(_) => Some("le thread de capture a planté (panique interne)".into()),
                };
                if let Some(e) = err {
                    let _ = events.send(EngineEvent::CaptureStopped { error: Some(e) });
                }
            })
            .map_err(|e| format!("impossible de lancer la capture : {e}"))?;

        self.capture = Some(CaptureHandle {
            stop,
            target,
            info,
            join: Some(join),
        });
        Ok(())
    }

    pub fn stop_capture(&mut self) {
        if let Some(mut handle) = self.capture.take() {
            handle.stop.store(true, Ordering::Release);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
            *handle.info.lock() = None;
        }
    }

    pub fn capture_info(&self) -> Option<CaptureInfo> {
        self.capture
            .as_ref()
            .and_then(|h| h.info.lock().clone())
    }

    pub fn capture_target(&self) -> Option<&CaptureTarget> {
        self.capture.as_ref().map(|h| &h.target)
    }

    pub fn live_gain_db(&self) -> f32 {
        f32::from_bits(self.live_gain_db.load(Ordering::Relaxed))
    }

    pub fn set_live_gain_db(&mut self, db: f32) {
        let db = db.clamp(-24.0, 24.0);
        self.live_gain_db.store(db.to_bits(), Ordering::Relaxed);
    }

    /// Ferme proprement tous les threads. Bloque le temps que chaque thread sorte.
    pub fn shutdown(&mut self) {
        let ids: Vec<String> = self.outputs.keys().cloned().collect();
        for id in ids {
            self.stop_output(&id);
        }
        self.failed_controls.clear();
        self.stop_decoder_only();
        self.stop_capture();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}
