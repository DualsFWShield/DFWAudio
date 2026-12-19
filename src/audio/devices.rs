//! Énumération des endpoints audio Windows (sorties et entrées).

use super::format::{parse_wave_format, AudioFormat};
use super::ComGuard;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};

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
    pub name: String,
    pub is_default: bool,
    pub is_virtual: bool,
    pub format: Option<AudioFormat>,
}

impl DeviceInfo {
    pub fn format_label(&self) -> String {
        self.format
            .map(|f| f.label())
            .unwrap_or_else(|| "format inconnu".into())
    }

    /// Nom court sans le suffixe entre parenthèses (souvent le pilote).
    pub fn short_name(&self) -> String {
        let n = self.name.trim();
        if let Some(pos) = n.rfind(" (") {
            if n.ends_with(')') && pos > 0 {
                return n[..pos].trim().to_string();
            }
        }
        n.to_string()
    }

    pub fn detail_name(&self) -> Option<String> {
        let n = self.name.trim();
        let pos = n.rfind(" (")?;
        if n.ends_with(')') && pos > 0 {
            Some(n[pos + 2..n.len() - 1].trim().to_string())
        } else {
            None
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
    ]
    .iter()
    .any(|k| n.contains(k))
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

fn friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let pv = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let pw = PropVariantToStringAlloc(&pv).ok()?;
        let s = pwstr_to_string(pw);
        if s.trim().is_empty() {
            None
        } else {
            Some(s.trim().to_string())
        }
    }
}

fn endpoint_format(device: &IMMDevice) -> Option<AudioFormat> {
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
        let ptr = client.GetMixFormat().ok()?;
        let parsed = parse_wave_format(ptr).ok();
        CoTaskMemFree(Some(ptr as _));
        parsed
    }
}

/// Liste les endpoints actifs pour le flux demandé, point par défaut en tête.
pub fn enumerate_devices(flow: Flow) -> Result<Vec<DeviceInfo>, String> {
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
        let name = friendly_name(&device).unwrap_or_else(|| "Périphérique audio sans nom".into());
        let is_default = default_id.as_deref() == Some(id.as_str());
        let is_virtual = is_virtual_name(&name);
        let format = endpoint_format(&device);
        out.push(DeviceInfo {
            id,
            name,
            is_default,
            is_virtual,
            format,
        });
    }

    out.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(out)
}

/// Nombre de sorties virtuelles (câbles) détectées, pour le panneau d'aide.
pub fn virtual_output_names(render: &[DeviceInfo]) -> Vec<String> {
    render
        .iter()
        .filter(|d| d.is_virtual)
        .map(|d| d.name.clone())
        .collect()
}

/// Ouvre un endpoint par son identifiant. Le thread appelant doit avoir COM initialisé.
pub fn open_device(enumerator: &IMMDeviceEnumerator, id: &str) -> Result<IMMDevice, String> {
    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
        .map_err(|e| format!("périphérique introuvable (débranché ?) : {e}"))
}

/// Identifiant et nom de la sortie de lecture par défaut de Windows.
pub fn default_render_endpoint(enumerator: &IMMDeviceEnumerator) -> Option<(String, String)> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    let id = device_id(&device)?;
    let name = friendly_name(&device).unwrap_or_else(|| "Sortie par défaut".into());
    Some((id, name))
}

/// Identifiant de la sortie par défaut (pour suivre un changement de périphérique).
pub fn default_render_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    device_id(&device)
}

/// Nom convivial d'un endpoint, ou `None` s'il n'existe plus.
pub fn endpoint_name(enumerator: &IMMDeviceEnumerator, id: &str) -> Option<String> {
    let device = open_device(enumerator, id).ok()?;
    friendly_name(&device)
}
