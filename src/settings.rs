//! Réglages persistants et profils : enregistrés en JSON dans
//! `%APPDATA%\DFWAudioRouter\settings.json` et restaurés au lancement.
//! Migration transparente des anciens fichiers v0.1 (EQ 3 bandes, `live_target`).

use crate::audio::capture::CaptureTarget;
use crate::audio::output::{LatencyMode, OutputControl, StreamMode, MAX_GAIN};
use crate::engine::RouteSpec;
use crate::filter::{
    default_eq_bands, EqBand, FilterSlope, DEFAULT_NOTCH_DB, DEFAULT_NOTCH_HZ, DEFAULT_NOTCH_Q,
    EQ_BANDS, NOTCH_MAX_DB, NOTCH_MAX_HZ, NOTCH_MAX_Q, NOTCH_MIN_DB, NOTCH_MIN_HZ, NOTCH_MIN_Q,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

const APP_DIR: &str = "DFWAudioRouter";
const FILE_NAME: &str = "settings.json";

/// Réglages d'une sortie, copiés depuis / vers son `OutputControl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSettings {
    pub alias: Option<String>,
    pub gain: f32,
    pub balance: f32,
    pub mono: bool,
    pub limiter: bool,
    pub mute: bool,
    pub eq_enabled: bool,
    pub bands: Option<[EqBand; EQ_BANDS]>,
    // Compatibilité lecture des anciens réglages v0.1 (EQ 3 bandes).
    #[serde(skip_serializing)]
    pub low_gain_db: Option<f32>,
    #[serde(skip_serializing)]
    pub mid_gain_db: Option<f32>,
    #[serde(skip_serializing)]
    pub high_gain_db: Option<f32>,
    pub hpf_enabled: bool,
    pub hpf_hz: f32,
    pub hpf_slope: FilterSlope,
    pub lpf_enabled: bool,
    pub lpf_hz: f32,
    pub lpf_slope: FilterSlope,
    pub notch_enabled: bool,
    pub notch_hz: f32,
    pub notch_gain_db: f32,
    pub notch_q: f32,
    pub invert: bool,
    pub delay_ms: f32,
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self {
            alias: None,
            gain: 1.0,
            balance: 0.0,
            mono: false,
            limiter: true,
            mute: false,
            eq_enabled: true,
            // `None` au défaut : `effective_bands()` retombe sur les bandes par défaut
            // et la migration v0.1 (low/mid/high_gain_db) fonctionne sans écrasement.
            bands: None,
            low_gain_db: None,
            mid_gain_db: None,
            high_gain_db: None,
            hpf_enabled: false,
            hpf_hz: 80.0,
            hpf_slope: FilterSlope::Db12,
            lpf_enabled: false,
            lpf_hz: 16_000.0,
            lpf_slope: FilterSlope::Db12,
            notch_enabled: false,
            notch_hz: DEFAULT_NOTCH_HZ,
            notch_gain_db: DEFAULT_NOTCH_DB,
            notch_q: DEFAULT_NOTCH_Q,
            invert: false,
            delay_ms: 0.0,
        }
    }
}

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
            alias: c.alias(),
            gain: c.gain(),
            balance: c.balance(),
            mono: c.mono(),
            limiter: c.limiter(),
            mute: c.mute(),
            eq_enabled: c.eq_enabled(),
            bands: Some(c.bands()),
            low_gain_db: None,
            mid_gain_db: None,
            high_gain_db: None,
            hpf_enabled: c.hpf_enabled(),
            hpf_hz: c.hpf_hz(),
            hpf_slope: c.hpf_slope(),
            lpf_enabled: c.lpf_enabled(),
            lpf_hz: c.lpf_hz(),
            lpf_slope: c.lpf_slope(),
            notch_enabled: c.notch_enabled(),
            notch_hz: c.notch_hz(),
            notch_gain_db: c.notch_gain_db(),
            notch_q: c.notch_q(),
            invert: c.invert(),
            delay_ms: c.delay_ms(),
        }
    }

    pub fn effective_bands(&self) -> [EqBand; EQ_BANDS] {
        if let Some(mut b) = self.bands {
            for band in &mut b {
                *band = band.clamp();
            }
            return b;
        }
        let mut b = default_eq_bands();
        if let Some(l) = self.low_gain_db {
            b[0].gain_db = finite_or(l, 0.0);
        }
        if let Some(m) = self.mid_gain_db {
            b[2].gain_db = finite_or(m, 0.0);
        }
        if let Some(h) = self.high_gain_db {
            b[4].gain_db = finite_or(h, 0.0);
        }
        for band in &mut b {
            *band = band.clamp();
        }
        b
    }

    pub fn sanitize(&mut self) {
        let d = Self::default();
        self.gain = finite_or(self.gain, d.gain).clamp(0.0, MAX_GAIN);
        self.balance = finite_or(self.balance, 0.0).clamp(-1.0, 1.0);
        self.hpf_hz = finite_or(self.hpf_hz, d.hpf_hz).clamp(20.0, 2_000.0);
        self.lpf_hz = finite_or(self.lpf_hz, d.lpf_hz).clamp(20.0, 20_000.0);
        self.notch_hz = finite_or(self.notch_hz, d.notch_hz).clamp(NOTCH_MIN_HZ, NOTCH_MAX_HZ);
        self.notch_gain_db =
            finite_or(self.notch_gain_db, d.notch_gain_db).clamp(NOTCH_MIN_DB, NOTCH_MAX_DB);
        self.notch_q = finite_or(self.notch_q, d.notch_q).clamp(NOTCH_MIN_Q, NOTCH_MAX_Q);
        self.delay_ms = finite_or(self.delay_ms, d.delay_ms).clamp(0.0, 200.0);
        let bands = self.effective_bands();
        self.bands = Some(bands);
        self.low_gain_db = None;
        self.mid_gain_db = None;
        self.high_gain_db = None;
        self.alias = self.alias.take().and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
    }

    pub fn apply(&self, c: &OutputControl) {
        let mut s = self.clone();
        s.sanitize();
        c.set_alias(s.alias.clone());
        c.set_gain(s.gain);
        c.set_balance(s.balance);
        c.set_mono(s.mono);
        c.set_limiter(s.limiter);
        c.set_mute(s.mute);
        c.set_eq_enabled(s.eq_enabled);
        c.set_bands(s.effective_bands());
        c.set_hpf_enabled(s.hpf_enabled);
        c.set_hpf_hz(s.hpf_hz);
        c.set_hpf_slope(s.hpf_slope);
        c.set_lpf_enabled(s.lpf_enabled);
        c.set_lpf_hz(s.lpf_hz);
        c.set_lpf_slope(s.lpf_slope);
        c.set_notch_enabled(s.notch_enabled);
        c.set_notch_hz(s.notch_hz);
        c.set_notch_gain_db(s.notch_gain_db);
        c.set_notch_q(s.notch_q);
        c.set_invert(s.invert);
        c.set_delay_ms(s.delay_ms);
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputEntry {
    pub device_id: String,
    #[serde(default)]
    pub settings: OutputSettings,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteSettings {
    pub id: String,
    pub target: CaptureTarget,
    pub enabled: bool,
    pub route_to_all: bool,
    pub outputs: Vec<String>,
    /// Sorties toujours exclues de cette route, même en mode `route_to_all`.
    pub exclude_outputs: Vec<String>,
    pub gain_db: f32,
    pub mute: bool,
}

impl Default for RouteSettings {
    fn default() -> Self {
        Self {
            id: "system".into(),
            target: CaptureTarget::System,
            enabled: true,
            route_to_all: true,
            outputs: Vec::new(),
            exclude_outputs: Vec::new(),
            gain_db: 0.0,
            mute: false,
        }
    }
}

impl RouteSettings {
    pub fn from_spec(s: &RouteSpec) -> Self {
        Self {
            id: s.id.clone(),
            target: s.target.clone(),
            enabled: s.enabled,
            route_to_all: s.route_to_all,
            outputs: s.outputs.clone(),
            exclude_outputs: s.exclude_outputs.clone(),
            gain_db: s.gain_db,
            mute: s.mute,
        }
    }

    pub fn to_spec(&self) -> RouteSpec {
        RouteSpec {
            id: self.id.clone(),
            target: self.target.clone(),
            enabled: self.enabled,
            route_to_all: self.route_to_all,
            outputs: self.outputs.clone(),
            exclude_outputs: self.exclude_outputs.clone(),
            gain_db: finite_or(self.gain_db, 0.0).clamp(-24.0, 24.0),
            mute: self.mute,
        }
    }

    pub fn sanitize(&mut self) {
        if self.id.trim().is_empty() {
            self.id = self.target.route_id();
        }
        self.exclude_outputs.retain(|o| !o.trim().is_empty());
        self.exclude_outputs.dedup();
        self.gain_db = finite_or(self.gain_db, 0.0).clamp(-24.0, 24.0);
    }
}

/// Réglage persistant d'une application routée vers son câble virtuel dédié.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DedicatedRouteSettings {
    pub exe_name: String,
    pub display_name: String,
    pub cable_name: String,
    pub serial: Option<String>,
    /// Route de l'application avant le routage dédié, restaurée à l'arrêt.
    pub previous_route: Option<RouteSettings>,
}

impl Default for DedicatedRouteSettings {
    fn default() -> Self {
        Self {
            exe_name: String::new(),
            display_name: String::new(),
            cable_name: String::new(),
            serial: None,
            previous_route: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub latency: LatencyMode,
    pub stream_mode: StreamMode,
    #[serde(default)]
    pub outputs: Vec<OutputEntry>,
    #[serde(default)]
    pub routes: Vec<RouteSettings>,
}

impl Profile {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let mut p: Profile =
            serde_json::from_str(text).map_err(|e| format!("profil JSON illisible : {e}"))?;
        if p.name.trim().is_empty() {
            p.name = "Profil importé".into();
        }
        for o in &mut p.outputs {
            o.settings.sanitize();
        }
        for r in &mut p.routes {
            r.sanitize();
        }
        Ok(p)
    }
}

/// Règle de bascule automatique (Device Switcher) : lorsqu'un périphérique
/// correspondant est connecté (ex. casque Nothing), redirige le son selon
/// la règle puis restaure l'état précédent dès sa déconnexion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SwitchRule {
    pub id: String,
    pub name: String,
    pub match_text: String,
    pub device_id: Option<String>,
    pub enabled: bool,
    pub exclusive_only: bool,
    pub profile: Option<String>,
    pub auto_isolate: bool,
    pub output_settings: Option<OutputSettings>,
}

impl Default for SwitchRule {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            match_text: String::new(),
            device_id: None,
            enabled: true,
            exclusive_only: true,
            profile: None,
            auto_isolate: false,
            output_settings: None,
        }
    }
}

