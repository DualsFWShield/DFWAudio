//! Réglages persistants : enregistrés en JSON dans
//! `%APPDATA%\DFWAudioRouter\settings.json` et restaurés au lancement.
//!
//! Le fichier est écrit de façon atomique (fichier temporaire puis renommage)
//! pour ne jamais laisser un JSON tronqué derrière lui.

use crate::audio::capture::CaptureTarget;
use crate::audio::output::{LatencyMode, OutputControl, StreamMode};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const APP_DIR: &str = "DFWAudioRouter";
const FILE_NAME: &str = "settings.json";

/// Onglet de source sélectionné dans la vue de détail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceTab {
    #[default]
    File,
    Live,
}

/// Réglages d'une sortie, copiés depuis / vers son `OutputControl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSettings {
    pub gain: f32,
    pub mute: bool,
    pub eq_enabled: bool,
    pub low_gain_db: f32,
    pub mid_gain_db: f32,
    pub high_gain_db: f32,
    pub hpf_enabled: bool,
    pub hpf_hz: f32,
    pub lpf_enabled: bool,
    pub lpf_hz: f32,
    pub invert: bool,
    pub delay_ms: f32,
}

impl Default for OutputSettings {
    /// Mêmes valeurs que `OutputControl::new()`.
    fn default() -> Self {
        Self {
            gain: 1.0,
            mute: false,
            eq_enabled: true,
            low_gain_db: 0.0,
            mid_gain_db: 0.0,
            high_gain_db: 0.0,
            hpf_enabled: false,
            hpf_hz: 80.0,
            lpf_enabled: false,
            lpf_hz: 16_000.0,
            invert: false,
            delay_ms: 0.0,
        }
    }
}

/// Remplace une valeur non finie (NaN, infini) par `fallback`.
fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

impl OutputSettings {
    pub fn from_control(c: &OutputControl) -> Self {
        Self {
            gain: c.gain(),
            mute: c.mute(),
            eq_enabled: c.eq_enabled(),
            low_gain_db: c.low_gain_db(),
            mid_gain_db: c.mid_gain_db(),
            high_gain_db: c.high_gain_db(),
            hpf_enabled: c.hpf_enabled(),
            hpf_hz: c.hpf_hz(),
            lpf_enabled: c.lpf_enabled(),
            lpf_hz: c.lpf_hz(),
            invert: c.invert(),
            delay_ms: c.delay_ms(),
        }
    }

    /// Corrige les valeurs aberrantes d'un fichier modifié à la main.
    pub fn sanitize(&mut self) {
        let d = Self::default();
        self.gain = finite_or(self.gain, d.gain);
        self.low_gain_db = finite_or(self.low_gain_db, d.low_gain_db);
        self.mid_gain_db = finite_or(self.mid_gain_db, d.mid_gain_db);
        self.high_gain_db = finite_or(self.high_gain_db, d.high_gain_db);
        self.hpf_hz = finite_or(self.hpf_hz, d.hpf_hz);
        self.lpf_hz = finite_or(self.lpf_hz, d.lpf_hz);
        self.delay_ms = finite_or(self.delay_ms, d.delay_ms);
    }

    /// Applique ces réglages à une sortie (les setters bornent les valeurs).
    pub fn apply(&self, c: &OutputControl) {
        let mut s = self.clone();
        s.sanitize();
        c.set_gain(s.gain);
        c.set_mute(s.mute);
        c.set_eq_enabled(s.eq_enabled);
        c.set_low_gain_db(s.low_gain_db);
        c.set_mid_gain_db(s.mid_gain_db);
        c.set_high_gain_db(s.high_gain_db);
        c.set_hpf_enabled(s.hpf_enabled);
        c.set_hpf_hz(s.hpf_hz);
        c.set_lpf_enabled(s.lpf_enabled);
        c.set_lpf_hz(s.lpf_hz);
        c.set_invert(s.invert);
        c.set_delay_ms(s.delay_ms);
    }
}

