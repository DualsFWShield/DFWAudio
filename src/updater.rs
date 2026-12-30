//! Vérification, téléchargement et installation in-app des mises à jour depuis
//! GitHub Releases via WinHTTP (zéro dépendance TLS/HTTP externe).
//! - Vérifie que chaque redirection reste en HTTPS sur GitHub / GitHub CDN.
//! - Choisit automatiquement l'installeur Inno Setup (`*Setup*.exe`) ou le
//!   binaire portable (`dfw-audio.exe`) selon le mode d'installation détecté.
//! - Applique la mise à jour après fermeture propre du moteur audio puis relance l'app.

use serde::Deserialize;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::{w, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, URL_COMPONENTS, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const API_LATEST_URL: &str = "https://api.github.com/repos/DualsFWShield/DFWAudio/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/DualsFWShield/DFWAudio/releases/latest";
const MAX_REDIRECTS: usize = 10;
const MAX_JSON_BYTES: usize = 512 * 1024;
const MIN_EXE_BYTES: u64 = 512 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UPDATE_TEMP_DIR: &str = "DFWAudioRouter-Update";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    Installer,
    Portable,
}

impl InstallKind {
    pub fn detect() -> Self {
        let is_installed = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|dir| dir.join("unins000.exe").is_file()))
            .unwrap_or(false);
        if is_installed {
            InstallKind::Installer
        } else {
            InstallKind::Portable
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            InstallKind::Installer => "Installé",
            InstallKind::Portable => "Portable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
    pub is_installer: bool,
}

#[derive(Clone, Debug)]
pub struct ReleaseUpdate {
    pub tag: String,
    pub title: String,
    pub html_url: String,
    pub notes: String,
    pub asset: Option<UpdateAsset>,
    pub install_kind: InstallKind,
}

#[derive(Clone, Debug)]
pub enum UpdateStatus {
    UpToDate { current: String },
    Available(ReleaseUpdate),
}

#[derive(Clone, Debug)]
pub enum DownloadEvent {
    Progress { downloaded: u64, total: u64 },
    Ready(PathBuf),
    Cancelled,
    Error(String),
}

#[derive(Deserialize)]
struct ReleaseInfo {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedVersion {
    major: u32,
    minor: u32,
    patch: u32,
    /// `Some(n)` pour un build CI `vX.Y.Z-build.n`, `None` pour un tag stable `vX.Y.Z`.
    build: Option<u32>,
}

fn parse_version(tag: &str) -> Option<ParsedVersion> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match clean.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (clean, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    let build = pre.and_then(|p| {
        p.strip_prefix("build.")
            .or_else(|| p.strip_prefix("build"))
            .and_then(|n| n.split('.').next())
            .and_then(|n| n.parse().ok())
    });
    Some(ParsedVersion {
        major,
        minor,
        patch,
        build,
    })
}

pub fn current_build_number() -> Option<u32> {
    option_env!("DFW_BUILD_NUMBER")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
}

pub fn current_version_display() -> String {
    let ver = env!("CARGO_PKG_VERSION");
    match current_build_number() {
        Some(n) => format!("v{ver} (build {n})"),
        None => format!("v{ver}"),
    }
}

fn is_newer_with_build(latest_tag: &str, current: &str, current_build: Option<u32>) -> bool {
    let (Some(latest), Some(cur)) = (parse_version(latest_tag), parse_version(current)) else {
        return false;
    };
    let latest_core = (latest.major, latest.minor, latest.patch);
    let cur_core = (cur.major, cur.minor, cur.patch);
    if latest_core != cur_core {
        return latest_core > cur_core;
    }
    match (latest.build, current_build) {
        // Build CI vs build CI du même semver.
        (Some(lb), Some(cb)) => lb > cb,
        // Tag stable publié après un build CI du même semver.
        (None, Some(_)) => true,
        // Build local/stable sans numéro de build : ne pas proposer un `-build.n` du même semver.
        (Some(_), None) => false,
        (None, None) => false,
    }
}

fn is_newer(latest_tag: &str, current: &str) -> bool {
    is_newer_with_build(latest_tag, current, current_build_number())
}

pub fn is_allowed_github_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == "api.github.com" || h == "github.com" || h.ends_with(".githubusercontent.com")
}