impl SwitchRule {
    pub fn sanitize(&mut self) {
        self.match_text = self.match_text.trim().to_string();
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            self.name = if !self.match_text.is_empty() {
                self.match_text.clone()
            } else {
                "Règle".into()
            };
        }
        if self.id.trim().is_empty() {
            let base = if !self.match_text.is_empty() {
                self.match_text.to_lowercase()
            } else {
                self.name.to_lowercase()
            };
            self.id = format!("sw:{base}");
        }
        if self
            .device_id
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            self.device_id = None;
        }
        if self.profile.as_deref().is_some_and(|s| s.trim().is_empty()) {
            self.profile = None;
        }
        if let Some(os) = &mut self.output_settings {
            os.sanitize();
        }
    }
}

/// Tous les réglages de l'application.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub latency: LatencyMode,
    pub stream_mode: StreamMode,
    pub outputs: Vec<OutputEntry>,
    pub routes: Vec<RouteSettings>,
    // Migration depuis v0.1
    #[serde(skip_serializing)]
    pub live_target: Option<CaptureTarget>,
    #[serde(skip_serializing)]
    pub live_gain_db: Option<f32>,
    #[serde(skip_serializing)]
    pub capture_running: Option<bool>,
    pub profiles: Vec<Profile>,
    pub active_profile: Option<String>,
    pub selected: Option<String>,
    /// Position du curseur volume master (0..1, courbe perceptive).
    pub master_volume: f32,
    pub master_mute: bool,
    pub start_minimized: bool,
    pub auto_isolate: bool,
    pub global_hotkeys: bool,
    pub auto_check_updates: bool,
    pub device_switcher_enabled: bool,
    pub switch_rules: Vec<SwitchRule>,
    pub window_size: Option<[f32; 2]>,
    pub window_pos: Option<[f32; 2]>,
    /// Sortie par défaut Windows d'avant l'isolation anti-écho : conservée le
    /// temps de l'isolation pour pouvoir la restaurer même après un arrêt
    /// brutal (coupure de courant, fin de tâche forcée).
    pub isolation_previous_default: Option<String>,
    /// Applications routées vers un câble virtuel dédié (exclusif).
    pub dedicated_routes: Vec<DedicatedRouteSettings>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            latency: LatencyMode::Low,
            stream_mode: StreamMode::Shared,
            outputs: Vec::new(),
            // Vide au défaut : `sanitize()` crée la route système par défaut
            // ou migre `live_target` / `live_gain_db` / `capture_running` (v0.1).
            routes: Vec::new(),
            live_target: None,
            live_gain_db: None,
            capture_running: None,
            profiles: Vec::new(),
            active_profile: None,
            selected: None,
            master_volume: 1.0,
            master_mute: false,
            start_minimized: true,
            auto_isolate: false,
            global_hotkeys: true,
            auto_check_updates: true,
            device_switcher_enabled: true,
            switch_rules: Vec::new(),
            window_size: None,
            window_pos: None,
            isolation_previous_default: None,
            dedicated_routes: Vec::new(),
        }
    }
}

