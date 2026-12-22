//! Virtual Cables: virtual audio cables exported as USB Audio Class 2.0
//! devices over USB/IP, so Windows' in-box `usbaudio2.sys` driver exposes them
//! as standard playback and recording devices without a custom kernel driver.

pub mod audio;
pub mod config;
pub mod embedded;
pub mod event;
pub mod identity;
pub mod logging;
pub mod platform;
pub mod uac2;
pub mod usbip;

use std::env;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::config::Cable;
use crate::logging::{AsyncWriter, Logger, set_app_log_writer};
use crate::uac2::{Device, bus_id};
use crate::usbip::Server;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runs and restarts the USB/IP server for the GUI, embedded host, or Windows service.
pub struct AppServer {
    inner: Mutex<AppInner>,
    address: String,
    /// The delay between each cable's playback and recording sides.
    latency_ms: i64,
    /// For troubleshooting: how long to hold all transfers once a minute.
    stall_test: Option<Duration>,
    /// Enables the USB/IP stream traces in the log.
    diagnostics: bool,
    pub logger: Logger,
    log_path: String,
}

struct AppInner {
    server: Option<Arc<Server>>,
    done: Option<mpsc::Receiver<Result<(), String>>>,
    cables: Vec<Cable>,
    last_error: String,
}

impl AppServer {
    pub fn new(
        address: String,
        latency_ms: i64,
        stall_test: Option<Duration>,
        diagnostics: bool,
        cables: Vec<Cable>,
        logger: Logger,
        log_path: String,
    ) -> Self {
        Self {
            inner: Mutex::new(AppInner { server: None, done: None, cables, last_error: String::new() }),
            address,
            latency_ms,
            stall_test,
            diagnostics,
            logger,
            log_path,
        }
    }

    fn lock(&self) -> MutexGuard<'_, AppInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn restart(&self, cables: &[Cable]) -> Result<(), String> {
        let mut inner = self.lock();
        self.stop_locked(&mut inner);

        let devices = match make_devices(cables, self.latency_ms) {
            Ok(devices) => devices,
            Err(err) => {
                self.set_error_locked(&mut inner, &err);
                return Err(err);
            }
        };
        let mut server = Server::new(self.address.clone(), devices, self.logger.clone());
        server.diagnostics = self.diagnostics;
        server.stall_test = self.stall_test;
        let server = Arc::new(server);
        let (ready_tx, ready) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let running = Arc::clone(&server);
        std::thread::Builder::new()
            .name("usbip server".into())
            .spawn(move || {
                let result = running.serve(move |r| {
                    let _ = ready_tx.send(r);
                });
                let _ = done_tx.send(result);
            })
            .map_err(|e| e.to_string())?;

