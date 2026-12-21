//! Couche Windows / WASAPI.

pub mod capture;
pub mod devices;
pub mod format;
pub mod hotplug;
pub mod isolation;
pub mod output;
pub mod sessions;
pub mod system_volume;
pub mod volume;

use windows::core::HRESULT;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// Initialise COM en mode multithread pour le thread courant.
/// Le thread est désinitialisé au `drop` si l'initialisation a réussi.
pub struct ComGuard {
    uninit: bool,
}

impl ComGuard {
    pub fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            uninit: hr.0 >= 0,
        }
    }
}

impl Default for ComGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

pub fn hr_message(context: &str, hr: HRESULT) -> String {
    let e = windows::core::Error::from(hr);
    format!("{context} : {e}")
}
