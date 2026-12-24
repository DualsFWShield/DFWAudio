//! Énumération des endpoints audio Windows : vrai nom d'appareil (sans le
//! générique « Haut-parleurs »), format Windows configuré
//! (`PKEY_AudioEngine_DeviceFormat`) et capacité maximale matérielle
//! (`IsFormatSupported`).

use super::format::{
    extensible_format, format_khz, parse_wave_format, pcm_simple, AudioFormat, SampleFormat,
};
use super::ComGuard;
use std::collections::HashMap;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_DeviceInterface_FriendlyName, PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, PKEY_AudioEngine_DeviceFormat, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Render,
    Capture,
}

impl Flow {
    fn data_flow(self) -> windows::Win32::Media::Audio::EDataFlow {
        match self {
            Flow::Render => eRender,
            Flow::Capture => eCapture,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub id: String,
    /// Nom complet Windows (`PKEY_Device_FriendlyName`).
    pub name: String,
    /// Vrai nom affiché dans l'UI (ex. `"Sound Blaster GS5"` au lieu de `"Haut-parleurs"`).
    pub display_name: String,
    /// Rôle générique éventuel (ex. `"Haut-parleurs"`, `"Casque"`).
    pub role_name: Option<String>,
    /// Nom du périphérique / adaptateur (ex. `"Sound Blaster GS5"`).
    pub adapter_name: Option<String>,
    pub is_default: bool,
    pub is_virtual: bool,
    /// Format réel configuré dans Windows (`PKEY_AudioEngine_DeviceFormat`, sinon `GetMixFormat`).
    pub format: Option<AudioFormat>,
    /// Meilleur format supporté matériellement par le périphérique.
    pub max_format: Option<AudioFormat>,
    /// Fréquences supportées (triées croissantes, dédupliquées).
    pub supported_rates: Vec<u32>,
    /// Profondeurs de bits valides supportées (triées croissantes, dédupliquées).
    pub supported_bits: Vec<u16>,
}

impl DeviceInfo {
    pub fn format_label(&self) -> String {
        self.format
            .map(|f| f.label())
            .unwrap_or_else(|| "format inconnu".into())
    }

    pub fn short_name(&self) -> String {
        if !self.display_name.is_empty() {
            self.display_name.clone()
        } else {
            self.name.clone()
        }
    }

    /// Résumé qualité détaillé (ex. `"24 bits · 48 kHz (max 24 bits · 96 kHz)"`).
    pub fn quality_summary(&self) -> String {
        match (self.format, self.max_format) {
            (Some(cur), Some(max)) if max.quality_rank() > cur.quality_rank() => {
                format!("{} (max {})", cur.quality_label(), max.quality_label())
            }
            (Some(cur), _) => cur.quality_label(),
            (None, Some(max)) => format!("max {}", max.quality_label()),
            (None, None) => "format inconnu".into(),
        }
    }

    /// Résumé qualité compact (ex. `"24b · 48 kHz · max 24b/96 kHz"`).
    pub fn compact_quality_summary(&self) -> String {
        match (self.format, self.max_format) {
            (Some(cur), Some(max)) if max.quality_rank() > cur.quality_rank() => {
                let max_tag = if max.format == SampleFormat::F32 {
                    "32f".to_string()
                } else {
                    format!("{}b", max.valid_bits)
                };
                format!(
                    "{} · max {max_tag}/{} kHz",
                    cur.compact_quality(),
                    format_khz(max.sample_rate)
                )
            }
            (Some(cur), _) => cur.compact_quality(),
            (None, Some(max)) => max.compact_quality(),
            (None, None) => "format inconnu".into(),
        }
    }

    /// Liste lisible des formats supportés (ex. `"44,1 · 48 · 96 kHz · 16 / 24 bits"`).
    pub fn supported_summary(&self) -> Option<String> {
        if self.supported_rates.is_empty() && self.supported_bits.is_empty() {
            return None;
        }
        let rates = self
            .supported_rates
            .iter()
            .map(|r| format_khz(*r))
            .collect::<Vec<_>>()
            .join(" · ");
        let bits = self
            .supported_bits
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join(" / ");
        match (!rates.is_empty(), !bits.is_empty()) {
            (true, true) => Some(format!("{rates} kHz · {bits} bits")),
            (true, false) => Some(format!("{rates} kHz")),
            (false, true) => Some(format!("{bits} bits")),
            _ => None,
        }
    }
}

pub fn is_virtual_name(name: &str) -> bool {
    let n = name.to_lowercase();
    [
        "virtual",
        "cable",
        "voicemod",
        "patchd",
        "voicemeeter",
        "vb-audio",
        "wave link",
        "sonar",
        "blackhole",
        "soundflower",
        "dante",
        "dfw audio",
        "dfw virtual",
    ]
    .iter()
    .any(|k| n.contains(k))
}

/// Vérifie si `dev` correspond à un câble virtuel géré (nom de produit USB).
pub fn device_matches_cable_name(dev: &DeviceInfo, cable_name: &str) -> bool {
    let needle = cable_name.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    if dev.display_name.trim().eq_ignore_ascii_case(&needle)
        || dev.name.trim().eq_ignore_ascii_case(&needle)
    {
        return true;
    }
    if let Some(adapter) = &dev.adapter_name {
        if adapter.trim().eq_ignore_ascii_case(&needle) {
            return true;
        }
    }
    dev.name.to_lowercase().contains(&format!("({needle})"))
}

/// Marque comme virtuels les endpoints Windows appartenant aux câbles USB Audio 2.0 gérés.
pub fn mark_managed_virtual_devices(devices: &mut [DeviceInfo], cable_names: &[String]) {
    if cable_names.is_empty() {
        return;
    }
    for dev in devices.iter_mut() {
        if !dev.is_virtual && cable_names.iter().any(|c| device_matches_cable_name(dev, c)) {
            dev.is_virtual = true;
        }
    }
}

fn is_generic_role(s: &str) -> bool {
    let n = s.trim().to_lowercase();
    matches!(
        n.as_str(),
        "haut-parleurs"
            | "haut-parleur"
            | "speakers"
            | "speaker"
            | "casque"
            | "headphones"
            | "headset"
            | "écouteurs"
            | "casque pour téléphone"
            | "headset earphone"
            | "microphone"
            | "micro"
            | "ligne"
            | "line out"
            | "line in"
            | "sortie numérique"
            | "audio numérique"
            | "digital output"
            | "digital audio"
            | "spdif"
            | "realtek digital output"
    )
}

fn split_friendly_name(name: &str) -> (String, Option<String>) {
    let n = name.trim();
    if let Some(pos) = n.rfind(" (") {
        if n.ends_with(')') && pos > 0 {
            let desc = n[..pos].trim().to_string();
            let adapter = n[pos + 2..n.len() - 1].trim().to_string();
            return (desc, (!adapter.is_empty()).then_some(adapter));
        }
    }
    (n.to_string(), None)
}

/// Calcule les noms affichés sans préfixe générique (« Haut-parleurs ») et sans collision.
pub fn compute_display_names(devices: &mut [DeviceInfo]) {
    let mut adapter_counts: HashMap<String, usize> = HashMap::new();
    for d in devices.iter() {
        let parsed_adapter = d
            .adapter_name
            .clone()
            .or_else(|| split_friendly_name(&d.name).1);
        if let Some(a) = parsed_adapter {
            *adapter_counts.entry(a.trim().to_lowercase()).or_insert(0) += 1;
        }
    }

    for d in devices.iter_mut() {
        let (fallback_desc, fallback_adapter) = split_friendly_name(&d.name);
        let desc = d
            .role_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_desc);
        let adapter = d
            .adapter_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or(fallback_adapter);

        match adapter {
            None => {
                d.display_name = desc;
                d.role_name = None;
            }
            Some(ref a) if a.eq_ignore_ascii_case(&desc) => {
                d.display_name = desc;
                d.role_name = None;
            }
            Some(ref a) if is_generic_role(&desc) => {
                let count = adapter_counts
                    .get(&a.trim().to_lowercase())
                    .copied()
                    .unwrap_or(1);
                if count <= 1 {
                    d.display_name = a.clone();
                } else {
                    d.display_name = format!("{a} · {desc}");
                }
                d.role_name = Some(desc);
                d.adapter_name = Some(a.clone());
            }
            Some(a) => {
                d.display_name = desc;
                d.role_name = None;
                d.adapter_name = Some(a);
            }
        }
    }
}

fn pwstr_to_string(pw: PWSTR) -> String {
    let s = unsafe { pw.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(pw.0 as _)) };
    s
}