/// Une sortie active (ou en échec) et ses réglages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputEntry {
    pub device_id: String,
    #[serde(default)]
    pub settings: OutputSettings,
}

/// Tous les réglages de l'application.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub latency: LatencyMode,
    pub stream_mode: StreamMode,
    pub file_loop: bool,
    pub live_gain_db: f32,
    /// Sorties enregistrées, dans l'ordre d'affichage.
    pub outputs: Vec<OutputEntry>,
    /// Dernière cible d'entrée live choisie.
    pub live_target: Option<CaptureTarget>,
    /// La capture live était-elle active à la fermeture ? Si oui, elle est
    /// relancée automatiquement au prochain démarrage (utile avec le
    /// démarrage avec Windows).
    pub capture_running: bool,
    pub source_tab: SourceTab,
    pub selected: Option<String>,
    /// Volume master appliqué aux sorties (0..1, 1 = 0 dB).
    pub master_volume: f32,
    /// Mute master (sorties coupées, volume Windows inchangé).
    pub master_mute: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            latency: LatencyMode::Low,
            stream_mode: StreamMode::Shared,
            file_loop: false,
            live_gain_db: 0.0,
            outputs: Vec::new(),
            live_target: None,
            capture_running: false,
            source_tab: SourceTab::File,
            selected: None,
            master_volume: 1.0,
            master_mute: false,
        }
    }
}

impl Settings {
    pub fn sanitize(&mut self) {
        self.live_gain_db = finite_or(self.live_gain_db, 0.0).clamp(-24.0, 24.0);
        self.master_volume = finite_or(self.master_volume, 1.0).clamp(0.0, 1.0);
        for o in &mut self.outputs {
            o.settings.sanitize();
        }
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let mut s: Settings =
            serde_json::from_str(text).map_err(|e| format!("fichier de réglages illisible : {e}"))?;
        s.sanitize();
        Ok(s)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    /// Charge les réglages depuis `path`. Retourne `None` si le fichier n'existe pas.
    pub fn load_from(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(Self::from_json(&text)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("lecture des réglages impossible : {e}")),
        }
    }