        let failure = match ready.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => {
                inner.server = Some(server);
                inner.done = Some(done);
                inner.cables = cables.to_vec();
                inner.last_error.clear();
                logf!(self.logger, "Virtual Cables {VERSION} started with {} cable(s)", cables.len());
                return Ok(());
            }
            Ok(Err(err)) => err,
            Err(RecvTimeoutError::Disconnected) => "USB/IP server stopped before becoming ready".to_string(),
            Err(RecvTimeoutError::Timeout) => format!("timed out while opening USB/IP port {}", self.address),
        };
        server.shutdown();
        self.set_error_locked(&mut inner, &failure);
        Err(failure)
    }

    /// Brings the running server in line with `cables`: removed cables stop
    /// being exported, which closes their sessions, and new ones are added,
    /// while the others keep streaming. Starts the server if it is not running,
    /// and restarts it if the change cannot be applied in place.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn apply(&self, cables: &[Cable]) -> Result<(), String> {
        let mut inner = self.lock();
        let Some(server) = inner.server.clone() else {
            drop(inner);
            return self.restart(cables);
        };
        let added: Vec<Cable> = cables.iter().filter(|c| !inner.cables.contains(c)).cloned().collect();
        let removed: Vec<Cable> = inner.cables.iter().filter(|c| !cables.contains(c)).cloned().collect();
        let devices = make_devices(&added, self.latency_ms)?;
        for cable in &removed {
            server.remove_device(&bus_id(cable.id));
        }
        for device in devices {
            if let Err(err) = server.add_device(device) {
                logf!(self.logger, "Could not add a cable in place ({err}); restarting the USB/IP server");
                drop(inner);
                return self.restart(cables);
            }
        }
        inner.cables = cables.to_vec();
        if !added.is_empty() || !removed.is_empty() {
            logf!(
                self.logger,
                "Cables updated: {} added, {} removed, {} in all",
                added.len(),
                removed.len(),
                cables.len()
            );
        }
        Ok(())
    }

    pub fn stop(&self) {
        let mut inner = self.lock();
        self.stop_locked(&mut inner);
    }

    pub fn last_error(&self) -> String {
        self.lock().last_error.clone()
    }

    pub fn log_path(&self) -> String {
        self.log_path.clone()
    }

    /// The address the USB/IP server listens on.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn cables(&self) -> Vec<Cable> {
        self.lock().cables.clone()
    }

    fn set_error_locked(&self, inner: &mut AppInner, err: &str) {
        inner.last_error = err.to_string();
        logf!(self.logger, "USB/IP server error: {err}");
    }

    fn stop_locked(&self, inner: &mut AppInner) {
        let Some(server) = inner.server.take() else {
            return;
        };
        server.shutdown();
        if let Some(done) = inner.done.take() {
            match done.recv_timeout(Duration::from_secs(2)) {
                Ok(Err(err)) => logf!(self.logger, "USB/IP server stopped with error: {err}"),
                Ok(Ok(())) | Err(RecvTimeoutError::Disconnected) => {}
                Err(RecvTimeoutError::Timeout) => {
                    logf!(self.logger, "USB/IP server shutdown timed out; continuing restart")
                }
            }
        }
    }
}

pub fn make_devices(cables: &[Cable], latency_ms: i64) -> Result<Vec<Arc<Device>>, String> {
    cables
        .iter()
        .map(|cable| {
            Device::named(cable.id, &cable.serial, &cable.name, latency_ms)
                .map(Arc::new)
                .map_err(|err| format!("create cable {} ({}): {err}", cable.id, cable.name))
        })
        .collect()
}

pub fn run_self_test(devices: &[Arc<Device>]) -> Result<(), String> {
    use crate::audio::PACKET_BYTES;
    use crate::uac2::{REQUEST_SET_CONFIGURATION, REQUEST_SET_INTERFACE, SetupPacket};
    for dev in devices {
        dev.descriptors.validate().map_err(|err| format!("{}: {err}", dev.product()))?;
        let (_, status) =
            dev.handle_control(SetupPacket { request: REQUEST_SET_CONFIGURATION, value: 1, ..Default::default() }, &[]);
        if status != 0 {
            return Err(format!("set configuration status {status}"));
        }
        for iface in [1, 2] {
            let setup =
                SetupPacket { request_type: 0x01, request: REQUEST_SET_INTERFACE, index: iface, value: 1, length: 0 };
            let (_, status) = dev.handle_control(setup, &[]);
            if status != 0 {
                return Err(format!("activate interface status {status}"));
            }
        }
        let packet: Vec<u8> = (0..PACKET_BYTES).map(|i| (i * 7 + 1) as u8).collect();
        let frame = 1_000_000;
        let latency = dev.audio.delay();
        dev.write_playback(frame, [packet.as_slice()]);
        let mut early = vec![0u8; PACKET_BYTES];
        dev.read_capture(frame + latency - 1, &mut early, [PACKET_BYTES]);
        let mut out = vec![0u8; PACKET_BYTES];
        dev.read_capture(frame + latency, &mut out, [PACKET_BYTES]);
        if early.iter().any(|&b| b != 0) {
            return Err("PCM loopback came out early".into());
        }
        if out != packet {
            return Err("PCM loopback mismatch".into());
        }
    }
    Ok(())
}

/// Flushes and closes the log file at exit.
pub struct LogCloser(Arc<AsyncWriter>);

impl LogCloser {
    pub fn close(self) {
        self.0.close();
    }
}

