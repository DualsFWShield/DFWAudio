//! Verrou d'instance unique via Mutex nommé Win32.
//! Si une instance tourne déjà, elle est réveillée et ramenée au premier plan.

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, RegisterWindowMessageW,
};

/// Nom identique à `AppMutex` dans `installer/dfw-audio.iss`.
pub const MUTEX_NAME: &str = "Local\\DFWAudioRouter_SingleInstance_v1";
pub const ACTIVATE_MSG_NAME: &str = "DFWAudioRouter_ActivateInstance_v1";
pub const TRAY_WINDOW_CLASS: windows::core::PCWSTR = w!("DFWAudioRouterTrayWindow");

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    /// Tente de prendre le verrou. Retourne `None` si une autre instance est déjà active
    /// (et lui envoie le message de réveil).
    pub fn acquire() -> Option<Self> {
        let wide: Vec<u16> = MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(None, false, windows::core::PCWSTR(wide.as_ptr())) }.ok()?;
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            notify_existing_instance();
            return None;
        }
        Some(Self { handle })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn activate_message_id() -> u32 {
    let wide: Vec<u16> = ACTIVATE_MSG_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe { RegisterWindowMessageW(windows::core::PCWSTR(wide.as_ptr())) }
}

pub fn notify_existing_instance() {
    let msg = activate_message_id();
    if msg == 0 {
        return;
    }
    if let Ok(hwnd) = unsafe { FindWindowW(TRAY_WINDOW_CLASS, None) } {
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        }
    }
}