fn device_id(device: &IMMDevice) -> Option<String> {
    let pw = unsafe { device.GetId() }.ok()?;
    Some(pwstr_to_string(pw))
}

/// Capacités matérielles maximales d'un endpoint (sonde `IsFormatSupported`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceCapabilities {
    pub max_format: Option<AudioFormat>,
    pub supported_rates: Vec<u32>,
    pub supported_bits: Vec<u16>,
}

fn read_store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let pv = store.GetValue(key).ok()?;
        let pw = PropVariantToStringAlloc(&pv).ok()?;
        let s = pwstr_to_string(pw);
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    read_store_string(&store, &PKEY_Device_FriendlyName)
}

/// Lit le format matériel réel configuré dans Windows (`PKEY_AudioEngine_DeviceFormat`).
fn read_store_device_format(store: &IPropertyStore) -> Option<AudioFormat> {
    unsafe {
        let pv = store.GetValue(&PKEY_AudioEngine_DeviceFormat).ok()?;
        if pv.Anonymous.Anonymous.vt != VT_BLOB {
            return None;
        }
        let blob = &pv.Anonymous.Anonymous.Anonymous.blob;
        if blob.pBlobData.is_null() || (blob.cbSize as usize) < std::mem::size_of::<WAVEFORMATEX>()
        {
            return None;
        }
        parse_wave_format(blob.pBlobData as *const WAVEFORMATEX).ok()
    }
}