impl Settings {
    pub fn sanitize(&mut self) {
        self.master_volume = finite_or(self.master_volume, 1.0).clamp(0.0, 1.0);
        for o in &mut self.outputs {
            o.settings.sanitize();
        }
        // Migration v0.1 -> v0.2 : crée une route si `routes` est vide et `live_target` existait.
        if self.routes.is_empty() {
            if let Some(target) = self.live_target.take() {
                self.routes.push(RouteSettings {
                    id: target.route_id(),
                    target,
                    enabled: self.capture_running.unwrap_or(true),
                    route_to_all: true,
                    outputs: Vec::new(),
                    exclude_outputs: Vec::new(),
                    gain_db: finite_or(self.live_gain_db.unwrap_or(0.0), 0.0).clamp(-24.0, 24.0),
                    mute: false,
                });
            } else {
                self.routes.push(RouteSettings::default());
            }
        }
        self.live_target = None;
        self.live_gain_db = None;
        self.capture_running = None;

        for r in &mut self.routes {
            r.sanitize();
        }
        self.dedicated_routes.retain(|d| {
            !d.exe_name.trim().is_empty() && !d.cable_name.trim().is_empty()
        });
        for d in &mut self.dedicated_routes {
            d.exe_name = d.exe_name.trim().to_lowercase();
            d.display_name = d.display_name.trim().to_string();
            d.cable_name = d.cable_name.trim().to_string();
            if let Some(prev) = &mut d.previous_route {
                prev.sanitize();
            }
        }
        let mut seen_exes = std::collections::HashSet::new();
        self.dedicated_routes
            .retain(|d| seen_exes.insert(d.exe_name.clone()));
        for p in &mut self.profiles {
            for o in &mut p.outputs {
                o.settings.sanitize();
            }
            for r in &mut p.routes {
                r.sanitize();
            }
        }
        for rule in &mut self.switch_rules {
            rule.sanitize();
        }
        self.switch_rules
            .retain(|r| !r.match_text.is_empty() || r.device_id.is_some());
        if let Some([w, h]) = self.window_size {
            if !w.is_finite() || !h.is_finite() || w < 640.0 || h < 420.0 {
                self.window_size = None;
            }
        }
        if let Some([x, y]) = self.window_pos {
            if !x.is_finite() || !y.is_finite() || x < -4000.0 || y < -4000.0 || x > 10000.0 || y > 10000.0 {
                self.window_pos = None;
            }
        }
        if self
            .isolation_previous_default
            .as_deref()
            .is_some_and(|id| id.trim().is_empty())
        {
            self.isolation_previous_default = None;
        }
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let mut s: Settings = serde_json::from_str(text)
            .map_err(|e| format!("fichier de réglages illisible : {e}"))?;
        s.sanitize();
        Ok(s)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn load_from(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(Self::from_json(&text)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("lecture des réglages impossible : {e}")),
        }
    }

