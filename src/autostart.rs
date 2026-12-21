//! Démarrage automatique avec Windows : valeur dans
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, sans droits administrateur.
//! Vérifie que le chemin enregistré correspond à l'exécutable courant et
//! supporte `--minimized`.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
};

const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: PCWSTR = w!("DFWAudioRouter");
const SERIALIZE_SUBKEY: PCWSTR =
    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Serialize");
const STARTUP_DELAY_VALUE: PCWSTR = w!("StartupDelayInMSec");
const WAIT_IDLE_VALUE: PCWSTR = w!("WaitForIdleState");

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

fn read_raw_value() -> Option<String> {
    let key = open_run_key(KEY_QUERY_VALUE).ok()?;
    let mut kind = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    let err = unsafe { RegQueryValueExW(key, VALUE_NAME, None, Some(&mut kind), None, Some(&mut size)) };
    if err != ERROR_SUCCESS || size == 0 {
        unsafe {
            let _ = RegCloseKey(key);
        }
        return None;
    }
    let mut buf = vec![0u16; (size as usize + 1) / 2];
    let mut size2 = (buf.len() * 2) as u32;
    let err2 = unsafe {
        RegQueryValueExW(
            key,
            VALUE_NAME,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size2),
        )
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if err2 != ERROR_SUCCESS || kind != REG_SZ {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn expected_exe_lower() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.display().to_string().to_lowercase())
}

/// `true` si la clé existe ET pointe vers l'exécutable courant.
pub fn is_enabled() -> bool {
    let Some(val) = read_raw_value() else {
        return false;
    };
    let Some(exe) = expected_exe_lower() else {
        return true;
    };
    val.to_lowercase().contains(&exe)
}

/// Si une entrée `DFWAudioRouter` existe déjà (ex. après installation ou
/// déplacement), la synchronise vers l'exécutable courant et le flag `--minimized`.
pub fn sync_if_enabled(start_minimized: bool) {
    if read_raw_value().is_some() {
        let _ = enable(start_minimized);
    }
}

pub fn enable(start_minimized: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("chemin de l'application inconnu : {e}"))?;
    let command = if start_minimized {
        format!("\"{}\" --minimized", exe.display())
    } else {
        format!("\"{}\"", exe.display())
    };
    let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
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

pub fn set(enabled: bool, start_minimized: bool) -> Result<(), String> {
    if enabled {
        enable(start_minimized)
    } else {
        disable()
    }
}

fn parse_dword_le(bytes: &[u8]) -> Option<u32> {
    let arr: [u8; 4] = bytes.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

/// `true` si le délai artificiel de démarrage Explorer (~10 s pour `HKCU\...\Run`)
/// est désactivé pour l'utilisateur courant (`StartupDelayInMSec == 0`).
pub fn is_fast_boot_enabled() -> bool {
    let mut key = HKEY(std::ptr::null_mut());
    let err =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, SERIALIZE_SUBKEY, None, KEY_QUERY_VALUE, &mut key) };
    if err != ERROR_SUCCESS {
        return false;
    }
    let mut kind = REG_VALUE_TYPE(0);
    let mut buf = [0u8; 4];
    let mut size = buf.len() as u32;
    let err2 = unsafe {
        RegQueryValueExW(
            key,
            STARTUP_DELAY_VALUE,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    err2 == ERROR_SUCCESS && kind == REG_DWORD && parse_dword_le(&buf[..size as usize]) == Some(0)
}

/// Active ou désactive la suppression du délai Windows Explorer au démarrage
/// (sans droits administrateur ; s'applique aux entrées `HKCU\...\Run` de cet utilisateur).
pub fn set_fast_boot(enabled: bool) -> Result<(), String> {
    if enabled {
        let mut key = HKEY(std::ptr::null_mut());
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                SERIALIZE_SUBKEY,
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut key,
                None,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(format!(
                "accès à Explorer\\Serialize impossible (code {})",
                err.0
            ));
        }
        let zero = 0u32.to_le_bytes();
        let e1 = unsafe { RegSetValueExW(key, STARTUP_DELAY_VALUE, None, REG_DWORD, Some(&zero)) };
        let e2 = unsafe { RegSetValueExW(key, WAIT_IDLE_VALUE, None, REG_DWORD, Some(&zero)) };
        unsafe {
            let _ = RegCloseKey(key);
        }
        if e1 != ERROR_SUCCESS {
            return Err(format!(
                "écriture de StartupDelayInMSec impossible (code {})",
                e1.0
            ));
        }
        if e2 != ERROR_SUCCESS {
            return Err(format!(
                "écriture de WaitForIdleState impossible (code {})",
                e2.0
            ));
        }
        Ok(())
    } else {
        let mut key = HKEY(std::ptr::null_mut());
        let err =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, SERIALIZE_SUBKEY, None, KEY_SET_VALUE, &mut key) };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if err != ERROR_SUCCESS {
            return Err(format!(
                "accès à Explorer\\Serialize impossible (code {})",
                err.0
            ));
        }
        let e1 = unsafe { RegDeleteValueW(key, STARTUP_DELAY_VALUE) };
        let e2 = unsafe { RegDeleteValueW(key, WAIT_IDLE_VALUE) };
        unsafe {
            let _ = RegCloseKey(key);
        }
        for e in [e1, e2] {
            if e != ERROR_SUCCESS && e != ERROR_FILE_NOT_FOUND {
                return Err(format!(
                    "suppression de la clé Explorer\\Serialize impossible (code {})",
                    e.0
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_little_endian_dword_safely() {
        assert_eq!(parse_dword_le(&0u32.to_le_bytes()), Some(0));
        assert_eq!(parse_dword_le(&10_000u32.to_le_bytes()), Some(10_000));
        assert_eq!(parse_dword_le(&[0, 0]), None);
        assert_eq!(parse_dword_le(&[0, 0, 0, 0, 0]), None);
    }
}