/// Vérifie qu'un point de lecture peut réellement ouvrir un flux partagé
/// (WASAPI `Initialize` sans `Start`). Détecte les puits présents dans Windows
/// mais inutilisables, par exemple un câble virtuel resté marqué « en cours
/// d'utilisation » (`AUDCLNT_E_DEVICE_IN_USE`) : y basculer la sortie par défaut
/// rendrait tout le son système muet.
pub fn render_endpoint_usable(device_id: &str) -> Result<(), String> {
    let _com = ComGuard::new();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur audio indisponible : {e}"))?;
    let device = open_device(&enumerator, device_id)?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("activation du périphérique impossible : {e}"))?;
    let mix = unsafe { client.GetMixFormat() }
        .map_err(|e| format!("format mixte indisponible : {e}"))?;
    let result = unsafe {
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 0, 0, &*mix, None)
    };
    unsafe { CoTaskMemFree(Some(mix as _)) };
    result.map_err(|e| {
        let code = e.code().0 as u32;
        if code == 0x8889_000A {
            "périphérique occupé (AUDCLNT_E_DEVICE_IN_USE) : redémarrez Windows pour libérer le pilote audio".into()
        } else {
            format!("flux partagé refusé (0x{code:08X})")
        }
    })
}

fn endpoint_mix_format(device: &IMMDevice) -> Option<AudioFormat> {
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
        let ptr = client.GetMixFormat().ok()?;
        let parsed = parse_wave_format(ptr).ok();
        CoTaskMemFree(Some(ptr as _));
        parsed
    }
}