fn choose_asset_from(assets: &[UpdateAsset], install_kind: InstallKind) -> Option<UpdateAsset> {
    let installer = assets
        .iter()
        .find(|a| a.is_installer && is_allowed_url(&a.download_url))
        .cloned();
    let portable = assets
        .iter()
        .find(|a| {
            !a.is_installer
                && a.name.eq_ignore_ascii_case("dfw-audio.exe")
                && is_allowed_url(&a.download_url)
        })
        .cloned();
    match install_kind {
        InstallKind::Installer => installer.or(portable),
        InstallKind::Portable => portable.or(installer),
    }
}

fn is_allowed_url(url: &str) -> bool {
    let Ok(parsed) = crack_url(url) else {
        return false;
    };
    parsed.https && is_allowed_github_host(&parsed.host)
}

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn crack_url(url: &str) -> Result<ParsedUrl, String> {
    let wide = wide_nul(url);
    let mut host = vec![0u16; 1024];
    let mut path = vec![0u16; 8192];
    let mut extra = vec![0u16; 8192];
    unsafe {
        let mut parts: URL_COMPONENTS = std::mem::zeroed();
        parts.dwStructSize = std::mem::size_of::<URL_COMPONENTS>() as u32;
        parts.lpszHostName = windows::core::PWSTR(host.as_mut_ptr());
        parts.dwHostNameLength = host.len() as u32;
        parts.lpszUrlPath = windows::core::PWSTR(path.as_mut_ptr());
        parts.dwUrlPathLength = path.len() as u32;
        parts.lpszExtraInfo = windows::core::PWSTR(extra.as_mut_ptr());
        parts.dwExtraInfoLength = extra.len() as u32;
        WinHttpCrackUrl(&wide[..wide.len() - 1], 0, &mut parts)
            .map_err(|e| format!("URL invalide : {e}"))?;
        let host_s = String::from_utf16_lossy(&host[..parts.dwHostNameLength as usize]);
        let path_s = String::from_utf16_lossy(&path[..parts.dwUrlPathLength as usize])
            + &String::from_utf16_lossy(&extra[..parts.dwExtraInfoLength as usize]);
        Ok(ParsedUrl {
            https: parts.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS,
            host: host_s,
            port: parts.nPort,
            path: if path_s.is_empty() {
                "/".to_string()
            } else {
                path_s
            },
        })
    }
}

fn resolve_location(base: &str, location: &str) -> String {
    if location.contains("://") {
        return location.to_string();
    }
    let scheme_end = base.find("://").map_or(0, |i| i + 3);
    let authority_end = base[scheme_end..]
        .find('/')
        .map_or(base.len(), |i| scheme_end + i);
    if location.starts_with("//") {
        return format!("{}{}", &base[..scheme_end - 2], location);
    }
    if location.starts_with('/') {
        return format!("{}{}", &base[..authority_end], location);
    }
    let dir_end = base
        .rfind('/')
        .filter(|&i| i >= authority_end)
        .map_or(authority_end, |i| i + 1);
    format!("{}{}", &base[..dir_end], location)
}

fn query_status_code(request: *mut c_void) -> Result<u32, String> {
    let mut code = 0u32;
    let mut len = std::mem::size_of::<u32>() as u32;
    let mut index = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut code as *mut u32).cast()),
            &mut len,
            &mut index,
        )
        .map_err(|e| format!("lecture du statut HTTP impossible : {e}"))?;
    }
    Ok(code)
}

