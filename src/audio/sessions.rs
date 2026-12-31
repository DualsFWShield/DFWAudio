//! Découverte des applications ayant des sessions audio actives sur Windows
//! via `IAudioSessionManager2` + remontée d'arbre de processus (ToolHelp) pour
//! obtenir le PID racine des applications multi-processus (Chrome, Discord, Spotify…).

use super::ComGuard;
use std::collections::{HashMap, HashSet};
use windows::core::Interface;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2,
    IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

#[derive(Clone, Debug, PartialEq)]
pub struct AudioAppInfo {
    /// Nom d'exécutable normalisé en minuscules (ex. `"discord.exe"`).
    pub exe_name: String,
    /// Nom lisible pour l'interface (ex. `"Discord"`).
    pub display_name: String,
    /// PID(s) racine(s) de l'application pour `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
    pub root_pids: Vec<u32>,
    /// Au moins une session est actuellement en train de lire du son.
    pub active: bool,
    /// Niveau de crête mesuré (0..1) si disponible.
    pub peak: f32,
}

#[derive(Clone, Debug)]
struct ProcEntry {
    parent_pid: u32,
    exe_lower: String,
}

fn process_table() -> HashMap<u32, ProcEntry> {
    let mut map = HashMap::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return map;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase();
            map.insert(
                entry.th32ProcessID,
                ProcEntry {
                    parent_pid: entry.th32ParentProcessID,
                    exe_lower: name,
                },
            );
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    map
}

/// Remonte la chaîne des parents tant que le parent porte le même nom d'exécutable
/// (essentiel pour Chrome, Edge, Discord, Spotify, Electron…).
fn resolve_root_pid(pid: u32, table: &HashMap<u32, ProcEntry>) -> u32 {
    let Some(start) = table.get(&pid) else {
        return pid;
    };
    let exe = &start.exe_lower;
    let mut cur = pid;
    let mut visited = HashSet::new();
    visited.insert(cur);
    for _ in 0..16 {
        let Some(info) = table.get(&cur) else {
            break;
        };
        let parent = info.parent_pid;
        if parent == 0 || parent == cur || !visited.insert(parent) {
            break;
        }
        match table.get(&parent) {
            Some(pinfo) if pinfo.exe_lower == *exe => cur = parent,
            _ => break,
        }
    }
    cur
}

/// Transforme `"discord.exe"` → `"Discord"`.
pub fn pretty_exe_name(exe_name: &str) -> String {
    let base = exe_name
        .strip_suffix(".exe")
        .or_else(|| exe_name.strip_suffix(".EXE"))
        .unwrap_or(exe_name);
    if base.is_empty() {
        return exe_name.to_string();
    }
    let mut chars = base.chars();
    let Some(first) = chars.next() else {
        return base.to_string();
    };
    format!("{}{}", first.to_uppercase(), chars.as_str())
}

/// Énumère toutes les applications disposant d'une session audio de rendu
/// (exclut DFW Audio Router lui-même et le processus système 0).
pub fn enumerate_audio_apps() -> Vec<AudioAppInfo> {
    let _com = ComGuard::new();
    let self_pid = std::process::id();
    let table = process_table();

    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        return Vec::new();
    };
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };
    let count = unsafe { collection.GetCount() }.unwrap_or(0);

    let mut by_exe: HashMap<String, AudioAppInfo> = HashMap::new();

    for i in 0..count {
        let Ok(device) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Ok(mgr) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            continue;
        };
        let Ok(sess_enum) = (unsafe { mgr.GetSessionEnumerator() }) else {
            continue;
        };
        let sess_count = unsafe { sess_enum.GetCount() }.unwrap_or(0);
        for s in 0..sess_count {
            let Ok(ctrl) = (unsafe { sess_enum.GetSession(s) }) else {
                continue;
            };
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let pid = unsafe { ctrl2.GetProcessId() }.unwrap_or(0);
            if pid == 0 || pid == self_pid {
                continue;
            }
            let Some(pinfo) = table.get(&pid) else {
                continue;
            };
            if pinfo.exe_lower.is_empty() {
                continue;
            }
            let exe = pinfo.exe_lower.clone();
            let root = resolve_root_pid(pid, &table);
            if root == self_pid {
                continue;
            }
            let state = unsafe { ctrl.GetState() }.ok();
            let active = state == Some(AudioSessionStateActive);
            let peak = ctrl
                .cast::<IAudioMeterInformation>()
                .ok()
                .and_then(|m| unsafe { m.GetPeakValue() }.ok())
                .unwrap_or(0.0);

            let entry = by_exe.entry(exe.clone()).or_insert_with(|| AudioAppInfo {
                display_name: pretty_exe_name(&exe),
                exe_name: exe,
                root_pids: Vec::new(),
                active: false,
                peak: 0.0,
            });
            if !entry.root_pids.contains(&root) {
                entry.root_pids.push(root);
            }
            entry.active |= active;
            entry.peak = entry.peak.max(peak);
        }
    }

    let mut out: Vec<AudioAppInfo> = by_exe.into_values().collect();
    out.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
    });
    out
}

/// Table PID → PID parent des processus en cours. Sert à détecter les arbres
/// de processus qui se chevauchent (un lanceur et son moteur audio, par ex.).
pub fn process_parent_map() -> HashMap<u32, u32> {
    process_table()
        .into_iter()
        .map(|(pid, info)| (pid, info.parent_pid))
        .collect()
}

/// `true` si `ancestor` est un ancêtre strict de `pid` (ou s'ils sont égaux).
pub fn is_ancestor_or_self(
    ancestor: u32,
    pid: u32,
    parents: &HashMap<u32, u32>,
) -> bool {
    let mut cur = pid;
    let mut visited = HashSet::new();
    for _ in 0..64 {
        if cur == ancestor {
            return true;
        }
        if !visited.insert(cur) {
            break;
        }
        let Some(&parent) = parents.get(&cur) else {
            break;
        };
        if parent == 0 || parent == cur {
            break;
        }
        cur = parent;
    }
    false
}

/// Retourne tous les root PIDs en cours d'exécution correspondant à `exe_name`
/// (même si l'appli n'a pas encore émis d'audio, ex. vient juste de démarrer).
pub fn find_root_pids_for_exe(exe_name: &str) -> Vec<u32> {
    let want = exe_name.trim().to_lowercase();
    if want.is_empty() {
        return Vec::new();
    }
    let self_pid = std::process::id();
    let table = process_table();
    let mut roots = HashSet::new();
    for (&pid, info) in &table {
        if pid == 0 || pid == self_pid {
            continue;
        }
        if info.exe_lower == want {
            let root = resolve_root_pid(pid, &table);
            if root != self_pid {
                roots.insert(root);
            }
        }
    }
    let mut out: Vec<u32> = roots.into_iter().collect();
    out.sort_unstable();
    out
}
