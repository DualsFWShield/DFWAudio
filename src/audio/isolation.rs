//! Isolation anti-écho (prévention de la double lecture en mode « Tout le PC » / par appli).
//!
//! Lorsque DFW Audio Router capte le son des applications et le diffuse vers la
//! sortie physique par défaut de Windows, Windows continue aussi d'envoyer le son
//! brut des applications vers cette même sortie → double lecture (écho, phasing,
//! filtres/volume master contournés).
//!
//! La solution consiste à placer un périphérique « puits » (idéalement un câble
//! virtuel comme Patchd Desktop ou VB-Cable, sinon une sortie physique secondaire
//! mise en muet) comme sortie par défaut de Windows via `IPolicyConfig`.
//! L'état d'origine est intégralement restauré à la fermeture de l'application.

use super::devices::{default_render_endpoint, open_device, DeviceInfo};
use super::ComGuard;
use crate::logger;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, ERole, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

// CLSID CPolicyConfigClient : {870af99c-171d-4f9e-af0d-e63df40c2bc9}
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
// IID IPolicyConfig (Win 7/8/10/11) : {f8679f50-850a-41cf-9c72-430f290290c8}
const IID_POLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

/// Définit le périphérique audio par défaut de Windows pour un rôle donné via la
/// vtable de `IPolicyConfig` (slot 2 = Release, slot 13 = SetDefaultEndpoint).
fn set_default_endpoint_for_role(device_id: &str, role: ERole) -> Result<(), String> {
    let _com = ComGuard::new();
    let mut raw: *mut c_void = ptr::null_mut();
    unsafe {
        let obj: windows::core::IUnknown =
            CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)
                .map_err(|e| format!("IPolicyConfig indisponible : {e}"))?;
        let hr = obj.query(&IID_POLICY_CONFIG, &mut raw);
        if hr.is_err() || raw.is_null() {
            return Err(format!("interface IPolicyConfig introuvable (0x{:08X})", hr.0 as u32));
        }
    }
    struct ReleaseGuard(*mut c_void);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let vtable = *(self.0 as *const *const usize);
                    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(*vtable.add(2));
                    let _ = release(self.0);
                }
            }
        }
    }
    let _guard = ReleaseGuard(raw);
    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    let hr = unsafe {
        let vtable = *(raw as *const *const usize);
        let set_default: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT =
            std::mem::transmute(*vtable.add(13));
        set_default(raw, PCWSTR(wide.as_ptr()), role.0)
    };
    if hr.is_err() {
        return Err(format!(
            "SetDefaultEndpoint refusé (0x{:08X})",
            hr.0 as u32
        ));
    }
    Ok(())
}

/// Définit le périphérique de lecture par défaut pour les trois rôles Windows.
pub fn set_default_render_endpoint(device_id: &str) -> Result<(), String> {
    let mut last_err = None;
    for role in [eConsole, eMultimedia, eCommunications] {
        if let Err(e) = set_default_endpoint_for_role(device_id, role) {
            last_err = Some(e);
        }
    }
    if let Some(e) = last_err {
        // Si au moins eConsole échoue, remonter l'erreur.
        if set_default_endpoint_for_role(device_id, eConsole).is_err() {
            return Err(e);
        }
    }
    Ok(())
}

fn read_endpoint_mute(device_id: &str) -> Option<bool> {
    let _com = ComGuard::new();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let device = open_device(&enumerator, device_id).ok()?;
    let ep: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    unsafe { ep.GetMute() }.ok().map(|b| b.as_bool())
}