/// Sonde en lecture seule les fréquences et profondeurs acceptées par le matériel.
fn probe_device_capabilities(
    device: &IMMDevice,
    fallback: Option<AudioFormat>,
) -> (Option<AudioFormat>, Vec<u32>, Vec<u16>) {
    let channels = fallback
        .map(|f| if f.channels == 1 { 1u16 } else { 2u16 })
        .unwrap_or(2);
    let mut rates: Vec<u32> = Vec::new();
    let mut bits: Vec<u16> = Vec::new();
    let mut best: Option<AudioFormat> = None;

    if let Ok(client) = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
        const RATES: [u32; 8] = [
            384_000, 352_800, 192_000, 176_400, 96_000, 88_200, 48_000, 44_100,
        ];
        // (valid_bits, container_bits, is_float)
        const DEPTHS: [(u16, u16, bool); 5] = [
            (32, 32, true),
            (32, 32, false),
            (24, 32, false),
            (24, 24, false),
            (16, 16, false),
        ];

        for &rate in &RATES {
            for &(vb, cb, is_float) in &DEPTHS {
                let ext = extensible_format(rate, channels, vb, cb, is_float);
                let mut ok = unsafe {
                    client.IsFormatSupported(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        &ext as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX,
                        None,
                    )
                }
                .0 == 0;
                if !ok && ((vb == 16 && cb == 16) || is_float || (vb == 32 && cb == 32)) {
                    let simple = pcm_simple(rate, channels, cb, is_float);
                    ok = unsafe {
                        client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &simple, None)
                    }
                    .0 == 0;
                }
                if ok {
                    if !rates.contains(&rate) {
                        rates.push(rate);
                    }
                    if !bits.contains(&vb) {
                        bits.push(vb);
                    }
                    let fmt = AudioFormat {
                        sample_rate: rate,
                        channels,
                        block_align: channels * (cb / 8),
                        format: if is_float {
                            SampleFormat::F32
                        } else if vb == 16 {
                            SampleFormat::I16
                        } else if vb == 24 {
                            SampleFormat::I24
                        } else {
                            SampleFormat::I32
                        },
                        bits: cb,
                        valid_bits: vb,
                    };
                    if best
                        .map(|b| fmt.quality_rank() > b.quality_rank())
                        .unwrap_or(true)
                    {
                        best = Some(fmt);
                    }
                }
            }
        }
    }

    if best.is_none() {
        best = fallback;
        if let Some(f) = fallback {
            rates.push(f.sample_rate);
            bits.push(f.valid_bits);
        }
    } else if let Some(f) = fallback {
        if f.quality_rank() > best.unwrap().quality_rank() {
            best = Some(f);
        }
        if !rates.contains(&f.sample_rate) {
            rates.push(f.sample_rate);
        }
        if !bits.contains(&f.valid_bits) {
            bits.push(f.valid_bits);
        }
    }

    rates.sort_unstable();
    rates.dedup();
    bits.sort_unstable();
    bits.dedup();
    (best, rates, bits)
}

/// Énumération rapide des endpoints actifs sans la sonde `IsFormatSupported`
/// (un seul `OpenPropertyStore` par périphérique, idéale au démarrage).
pub fn enumerate_devices_fast(flow: Flow) -> Result<Vec<DeviceInfo>, String> {
    let _com = ComGuard::new();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("énumérateur WASAPI indisponible : {e}"))?;

    let default_id = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(flow.data_flow(), eConsole)
            .ok()
            .and_then(|d| device_id(&d))
    };

    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(flow.data_flow(), DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("énumération des endpoints impossible : {e}"))?
    };
    let count = unsafe { collection.GetCount() }.map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let Ok(device) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Some(id) = device_id(&device) else {
            continue;
        };
        let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok();
        let name = store
            .as_ref()
            .and_then(|s| read_store_string(s, &PKEY_Device_FriendlyName))
            .unwrap_or_else(|| "Périphérique audio sans nom".into());
        let role_name = store
            .as_ref()
            .and_then(|s| read_store_string(s, &PKEY_Device_DeviceDesc));
        let adapter_name = store
            .as_ref()
            .and_then(|s| read_store_string(s, &PKEY_DeviceInterface_FriendlyName));
        let is_default = default_id.as_deref() == Some(id.as_str());
        let is_virtual = is_virtual_name(&name);
        let format = store
            .as_ref()
            .and_then(read_store_device_format)
            .or_else(|| endpoint_mix_format(&device));
        out.push(DeviceInfo {
            id,
            display_name: name.clone(),
            name,
            role_name,
            adapter_name,
            is_default,
            is_virtual,
            format,
            max_format: format,
            supported_rates: Vec::new(),
            supported_bits: Vec::new(),
        });
    }

    compute_display_names(&mut out);

    out.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
    });
    Ok(out)
}