    /// Écrit les réglages dans `path` (atomique : temporaire puis renommage).
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("création du dossier de réglages impossible : {e}"))?;
        }
        let tmp = path.with_extension("json.tmp");
        let text = self.to_json();
        std::fs::write(&tmp, text.as_bytes())
            .map_err(|e| format!("écriture des réglages impossible : {e}"))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("enregistrement des réglages impossible : {e}"))?;
        Ok(())
    }

    /// Emplacement du fichier de réglages de l'utilisateur.
    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData\\Roaming")))?;
        Some(base.join(APP_DIR).join(FILE_NAME))
    }

    /// Charge les réglages de l'utilisateur. `Err` si le fichier existe mais
    /// est illisible ; `Ok(None)` s'il n'y en a pas encore.
    pub fn load() -> Result<Option<Self>, String> {
        match Self::path() {
            Some(p) => Self::load_from(&p),
            None => Ok(None),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let p = Self::path().ok_or_else(|| "dossier de réglages introuvable".to_string())?;
        self.save_to(&p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Settings {
        Settings {
            latency: LatencyMode::Balanced,
            stream_mode: StreamMode::Exclusive,
            file_loop: true,
            live_gain_db: -6.5,
            outputs: vec![
                OutputEntry {
                    device_id: "sortie-a".into(),
                    settings: OutputSettings {
                        gain: 0.75,
                        mute: true,
                        eq_enabled: false,
                        low_gain_db: 3.0,
                        mid_gain_db: -2.5,
                        high_gain_db: 4.0,
                        hpf_enabled: true,
                        hpf_hz: 120.0,
                        lpf_enabled: true,
                        lpf_hz: 9_000.0,
                        invert: true,
                        delay_ms: 12.5,
                    },
                },
                OutputEntry {
                    device_id: "sortie-b".into(),
                    settings: OutputSettings::default(),
                },
            ],
            live_target: Some(CaptureTarget::System),
            capture_running: true,
            source_tab: SourceTab::Live,
            selected: Some("sortie-b".into()),
            master_volume: 0.6,
            master_mute: true,
        }
    }

    #[test]
    fn json_round_trip_preserves_everything() {
        let s = sample();
        let back = Settings::from_json(&s.to_json()).expect("JSON valide");
        assert_eq!(s, back);
    }

    #[test]
    fn partial_json_falls_back_to_defaults() {
        let s = Settings::from_json(r#"{"latency":"safe","outputs":[{"device_id":"x"}]}"#)
            .expect("JSON partiel accepté");
        assert_eq!(s.latency, LatencyMode::Safe);
        assert_eq!(s.stream_mode, StreamMode::Shared);
        assert!(!s.file_loop);
        assert_eq!(s.outputs.len(), 1);
        assert_eq!(s.outputs[0].device_id, "x");
        assert_eq!(s.outputs[0].settings, OutputSettings::default());
    }

    #[test]
    fn capture_targets_serialize_with_kind_tag() {
        let sys = serde_json::to_string(&CaptureTarget::System).unwrap();
        assert_eq!(sys, r#"{"kind":"system"}"#);
        let inp = serde_json::to_string(&CaptureTarget::Input { device_id: "d1".into() }).unwrap();
        assert_eq!(inp, r#"{"kind":"input","device_id":"d1"}"#);
        let lb = serde_json::to_string(&CaptureTarget::Loopback { device_id: "d2".into() }).unwrap();
        assert_eq!(lb, r#"{"kind":"loopback","device_id":"d2"}"#);
        let back: CaptureTarget = serde_json::from_str(&lb).unwrap();
        assert_eq!(back, CaptureTarget::Loopback { device_id: "d2".into() });
    }

    #[test]
    fn apply_to_control_round_trips_and_clamps() {
        let ctl = OutputControl::new();
        let s = sample().outputs[0].settings.clone();
        s.apply(&ctl);
        assert_eq!(OutputSettings::from_control(&ctl), s);

        // Valeurs hors bornes : les setters du contrôle bornent.
        let wild = OutputSettings {
            gain: 9.0,
            hpf_hz: 5.0,
            lpf_hz: 99_000.0,
            low_gain_db: 40.0,
            delay_ms: 5_000.0,
            ..OutputSettings::default()
        };
        wild.apply(&ctl);
        assert_eq!(ctl.gain(), 1.5);
        assert_eq!(ctl.hpf_hz(), 20.0);
        assert_eq!(ctl.lpf_hz(), 20_000.0);
        assert_eq!(ctl.low_gain_db(), 12.0);
        assert_eq!(ctl.delay_ms(), 200.0);
    }

    #[test]
    fn non_finite_values_are_replaced_by_defaults() {
        let mut s = OutputSettings {
            gain: f32::NAN,
            delay_ms: f32::INFINITY,
            ..OutputSettings::default()
        };
        s.sanitize();
        assert_eq!(s.gain, 1.0);
        assert_eq!(s.delay_ms, 0.0);

        let mut g = Settings {
            live_gain_db: f32::NAN,
            ..Settings::default()
        };
        g.sanitize();
        assert_eq!(g.live_gain_db, 0.0);
    }

    #[test]
    fn save_then_load_from_disk() {
        let dir = std::env::temp_dir().join(format!("dfw-settings-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        // Fichier absent : Ok(None).
        assert_eq!(Settings::load_from(&path).unwrap(), None);

        let s = sample();
        s.save_to(&path).expect("écriture");
        assert_eq!(Settings::load_from(&path).unwrap(), Some(s.clone()));

        // Réécriture par-dessus un fichier existant.
        let mut s2 = s.clone();
        s2.latency = LatencyMode::Safe;
        s2.outputs.clear();
        s2.save_to(&path).expect("réécriture");
        assert_eq!(Settings::load_from(&path).unwrap(), Some(s2));

        // Fichier corrompu : erreur explicite, pas de panique.
        std::fs::write(&path, b"{ pas du json").unwrap();
        assert!(Settings::load_from(&path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