/// Opens the persistent log. With `fresh` set, the log is cleared so that it
/// holds only the current session and cannot grow forever.
pub fn new_application_logger(fresh: bool) -> (Logger, Option<LogCloser>, String) {
    let exe_logs = env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("Logs")));
    let candidates: Vec<PathBuf> = [
        Some(config::application_data_dir()),
        exe_logs,
        Some(env::temp_dir().join(identity::APP_FOLDER)),
    ]
    .into_iter()
    .flatten()
    .collect();

    for dir in candidates {
        if dir.as_os_str().is_empty() || dir == *"." || fs::create_dir_all(&dir).is_err() {
            continue;
        }
        let path = dir.join(identity::LOG_FILE);
        if fresh && OpenOptions::new().write(true).create(true).truncate(true).open(&path).is_err() {
            continue;
        }
        // Append mode: the administrator broker writes to the same file.
        let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else {
            continue;
        };
        let writer = AsyncWriter::new(file);
        set_app_log_writer(Arc::clone(&writer));
        return (Logger::asynchronous(Arc::clone(&writer)), Some(LogCloser(writer)), path.display().to_string());
    }

    let path = env::temp_dir().join(identity::LOG_FILE);
    (Logger::stderr(), None, path.display().to_string())
}

#[cfg(test)]
pub(crate) mod alloc_counter {
    //! Counts heap allocations made by the current thread.

    #![allow(clippy::missing_const_for_thread_local)]

    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    struct Counting;

    fn count() {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }

    // SAFETY: every call is forwarded unchanged to the system allocator.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count();
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count();
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count();
            unsafe { System.realloc(ptr, layout, new_size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    pub fn allocations() -> u64 {
        COUNT.with(|c| c.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::numbered_cables;
    use crate::uac2::DEFAULT_LATENCY_MS;

    #[test]
    fn application_log_starts_fresh() {
        let _guard = config::tests::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = config::tests::temp_app_data("log");
        let path = dir.join(identity::APP_FOLDER).join(identity::LOG_FILE);
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        let open = |fresh: bool, line: &str| {
            fs::write(&path, "previous session\n").unwrap();
            let (logger, closer, logged_path) = new_application_logger(fresh);
            assert_eq!(logged_path, path.display().to_string());
            logf!(logger, "{line}");
            closer.unwrap().close();
            fs::read_to_string(&path).unwrap()
        };
        let fresh = open(true, "new session");
        assert!(!fresh.contains("previous session") && fresh.contains("new session"), "fresh log={fresh:?}");
        let appended = open(false, "helper");
        assert!(appended.contains("previous session") && appended.contains("helper"), "appended log={appended:?}");
    }

    #[test]
    fn self_test_passes() {
        let devices = make_devices(&numbered_cables(2), DEFAULT_LATENCY_MS).unwrap();
        run_self_test(&devices).unwrap();
    }

    #[test]
    fn apply_changes_cables_without_restarting() {
        let manager = AppServer::new(
            "127.0.0.1:0".into(),
            DEFAULT_LATENCY_MS,
            None,
            false,
            Vec::new(),
            Logger::discard(),
            String::new(),
        );
        let cable = |id: u32| Cable { id, serial: format!("S{id}"), name: format!("C{id}") };
        let running = || manager.lock().server.clone().expect("server running");
        let exported = |server: &Server| {
            let list = server.device_list();
            u32::from_be_bytes([list[8], list[9], list[10], list[11]])
        };

        manager.apply(&[cable(1)]).unwrap();
        let server = running();
        manager.apply(&[cable(1), cable(2)]).unwrap();
        manager.apply(&[cable(2)]).unwrap();
        assert!(Arc::ptr_eq(&server, &running()), "the server was restarted");
        assert_eq!(exported(&server), 1);
        assert_eq!(manager.cables(), [cable(2)]);
        manager.stop();
    }

    #[test]
    fn devices_take_cable_ids_and_names() {
        let cables = [Cable { id: 7, serial: "8F3A2C1D".into(), name: "Game".into() }];
        let devices = make_devices(&cables, DEFAULT_LATENCY_MS).unwrap();
        assert_eq!((devices[0].bus_id.as_str(), devices[0].product()), ("1-7", "Game"));
        assert_eq!(devices[0].descriptors.serial, "8F3A2C1D");
        assert_eq!(&devices[0].descriptors.device[10..12], &0xCC07u16.to_le_bytes());
    }
}