/// Sonde les capacités matérielles maximales (`IsFormatSupported`) pour une
/// liste d'identifiants d'endpoints. À exécuter en arrière-plan après le démarrage.
pub fn probe_capabilities_by_id(
    targets: &[(String, Option<AudioFormat>)],
) -> HashMap<String, DeviceCapabilities> {
    let mut map = HashMap::with_capacity(targets.len());
    if targets.is_empty() {
        return map;
    }
    let _com = ComGuard::new();
    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        return map;
    };
    for (id, fallback) in targets {
        let Ok(device) = open_device(&enumerator, id) else {
            continue;
        };
        let (max_format, supported_rates, supported_bits) =
            probe_device_capabilities(&device, *fallback);
        map.insert(
            id.clone(),
            DeviceCapabilities {
                max_format,
                supported_rates,
                supported_bits,
            },
        );
    }
    map
}

/// Fusionne les capacités matérielles sondées dans une liste de `DeviceInfo`.
pub fn apply_capabilities(
    devices: &mut [DeviceInfo],
    caps: &HashMap<String, DeviceCapabilities>,
) {
    for dev in devices.iter_mut() {
        if let Some(c) = caps.get(&dev.id) {
            dev.max_format = c.max_format.or(dev.format);
            dev.supported_rates = c.supported_rates.clone();
            dev.supported_bits = c.supported_bits.clone();
        }
    }
}

/// Liste les endpoints actifs avec sonde complète des capacités matérielles,
/// point par défaut en tête.
pub fn enumerate_devices(flow: Flow) -> Result<Vec<DeviceInfo>, String> {
    let mut out = enumerate_devices_fast(flow)?;
    let targets: Vec<(String, Option<AudioFormat>)> =
        out.iter().map(|d| (d.id.clone(), d.format)).collect();
    let caps = probe_capabilities_by_id(&targets);
    apply_capabilities(&mut out, &caps);
    Ok(out)
}

pub fn virtual_output_names(render: &[DeviceInfo]) -> Vec<String> {
    render
        .iter()
        .filter(|d| d.is_virtual)
        .map(|d| d.name.clone())
        .collect()
}

pub fn open_device(enumerator: &IMMDeviceEnumerator, id: &str) -> Result<IMMDevice, String> {
    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
        .map_err(|e| format!("périphérique introuvable (débranché ?) : {e}"))
}

pub fn default_render_endpoint(enumerator: &IMMDeviceEnumerator) -> Option<(String, String)> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    let id = device_id(&device)?;
    let name = friendly_name(&device).unwrap_or_else(|| "Sortie par défaut".into());
    Some((id, name))
}

pub fn default_render_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    device_id(&device)
}

/// Retourne la fréquence d'échantillonnage native de la sortie par défaut Windows
/// (bornée à `[44_100, 192_000]`, repli `48_000`).
pub fn default_render_mix_rate(enumerator: &IMMDeviceEnumerator) -> u32 {
    let Ok(device) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }) else {
        return 48_000;
    };
    let fmt = unsafe { device.OpenPropertyStore(STGM_READ) }
        .ok()
        .and_then(|s| read_store_device_format(&s))
        .or_else(|| endpoint_mix_format(&device));
    fmt.map(|f| f.sample_rate)
        .filter(|&r| (44_100..=192_000).contains(&r))
        .unwrap_or(48_000)
}

