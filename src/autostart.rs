//! Démarrage automatique avec Windows : valeur dans
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, sans droits administrateur.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ,
};

const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: PCWSTR = w!("DFWAudioRouter");

fn open_run_key(access: REG_SAM_FLAGS) -> Result<HKEY, String> {
    let mut key = HKEY(std::ptr::null_mut());
    let err = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, None, access, &mut key) };
    if err != ERROR_SUCCESS {
        return Err(format!(
            "clé de démarrage Windows inaccessible (code {})",
            err.0
        ));
    }
    Ok(key)
}

/// `true` si l'application est enregistrée pour démarrer avec Windows.
pub fn is_enabled() -> bool {
    let Ok(key) = open_run_key(KEY_QUERY_VALUE) else {
        return false;
    };
    let exists = unsafe { RegQueryValueExW(key, VALUE_NAME, None, None, None, None) }
        == ERROR_SUCCESS;
    unsafe {
        let _ = RegCloseKey(key);
    }
    exists
}

/// Enregistre l'exécutable courant pour un lancement à l'ouverture de session.
pub fn enable() -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("chemin de l'application inconnu : {e}"))?;
    let command = format!("\"{}\"", exe.display());
    let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    // REG_SZ attend des octets UTF-16 (terminateur nul compris).
    let bytes = unsafe {
        std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * size_of::<u16>())
    };
    let key = open_run_key(KEY_SET_VALUE)?;
    let err = unsafe { RegSetValueExW(key, VALUE_NAME, None, REG_SZ, Some(bytes)) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if err != ERROR_SUCCESS {
        return Err(format!(
            "écriture de la clé de démarrage impossible (code {})",
            err.0
        ));
    }
    Ok(())
}

/// Retire l'application du démarrage automatique.
pub fn disable() -> Result<(), String> {
    let key = open_run_key(KEY_SET_VALUE)?;
    let err = unsafe { RegDeleteValueW(key, VALUE_NAME) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if err == ERROR_SUCCESS || err == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!(
            "suppression de la clé de démarrage impossible (code {})",
            err.0
        ))
    }
}

pub fn set(enabled: bool) -> Result<(), String> {
    if enabled {
        enable()
    } else {
        disable()
    }
}