fn write_endpoint_mute(device_id: &str, mute: bool) -> Result<(), String> {
    let _com = ComGuard::new();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur indisponible : {e}"))?;
    let device = open_device(&enumerator, device_id)?;
    let ep: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("volume endpoint indisponible : {e}"))?;
    unsafe { ep.SetMute(mute, ptr::null()) }
        .map_err(|e| format!("SetMute refusé : {e}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkCandidate {
    pub device_id: String,
    pub name: String,
    pub is_virtual: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IsolationStatus {
    /// La sortie par défaut Windows n'est pas utilisée comme sortie active DFW.
    AlreadyIsolated {
        sink_name: String,
        is_virtual: bool,
        managed: bool,
    },
    /// Risque de double lecture : la sortie par défaut Windows est AUSSI une sortie active DFW.
    DoublePlaybackRisk {
        default_id: String,
        default_name: String,
        suggested_sink: Option<SinkCandidate>,
    },
    NoDefaultDevice,
}

/// Classe tous les périphériques « puits » possibles, du meilleur au moins bon :
/// 0) câble(s) virtuel(s) DFW inutilisé(s), 1) autre câble/périphérique virtuel
/// inutilisé, 2) sortie physique secondaire inutilisée (qui sera mise en muet).
/// Les sorties actives de DFW Audio Router sont exclues.
pub fn rank_sink_candidates(render: &[DeviceInfo], active_output_ids: &[String]) -> Vec<SinkCandidate> {
    let free = |d: &&DeviceInfo| !active_output_ids.contains(&d.id);
    let mut out = Vec::new();
    for d in render
        .iter()
        .filter(free)
        .filter(|d| d.is_virtual && d.name.to_lowercase().contains("dfw"))
    {
        out.push(SinkCandidate {
            device_id: d.id.clone(),
            name: d.short_name(),
            is_virtual: true,
        });
    }
    for d in render
        .iter()
        .filter(free)
        .filter(|d| d.is_virtual && !d.name.to_lowercase().contains("dfw"))
    {
        out.push(SinkCandidate {
            device_id: d.id.clone(),
            name: d.short_name(),
            is_virtual: true,
        });
    }
    for d in render.iter().filter(free).filter(|d| !d.is_virtual) {
        out.push(SinkCandidate {
            device_id: d.id.clone(),
            name: d.short_name(),
            is_virtual: false,
        });
    }
    out
}

/// Choisit le meilleur périphérique « puits » parmi les sorties actives de Windows
/// qui ne sont PAS utilisées comme sorties actives par DFW Audio Router.
pub fn pick_sink_candidate(render: &[DeviceInfo], active_output_ids: &[String]) -> Option<SinkCandidate> {
    rank_sink_candidates(render, active_output_ids).into_iter().next()
}

/// Gère le basculement temporaire de la sortie par défaut Windows vers un puits
/// isolé, puis sa restauration propre à l'arrêt de l'application.
pub struct IsolationManager {
    previous_default_id: Option<String>,
    active_sink: Option<SinkCandidate>,
    previous_sink_mute: Option<bool>,
}

impl Default for IsolationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl IsolationManager {
    pub fn new() -> Self {
        Self {
            previous_default_id: None,
            active_sink: None,
            previous_sink_mute: None,
        }
    }

    pub fn is_managed(&self) -> bool {
        self.active_sink.is_some()
    }

    pub fn active_sink(&self) -> Option<&SinkCandidate> {
        self.active_sink.as_ref()
    }

    /// Sortie par défaut Windows d'avant l'activation de l'isolation.
    pub fn previous_default_id(&self) -> Option<&str> {
        self.previous_default_id.as_deref()
    }

    /// Réinjecte la sortie par défaut mémorisée dans les réglages (reprise après
    /// un arrêt interrompu de l'application pendant l'isolation).
    pub fn set_previous_default_id(&mut self, id: Option<String>) {
        self.previous_default_id = id;
    }

    /// Version rapide sans appel COM sur le thread UI : si `render` n'a pas encore
    /// été énuméré, renvoie `NoDefaultDevice` au lieu de bloquer sur `CoCreateInstance`.
    pub fn status_fast(&self, render: &[DeviceInfo], active_output_ids: &[String]) -> IsolationStatus {
        let Some(def) = render.iter().find(|d| d.is_default) else {
            return IsolationStatus::NoDefaultDevice;
        };
        if active_output_ids.contains(&def.id) {
            IsolationStatus::DoublePlaybackRisk {
                default_id: def.id.clone(),
                default_name: def.short_name(),
                suggested_sink: pick_sink_candidate(render, active_output_ids),
            }
        } else {
            IsolationStatus::AlreadyIsolated {
                sink_name: def.short_name(),
                is_virtual: def.is_virtual,
                managed: self
                    .active_sink
                    .as_ref()
                    .map(|s| s.device_id == def.id)
                    .unwrap_or(false),
            }
        }
    }

    pub fn status(&self, render: &[DeviceInfo], active_output_ids: &[String]) -> IsolationStatus {
        let default_dev = render.iter().find(|d| d.is_default).cloned();
        let Some(def) = default_dev else {
            // Vérification COM rapide si `render` est encore vide.
            let _com = ComGuard::new();
            let fallback = unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .ok()
                .and_then(|e| default_render_endpoint(&e));
            let Some((id, name)) = fallback else {
                return IsolationStatus::NoDefaultDevice;
            };
            if active_output_ids.contains(&id) {
                return IsolationStatus::DoublePlaybackRisk {
                    default_id: id,
                    default_name: name,
                    suggested_sink: pick_sink_candidate(render, active_output_ids),
                };
            }
            return IsolationStatus::AlreadyIsolated {
                sink_name: name,
                is_virtual: super::devices::is_virtual_name(&id),
                managed: self.is_managed(),
            };
        };

        if active_output_ids.contains(&def.id) {
            IsolationStatus::DoublePlaybackRisk {
                default_id: def.id.clone(),
                default_name: def.short_name(),
                suggested_sink: pick_sink_candidate(render, active_output_ids),
            }
        } else {
            IsolationStatus::AlreadyIsolated {
                sink_name: def.short_name(),
                is_virtual: def.is_virtual,
                managed: self
                    .active_sink
                    .as_ref()
                    .map(|s| s.device_id == def.id)
                    .unwrap_or(false),
            }
        }
    }

    /// Bascule la sortie par défaut Windows vers `sink`. Si `sink` est un
    /// périphérique physique, il est mis en muet pour éviter toute sortie brute.
    pub fn activate(
        &mut self,
        sink: &SinkCandidate,
        force_muted_flag: &AtomicBool,
    ) -> Result<(), String> {
        let _com = ComGuard::new();
        let prev_default = unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .ok()
        .and_then(|e| default_render_endpoint(&e).map(|(id, _)| id));

        if self.previous_default_id.is_none() {
            self.previous_default_id = prev_default;
        }

        let mut prev_mute = None;
        if !sink.is_virtual {
            prev_mute = read_endpoint_mute(&sink.device_id);
            write_endpoint_mute(&sink.device_id, true)?;
            force_muted_flag.store(true, Ordering::Release);
        } else {
            force_muted_flag.store(false, Ordering::Release);
        }

        if let Err(e) = set_default_render_endpoint(&sink.device_id) {
            if let Some(m) = prev_mute {
                let _ = write_endpoint_mute(&sink.device_id, m);
            }
            force_muted_flag.store(false, Ordering::Release);
            return Err(e);
        }

        self.previous_sink_mute = prev_mute;
        self.active_sink = Some(sink.clone());
        logger::info(format!(
            "Isolation anti-écho activée vers « {} » ({})",
            sink.name,
            if sink.is_virtual {
                "virtuel"
            } else {
                "physique mis en muet"
            }
        ));
        Ok(())
    }

    /// Restaure la sortie par défaut et l'état muet précédents.
    pub fn restore(&mut self, force_muted_flag: &AtomicBool) {
        let sink = self.active_sink.take();
        let prev_default = self.previous_default_id.take();
        let prev_mute = self.previous_sink_mute.take();
        force_muted_flag.store(false, Ordering::Release);

        if let Some(prev_id) = prev_default {
            match set_default_render_endpoint(&prev_id) {
                Ok(()) => logger::info("Isolation anti-écho : sortie par défaut restaurée."),
                Err(e) => logger::warn(format!(
                    "Impossible de restaurer la sortie par défaut : {e}"
                )),
            }
        }
        if let (Some(s), Some(m)) = (sink, prev_mute) {
            let _ = write_endpoint_mute(&s.device_id, m);
        }
    }
}

impl Drop for IsolationManager {
    fn drop(&mut self) {
        if self.active_sink.is_some() || self.previous_default_id.is_some() {
            let flag = AtomicBool::new(false);
            self.restore(&flag);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_dev(id: &str, name: &str, is_virtual: bool) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            name: name.into(),
            display_name: name.into(),
            role_name: None,
            adapter_name: None,
            is_default: false,
            is_virtual,
            format: None,
            max_format: None,
            supported_rates: Vec::new(),
            supported_bits: Vec::new(),
        }
    }

    #[test]
    fn pick_sink_prefers_dfw_virtual_then_other_virtual_then_physical() {
        let render = vec![
            mk_dev("phys", "Casque (Realtek)", false),
            mk_dev("vb", "CABLE Input (VB-Audio Virtual Cable)", true),
            mk_dev("dfw", "DFW Audio", true),
        ];
        assert_eq!(pick_sink_candidate(&render, &[]).unwrap().device_id, "dfw");
        assert_eq!(
            pick_sink_candidate(&render, &["dfw".into()]).unwrap().device_id,
            "vb"
        );
        assert_eq!(
            pick_sink_candidate(&render, &["dfw".into(), "vb".into()])
                .unwrap()
                .device_id,
            "phys"
        );
        assert!(pick_sink_candidate(&render, &["dfw".into(), "vb".into(), "phys".into()]).is_none());
    }
}