pub fn endpoint_name(enumerator: &IMMDeviceEnumerator, id: &str) -> Option<String> {
    let device = open_device(enumerator, id).ok()?;
    friendly_name(&device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(name: &str, role: Option<&str>, adapter: Option<&str>) -> DeviceInfo {
        DeviceInfo {
            id: name.into(),
            name: name.into(),
            display_name: name.into(),
            role_name: role.map(str::to_string),
            adapter_name: adapter.map(str::to_string),
            is_default: false,
            is_virtual: false,
            format: None,
            max_format: None,
            supported_rates: Vec::new(),
            supported_bits: Vec::new(),
        }
    }

    #[test]
    fn resolves_real_device_names_without_collisions() {
        let mut devs = vec![
            mk(
                "Haut-parleurs (Sound Blaster GS5)",
                Some("Haut-parleurs"),
                Some("Sound Blaster GS5"),
            ),
            mk(
                "Haut-parleurs (High Definition Audio Device)",
                Some("Haut-parleurs"),
                Some("High Definition Audio Device"),
            ),
            mk(
                "Casque (High Definition Audio Device)",
                Some("Casque"),
                Some("High Definition Audio Device"),
            ),
            mk(
                "Odyssey G5 (NVIDIA High Definition Audio)",
                Some("Odyssey G5"),
                Some("NVIDIA High Definition Audio"),
            ),
            mk(
                "Patchd Desktop (Patchd Desktop)",
                Some("Patchd Desktop"),
                Some("Patchd Desktop"),
            ),
        ];
        compute_display_names(&mut devs);
        assert_eq!(devs[0].display_name, "Sound Blaster GS5");
        assert_eq!(devs[1].display_name, "High Definition Audio Device · Haut-parleurs");
        assert_eq!(devs[2].display_name, "High Definition Audio Device · Casque");
        assert_eq!(devs[3].display_name, "Odyssey G5");
        assert_eq!(devs[4].display_name, "Patchd Desktop");
    }

    #[test]
    fn apply_capabilities_merges_only_matching_ids() {
        let cur = AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            block_align: 8,
            format: SampleFormat::F32,
            bits: 32,
            valid_bits: 32,
        };
        let max = AudioFormat {
            sample_rate: 192_000,
            channels: 2,
            block_align: 8,
            format: SampleFormat::I24,
            bits: 32,
            valid_bits: 24,
        };
        let mut devs = vec![mk("dev-a", None, None), mk("dev-b", None, None)];
        devs[0].format = Some(cur);
        devs[0].max_format = Some(cur);
        devs[1].format = Some(cur);
        devs[1].max_format = Some(cur);

        let mut caps = HashMap::new();
        caps.insert(
            "dev-a".to_string(),
            DeviceCapabilities {
                max_format: Some(max),
                supported_rates: vec![48_000, 96_000, 192_000],
                supported_bits: vec![16, 24],
            },
        );
        apply_capabilities(&mut devs, &caps);
        assert_eq!(devs[0].max_format, Some(max));
        assert_eq!(devs[0].supported_rates, vec![48_000, 96_000, 192_000]);
        assert_eq!(devs[0].supported_bits, vec![16, 24]);
        assert_eq!(devs[1].max_format, Some(cur));
        assert!(devs[1].supported_rates.is_empty());
        assert!(devs[1].supported_bits.is_empty());
    }

    #[test]
    fn marks_managed_virtual_cables_accurately() {
        let mut devs = vec![
            mk("Haut-parleurs (Jeux)", Some("Haut-parleurs"), Some("Jeux")),
            mk("Haut-parleurs (Sound Blaster GS5)", Some("Haut-parleurs"), Some("Sound Blaster GS5")),
            mk("DFW Audio", Some("Haut-parleurs"), Some("DFW Audio")),
        ];
        compute_display_names(&mut devs);
        mark_managed_virtual_devices(&mut devs, &["Jeux".to_string(), "DFW Audio".to_string()]);
        assert!(devs[0].is_virtual);
        assert!(!devs[1].is_virtual);
        assert!(devs[2].is_virtual);
        assert!(device_matches_cable_name(&devs[0], "jeux"));
        assert!(!device_matches_cable_name(&devs[1], "jeux"));
    }
}