fn query_content_length(request: *mut c_void) -> Option<u64> {
    let mut buf = [0u16; 64];
    let mut len = (buf.len() * 2) as u32;
    let mut index = 0u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast()),
            &mut len,
            &mut index,
        )
    };
    if ok.is_err() {
        return None;
    }
    let chars = (len as usize) / 2;
    let s = String::from_utf16_lossy(&buf[..chars.min(buf.len())]);
    s.trim().trim_end_matches('\0').parse::<u64>().ok()
}

fn query_location_header(request: *mut c_void) -> Option<String> {
    let mut buf = vec![0u16; 4096];
    let mut len = (buf.len() * 2) as u32;
    let mut index = 0u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast()),
            &mut len,
            &mut index,
        )
    };
    if ok.is_err() {
        return None;
    }
    let chars = (len as usize) / 2;
    let s = String::from_utf16_lossy(&buf[..chars.min(buf.len())]);
    let trimmed = s.trim().trim_end_matches('\0').to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

struct OpenResponse {
    status: u32,
    content_length: Option<u64>,
    request: HttpHandle,
    _connect: HttpHandle,
    _session: HttpHandle,
}

fn get_once(url: &str, accept: Option<&str>) -> Result<(OpenResponse, Option<String>), String> {
    let parsed = crack_url(url)?;
    if !parsed.https {
        return Err("refus de connexion non chiffrée (HTTPS requis)".into());
    }
    if !is_allowed_github_host(&parsed.host) {
        return Err(format!("hôte non autorisé pour la mise à jour : {}", parsed.host));
    }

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

    let host_w = wide_nul(&parsed.host);
    let connect =
        HttpHandle(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), parsed.port, 0) });
    if connect.0.is_null() {
        return Err(format!("connexion à {} impossible", parsed.host));
    }

    let path_w = wide_nul(&parsed.path);
    let request = HttpHandle(unsafe {
        WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if request.0.is_null() {
        return Err("création de la requête HTTP impossible".into());
    }

    // Désactive les redirections automatiques pour valider chaque hôte cible.
    let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
    unsafe {
        let _ = WinHttpSetOption(Some(request.0), WINHTTP_OPTION_REDIRECT_POLICY, Some(&policy));
    }

    let headers_opt = accept.map(|a| {
        let h = format!("Accept: {a}\r\n");
        h.encode_utf16().collect::<Vec<u16>>()
    });

    unsafe {
        WinHttpSendRequest(
            request.0,
            headers_opt.as_deref(),
            None,
            0,
            0,
            0,
        )
        .map_err(|e| format!("envoi HTTP échoué : {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("réponse HTTP absente : {e}"))?;
    }

    let status = query_status_code(request.0)?;
    let location = if matches!(status, 301 | 302 | 303 | 307 | 308) {
        query_location_header(request.0)
    } else {
        None
    };
    let content_length = query_content_length(request.0);
    Ok((
        OpenResponse {
            status,
            content_length,
            request,
            _connect: connect,
            _session: session,
        },
        location,
    ))
}

fn get_following_github_redirects(
    initial_url: &str,
    accept: Option<&str>,
) -> Result<OpenResponse, String> {
    let mut url = initial_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let (resp, loc) = get_once(&url, accept)?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let next = loc.ok_or_else(|| "redirection HTTP sans en-tête Location".to_string())?;
            url = resolve_location(&url, &next);
            continue;
        }
        return Ok(resp);
    }
    Err("trop de redirections HTTP".into())
}

fn check_http_status(status: u32) -> Result<(), String> {
    match status {
        200..=299 => Ok(()),
        403 => Err("limite d'appels GitHub atteinte (HTTP 403) — réessayez dans quelques minutes.".into()),
        404 => Err("aucune release publiée sur GitHub pour l'instant (HTTP 404).".into()),
        code => Err(format!("réponse GitHub inattendue (HTTP {code}).")),
    }
}

pub fn check_latest_release() -> Result<UpdateStatus, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let resp = get_following_github_redirects(API_LATEST_URL, Some("application/vnd.github+json"))?;
    check_http_status(resp.status)?;

    let mut body = Vec::new();
    loop {
        let mut avail = 0u32;
        if unsafe { WinHttpQueryDataAvailable(resp.request.0, &mut avail) }.is_err() || avail == 0 {
            break;
        }
        let mut chunk = vec![0u8; avail as usize];
        let mut read = 0u32;
        if unsafe {
            WinHttpReadData(
                resp.request.0,
                chunk.as_mut_ptr().cast(),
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
        if body.len() > MAX_JSON_BYTES {
            return Err("réponse GitHub anormalement volumineuse".into());
        }
    }

    let info: ReleaseInfo = serde_json::from_slice(&body)
        .map_err(|e| format!("réponse GitHub illisible : {e}"))?;
    if !is_newer(&info.tag_name, &current) {
        return Ok(UpdateStatus::UpToDate {
            current: current_version_display(),
        });
    }

    let install_kind = InstallKind::detect();
    let mapped_assets: Vec<UpdateAsset> = info
        .assets
        .into_iter()
        .filter(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        .map(|a| {
            let is_installer = a.name.to_ascii_lowercase().contains("setup");
            UpdateAsset {
                name: a.name,
                download_url: a.browser_download_url,
                size: a.size,
                is_installer,
            }
        })
        .collect();
    let asset = choose_asset_from(&mapped_assets, install_kind);
    let title = info
        .name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| info.tag_name.clone());
    let notes = info.body.unwrap_or_default().trim().to_string();

    Ok(UpdateStatus::Available(ReleaseUpdate {
        tag: info.tag_name,
        title,
        html_url: info.html_url,
        notes,
        asset,
        install_kind,
    }))
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if cleaned.is_empty() {
        "dfw-audio-update.exe".to_string()
    } else {
        cleaned
    }
}

pub fn download_update(
    asset: &UpdateAsset,
    cancel: &Arc<AtomicBool>,
    on_progress: impl Fn(u64, u64),
) -> Result<DownloadEvent, String> {
    if !is_allowed_url(&asset.download_url) {
        return Err("URL de téléchargement refusée (HTTPS GitHub requis).".into());
    }
    let dir = std::env::temp_dir().join(UPDATE_TEMP_DIR);
    fs::create_dir_all(&dir).map_err(|e| format!("dossier temporaire inaccessible : {e}"))?;
    let file_name = sanitize_filename(&asset.name);
    let final_path = dir.join(&file_name);
    let part_path = dir.join(format!("{file_name}.part"));
    let _ = fs::remove_file(&part_path);

    let resp = get_following_github_redirects(&asset.download_url, Some("application/octet-stream"))?;
    check_http_status(resp.status)?;
    let total = resp.content_length.unwrap_or(asset.size);

    let mut file =
        File::create(&part_path).map_err(|e| format!("création du fichier temporaire impossible : {e}"))?;
    let mut downloaded = 0u64;
    let mut last_reported = 0u64;
    let mut buf = vec![0u8; 64 * 1024];

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Ok(DownloadEvent::Cancelled);
        }
        let mut read = 0u32;
        unsafe {
            WinHttpReadData(
                resp.request.0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read,
            )
        }
        .map_err(|e| {
            let _ = fs::remove_file(&part_path);
            format!("téléchargement interrompu : {e}")
        })?;
        if read == 0 {
            break;
        }
        file.write_all(&buf[..read as usize]).map_err(|e| {
            let _ = fs::remove_file(&part_path);
            format!("écriture disque échouée : {e}")
        })?;
        downloaded += read as u64;
        if downloaded - last_reported >= 64 * 1024 || (total > 0 && downloaded >= total) {
            last_reported = downloaded;
            on_progress(downloaded, total.max(downloaded));
        }
    }
    file.flush().map_err(|e| format!("flush disque échoué : {e}"))?;
    drop(file);

    if downloaded < MIN_EXE_BYTES {
        let _ = fs::remove_file(&part_path);
        return Err(format!(
            "fichier téléchargé incomplet ({downloaded} octets)."
        ));
    }
    let mut magic = [0u8; 2];
    let ok_mz = File::open(&part_path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"MZ";
    if !ok_mz {
        let _ = fs::remove_file(&part_path);
        return Err("le fichier téléchargé n'est pas un exécutable Windows valide.".into());
    }

    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path)
        .map_err(|e| format!("finalisation du téléchargement impossible : {e}"))?;
    on_progress(downloaded, downloaded.max(total));
    Ok(DownloadEvent::Ready(final_path))
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn build_update_script(pid: u32, downloaded: &Path, current_exe: &Path, is_installer: bool) -> String {
    let dl = ps_quote(&downloaded.to_string_lossy());
    let exe = ps_quote(&current_exe.to_string_lossy());
    if is_installer {
        format!(
            "$ErrorActionPreference = 'Stop'\r\n\
             $parentPid = {pid}\r\n\
             $installer = {dl}\r\n\
             $targetExe = {exe}\r\n\
             $proc = Get-Process -Id $parentPid -ErrorAction SilentlyContinue\r\n\
             if ($proc) {{ try {{ Wait-Process -Id $parentPid -Timeout 25 -ErrorAction SilentlyContinue }} catch {{}} }}\r\n\
             Start-Sleep -Milliseconds 350\r\n\
             $p = Start-Process -FilePath $installer -ArgumentList '/SP-','/SILENT','/SUPPRESSMSGBOXES','/NORESTART','/CLOSEAPPLICATIONS' -Wait -PassThru\r\n\
             Remove-Item -LiteralPath $installer -Force -ErrorAction SilentlyContinue\r\n\
             if ($p.ExitCode -eq 0 -and (Test-Path -LiteralPath $targetExe)) {{\r\n\
               Start-Process -FilePath $targetExe\r\n\
             }}\r\n"
        )
    } else {
        format!(
            "$ErrorActionPreference = 'Stop'\r\n\
             $parentPid = {pid}\r\n\
             $sourceExe = {dl}\r\n\
             $targetExe = {exe}\r\n\
             $proc = Get-Process -Id $parentPid -ErrorAction SilentlyContinue\r\n\
             if ($proc) {{ try {{ Wait-Process -Id $parentPid -Timeout 25 -ErrorAction SilentlyContinue }} catch {{}} }}\r\n\
             $moved = $false\r\n\
             for ($i = 0; $i -lt 40; $i++) {{\r\n\
               try {{\r\n\
                 Move-Item -LiteralPath $sourceExe -Destination $targetExe -Force\r\n\
                 $moved = $true\r\n\
                 break\r\n\
               }} catch {{\r\n\
                 Start-Sleep -Milliseconds 250\r\n\
               }}\r\n\
             }}\r\n\
             if ($moved -and (Test-Path -LiteralPath $targetExe)) {{\r\n\
               Start-Process -FilePath $targetExe\r\n\
             }}\r\n"
        )
    }
}

pub fn launch_update_and_prepare_restart(downloaded: &Path, is_installer: bool) -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("impossible de localiser l'exécutable courant : {e}"))?;

    if !is_installer {
        // Vérifie que le dossier portable est accessible en écriture avant de fermer l'app.
        let dir = current_exe
            .parent()
            .ok_or_else(|| "dossier d'exécution introuvable".to_string())?;
        let probe = dir.join(".dfw-write-test");
        fs::write(&probe, b"ok").map_err(|e| {
            format!(
                "dossier non inscriptible pour la mise à jour portable ({}) : {e}",
                dir.display()
            )
        })?;
        let _ = fs::remove_file(&probe);
    }

    let script_dir = downloaded
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::temp_dir().join(UPDATE_TEMP_DIR));
    fs::create_dir_all(&script_dir)
        .map_err(|e| format!("création du dossier script impossible : {e}"))?;
    let script_path = script_dir.join("apply-update.ps1");
    let script = build_update_script(std::process::id(), downloaded, &current_exe, is_installer);
    // BOM UTF-8 pour Windows PowerShell 5.1 (chemins avec accents).
    let mut bytes = vec![0xEFu8, 0xBBu8, 0xBFu8];
    bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, bytes)
        .map_err(|e| format!("écriture du script de mise à jour impossible : {e}"))?;

    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("lancement de la mise à jour impossible : {e}"))?;
    Ok(())
}