    /// Écriture atomique avec 3 tentatives de renommage (résiste aux verrous
    /// transitoires Windows Defender / OneDrive).
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("création du dossier de réglages impossible : {e}"))?;
        }
        let tmp = path.with_extension("json.tmp");
        let text = self.to_json();
        std::fs::write(&tmp, text.as_bytes())
            .map_err(|e| format!("écriture des réglages impossible : {e}"))?;
        let mut last_err = None;
        for attempt in 0..3 {
            match std::fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
        Err(format!(
            "enregistrement des réglages impossible : {}",
            last_err.unwrap()
        ))
    }

    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData\\Roaming")))?;
        Some(base.join(APP_DIR).join(FILE_NAME))
    }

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

/// Détermine quel profil charger automatiquement au démarrage lorsque `outputs` est vide :
/// 1. `active_profile` s'il correspond à un profil existant ;
/// 2. l'unique profil enregistré si `profiles.len() == 1` ;
/// 3. sinon `None`.
pub fn pick_startup_profile(active: Option<&str>, profiles: &[Profile]) -> Option<String> {
    if let Some(name) = active {
        if profiles.iter().any(|p| p.name == name) {
            return Some(name.to_string());
        }
    }
    if profiles.len() == 1 {
        return Some(profiles[0].name.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_v01_json_to_v02() {
        let legacy = r#"{
            "latency": "balanced",
            "stream_mode": "shared",
            "file_loop": true,
            "live_gain_db": -3.5,
            "outputs": [
                {
                    "device_id": "sub",
                    "settings": {
                        "gain": 0.9,
                        "low_gain_db": 4.0,
                        "mid_gain_db": -2.0,
                        "high_gain_db": 1.5,
                        "lpf_enabled": true,
                        "lpf_hz": 90.0
                    }
                }
            ],
            "live_target": {"kind": "system"},
            "capture_running": true,
            "source_tab": "live",
            "master_volume": 0.7
        }"#;
        let s = Settings::from_json(legacy).expect("migration v0.1 réussie");
        assert_eq!(s.outputs.len(), 1);
        let bands = s.outputs[0].settings.effective_bands();
        assert_eq!(bands[0].gain_db, 4.0);
        assert_eq!(bands[2].gain_db, -2.0);
        assert_eq!(bands[4].gain_db, 1.5);
        assert_eq!(s.outputs[0].settings.lpf_hz, 90.0);
        assert_eq!(s.routes.len(), 1);
        assert_eq!(s.routes[0].gain_db, -3.5);
        assert!(s.routes[0].enabled);
    }

    #[test]
    fn round_trip_profile_json() {
        let p = Profile {
            name: "Caisson + Enceintes".into(),
            latency: LatencyMode::Low,
            stream_mode: StreamMode::Shared,
            outputs: vec![OutputEntry {
                device_id: "d1".into(),
                settings: OutputSettings {
                    alias: Some("Caisson".into()),
                    mono: true,
                    lpf_enabled: true,
                    lpf_hz: 85.0,
                    lpf_slope: FilterSlope::Db24,
                    bands: Some(default_eq_bands()),
                    ..OutputSettings::default()
                },
            }],
            routes: vec![RouteSettings {
                id: "app:discord.exe".into(),
                target: CaptureTarget::App {
                    exe_name: "discord.exe".into(),
                    display_name: "Discord".into(),
                },
                enabled: true,
                route_to_all: false,
                outputs: vec!["d1".into()],
                exclude_outputs: Vec::new(),
                gain_db: 1.5,
                mute: false,
            }],
        };
        let back = Profile::from_json(&p.to_json()).unwrap();
        assert_eq!(p, back);
    }

    #[test]
    fn apply_to_control_preserves_and_clamps() {
        let ctl = OutputControl::new();
        let s = OutputSettings {
            alias: Some("Bureau".into()),
            gain: 9.0,
            balance: -2.0,
            mono: true,
            limiter: false,
            lpf_hz: 10.0,
            lpf_slope: FilterSlope::Db24,
            ..OutputSettings::default()
        };
        s.apply(&ctl);
        assert_eq!(ctl.alias().as_deref(), Some("Bureau"));
        assert_eq!(ctl.gain(), MAX_GAIN);
        assert_eq!(ctl.balance(), -1.0);
        assert!(ctl.mono());
        assert!(!ctl.limiter());
        assert_eq!(ctl.lpf_hz(), 20.0);
        assert_eq!(ctl.lpf_slope(), FilterSlope::Db24);
    }

    #[test]
    fn pick_startup_profile_handles_single_and_active() {
        let mk_prof = |name: &str| Profile {
            name: name.into(),
            latency: LatencyMode::Low,
            stream_mode: StreamMode::Shared,
            outputs: Vec::new(),
            routes: Vec::new(),
        };
        let single = vec![mk_prof("NOAH")];
        assert_eq!(
            pick_startup_profile(None, &single),
            Some("NOAH".to_string())
        );
        assert_eq!(
            pick_startup_profile(Some("INCONNU"), &single),
            Some("NOAH".to_string())
        );

        let multi = vec![mk_prof("Jeux"), mk_prof("Musique")];
        assert_eq!(
            pick_startup_profile(Some("Musique"), &multi),
            Some("Musique".to_string())
        );
        assert_eq!(pick_startup_profile(None, &multi), None);
        assert_eq!(pick_startup_profile(Some("Absent"), &multi), None);
        assert_eq!(pick_startup_profile(None, &[]), None);
    }

    #[test]
    fn settings_disk_round_trip_preserves_outputs_routes_and_profiles() {
        let dir = std::env::temp_dir().join(format!("dfw-settings-rt-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut bands = default_eq_bands();
        bands[0].gain_db = 4.5;
        let out = OutputEntry {
            device_id: "out-1".into(),
            settings: OutputSettings {
                alias: Some("Caisson".into()),
                gain: 0.8,
                balance: -0.2,
                mono: true,
                limiter: true,
                mute: false,
                eq_enabled: true,
                bands: Some(bands),
                hpf_enabled: true,
                hpf_hz: 60.0,
                hpf_slope: FilterSlope::Db24,
                lpf_enabled: true,
                lpf_hz: 110.0,
                lpf_slope: FilterSlope::Db24,
                notch_enabled: true,
                notch_hz: 155.0,
                notch_gain_db: -14.0,
                notch_q: 9.5,
                invert: false,
                delay_ms: 8.0,
                ..OutputSettings::default()
            },
        };
        let route = RouteSettings {
            id: "app:spotify.exe".into(),
            target: CaptureTarget::App {
                exe_name: "spotify.exe".into(),
                display_name: "Spotify".into(),
            },
            enabled: true,
            route_to_all: false,
            outputs: vec!["out-1".into()],
            exclude_outputs: Vec::new(),
            gain_db: -2.0,
            mute: false,
        };
        let profile = Profile {
            name: "Soir".into(),
            latency: LatencyMode::Balanced,
            stream_mode: StreamMode::Shared,
            outputs: vec![out.clone()],
            routes: vec![route.clone()],
        };
        let rule = SwitchRule {
            id: "sw:nothing".into(),
            name: "Nothing".into(),
            match_text: "Nothing".into(),
            device_id: None,
            enabled: true,
            exclusive_only: true,
            profile: Some("Soir".into()),
            auto_isolate: true,
            output_settings: Some(OutputSettings {
                gain: 1.4,
                notch_enabled: true,
                notch_hz: 180.0,
                notch_gain_db: -10.0,
                notch_q: 6.0,
                ..OutputSettings::default()
            }),
        };
        let mut s = Settings {
            latency: LatencyMode::Balanced,
            stream_mode: StreamMode::Shared,
            outputs: vec![out],
            routes: vec![route],
            profiles: vec![profile],
            active_profile: Some("Soir".into()),
            master_volume: 0.65,
            device_switcher_enabled: true,
            switch_rules: vec![rule],
            ..Settings::default()
        };
        s.sanitize();
        s.save_to(&path).expect("save_to OK");
        let loaded = Settings::load_from(&path)
            .expect("load_from OK")
            .expect("Some");
        assert_eq!(loaded, s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn route_exclusion_and_dedicated_route_round_trip() {
        let route = RouteSettings {
            id: "system".into(),
            target: CaptureTarget::System,
            enabled: true,
            route_to_all: true,
            outputs: Vec::new(),
            exclude_outputs: vec!["cable-dedie".into()],
            gain_db: 0.0,
            mute: false,
        };
        let spec = route.to_spec();
        assert!(!spec.routes_to("cable-dedie"));
        assert!(spec.routes_to("sortie-principale"));

        let mut s = Settings::default();
        s.routes = vec![route];
        s.dedicated_routes = vec![DedicatedRouteSettings {
            exe_name: "spotify.exe".into(),
            display_name: "Spotify".into(),
            cable_name: "Spotify".into(),
            serial: Some("ABCD1234".into()),
            previous_route: None,
        }];
        let back = Settings::from_json(&s.to_json()).unwrap();
        assert_eq!(back.dedicated_routes, s.dedicated_routes);
        assert_eq!(back.routes[0].exclude_outputs, vec!["cable-dedie"]);
    }
}
