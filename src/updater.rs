//! Vérification optionnelle des mises à jour via WinHTTP (GitHub Releases)
//! sans dépendance TLS/HTTP lourde.

use serde::Deserialize;
use std::ffi::c_void;
use windows::core::{w, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_FLAG_SECURE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const REPO_HOST: PCWSTR = w!("api.github.com");
const REPO_PATH: PCWSTR = w!("/repos/DualsFWShield/DFWAudio/releases/latest");
pub const RELEASES_PAGE: &str = "https://github.com/DualsFWShield/DFWAudio/releases/latest";

#[derive(Clone, Debug)]
pub enum UpdateStatus {
    UpToDate { current: String },
    Available { latest: String, url: String },
}

#[derive(Deserialize)]
struct ReleaseInfo {
    tag_name: String,
    html_url: String,
}

struct HttpHandle(*mut c_void);
impl Drop for HttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn parse_semver(tag: &str) -> Option<(u32, u32, u32)> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let main = clean.split('-').next()?;
    let mut parts = main.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn is_newer(latest_tag: &str, current: &str) -> bool {
    match (parse_semver(latest_tag), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

pub fn check_latest_release() -> Result<UpdateStatus, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let session = HttpHandle(unsafe {
        WinHttpOpen(
            w!("DFWAudioRouter/0.2"),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("initialisation WinHTTP impossible".into());
    }
    let connect = HttpHandle(unsafe { WinHttpConnect(session.0, REPO_HOST, 443, 0) });
    if connect.0.is_null() {
        return Err("connexion à api.github.com impossible".into());
    }
    let request = HttpHandle(unsafe {
        WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            REPO_PATH,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if request.0.is_null() {
        return Err("création de la requête HTTP impossible".into());
    }
    let headers = w!("Accept: application/vnd.github+json\r\n");
    let headers_slice: Vec<u16> = unsafe {
        let mut len = 0;
        while *headers.0.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(headers.0, len).to_vec()
    };
    unsafe {
        WinHttpSendRequest(request.0, Some(&headers_slice), None, 0, 0, 0)
            .map_err(|e| format!("envoi HTTP échoué : {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("réponse HTTP absente : {e}"))?;
    }

    let mut body = Vec::new();
    loop {
        let mut avail = 0u32;
        if unsafe { WinHttpQueryDataAvailable(request.0, &mut avail) }.is_err() || avail == 0 {
            break;
        }
        let mut chunk = vec![0u8; avail as usize];
        let mut read = 0u32;
        if unsafe {
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr() as *mut c_void,
                avail,
                &mut read,
            )
        }
        .is_err()
            || read == 0
        {
            break;
        }
        body.extend_from_slice(&chunk[..read as usize]);
        if body.len() > 256 * 1024 {
            break;
        }
    }

    let info: ReleaseInfo = serde_json::from_slice(&body)
        .map_err(|e| format!("réponse GitHub illisible : {e}"))?;
    if is_newer(&info.tag_name, &current) {
        Ok(UpdateStatus::Available {
            latest: info.tag_name,
            url: info.html_url,
        })
    } else {
        Ok(UpdateStatus::UpToDate { current })
    }
}

pub fn open_url(url: &str) {
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer("v0.3.0", "0.2.0"));
        assert!(is_newer("v0.2.1", "0.2.0"));
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("v0.2.0-build.12", "0.2.0"));
        assert!(!is_newer("v0.1.9", "0.2.0"));
    }
}