pub fn open_url(url: &str) {
    let wide = wide_nul(url);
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
    fn semver_and_build_comparison_works() {
        assert!(is_newer_with_build("v0.3.0", "0.2.0", None));
        assert!(is_newer_with_build("v0.2.1", "0.2.0", None));
        assert!(!is_newer_with_build("v0.2.0", "0.2.0", None));
        assert!(!is_newer_with_build("v0.2.0-build.12", "0.2.0", None));
        assert!(!is_newer_with_build("v0.1.9", "0.2.0", None));

        // Builds CI du même semver
        assert!(is_newer_with_build("v0.2.0-build.15", "0.2.0", Some(12)));
        assert!(!is_newer_with_build("v0.2.0-build.12", "0.2.0", Some(12)));
        assert!(!is_newer_with_build("v0.2.0-build.10", "0.2.0", Some(12)));
        // Tag stable publié après un build CI
        assert!(is_newer_with_build("v0.2.0", "0.2.0", Some(12)));
    }

    #[test]
    fn allows_only_github_https_hosts() {
        assert!(is_allowed_github_host("api.github.com"));
        assert!(is_allowed_github_host("github.com"));
        assert!(is_allowed_github_host("objects.githubusercontent.com"));
        assert!(is_allowed_github_host("release-assets.githubusercontent.com"));
        assert!(!is_allowed_github_host("evilgithub.com"));
        assert!(!is_allowed_github_host("github.com.evil.test"));
        assert!(!is_allowed_github_host("example.com"));
        assert!(!is_allowed_url("http://github.com/DualsFWShield/DFWAudio"));
        assert!(is_allowed_url(
            "https://github.com/DualsFWShield/DFWAudio/releases/download/v0.3.0/DFW-Audio-Router-Setup-0.3.0.exe"
        ));
    }

    #[test]
    fn chooses_matching_asset_for_install_kind() {
        let setup = UpdateAsset {
            name: "DFW-Audio-Router-Setup-0.3.0.exe".into(),
            download_url: "https://github.com/DualsFWShield/DFWAudio/releases/download/v0.3.0/DFW-Audio-Router-Setup-0.3.0.exe".into(),
            size: 5_000_000,
            is_installer: true,
        };
        let portable = UpdateAsset {
            name: "dfw-audio.exe".into(),
            download_url: "https://github.com/DualsFWShield/DFWAudio/releases/download/v0.3.0/dfw-audio.exe".into(),
            size: 3_000_000,
            is_installer: false,
        };
        let assets = vec![portable.clone(), setup.clone()];
        assert_eq!(choose_asset_from(&assets, InstallKind::Installer), Some(setup));
        assert_eq!(choose_asset_from(&assets, InstallKind::Portable), Some(portable));
    }

    #[test]
    fn powershell_script_escapes_quotes_and_spaces() {
        let s = build_update_script(
            4242,
            Path::new(r"C:\Temp\D'FW\Setup 0.3.0.exe"),
            Path::new(r"C:\Program Files\DFW Audio\dfw-audio.exe"),
            true,
        );
        assert!(s.contains("'C:\\Temp\\D''FW\\Setup 0.3.0.exe'"));
        assert!(s.contains("'C:\\Program Files\\DFW Audio\\dfw-audio.exe'"));
        assert!(s.contains("Wait-Process -Id $parentPid"));
        assert!(s.contains("/CLOSEAPPLICATIONS"));
    }
}
