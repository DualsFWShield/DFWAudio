//! Journal circulaire en mémoire + persistance best-effort dans
//! `%APPDATA%\DFWAudioRouter\dfw-audio.log`.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ENTRIES: usize = 500;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const APP_DIR: &str = "DFWAudioRouter";
const LOG_FILE: &str = "dfw-audio.log";

struct LoggerState {
    entries: VecDeque<String>,
    file_path: Option<PathBuf>,
}

static LOGGER: OnceLock<Mutex<LoggerState>> = OnceLock::new();

fn log_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData\\Roaming")))?;
    Some(base.join(APP_DIR).join(LOG_FILE))
}

fn state() -> &'static Mutex<LoggerState> {
    LOGGER.get_or_init(|| {
        let path = log_path();
        if let Some(p) = &path {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(meta) = fs::metadata(p) {
                if meta.len() > MAX_FILE_BYTES {
                    let _ = fs::write(p, b"");
                }
            }
        }
        Mutex::new(LoggerState {
            entries: VecDeque::with_capacity(MAX_ENTRIES),
            file_path: path,
        })
    })
}

fn format_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let tod = secs % 86_400;
    let h = tod / 3600;
    let m = (tod % 3600) / 60;
    let s = tod % 60;
    format!("{h:02}:{m:02}:{s:02} UTC")
}

fn record(level: &str, msg: &str) {
    let line = format!("[{}] [{}] {}", format_timestamp(), level, msg);
    let mut guard = state().lock();
    if guard.entries.len() >= MAX_ENTRIES {
        guard.entries.pop_front();
    }
    guard.entries.push_back(line.clone());
    if let Some(p) = &guard.file_path {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{line}");
        }
    }
    drop(guard);
    #[cfg(debug_assertions)]
    eprintln!("{line}");
}

pub fn info(msg: impl AsRef<str>) {
    record("INFO", msg.as_ref());
}

pub fn warn(msg: impl AsRef<str>) {
    record("WARN", msg.as_ref());
}

pub fn error(msg: impl AsRef<str>) {
    record("ERR ", msg.as_ref());
}

pub fn entries() -> Vec<String> {
    state().lock().entries.iter().cloned().collect()
}

pub fn export_text() -> String {
    entries().join("\n")
}

pub fn path() -> Option<PathBuf> {
    state().lock().file_path.clone()
}
