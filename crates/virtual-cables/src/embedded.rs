//! Non-blocking facade for embedding Virtual Cables inside another desktop
//! application (such as DFW Audio Router) without the standalone Win32 GUI.

pub use crate::config::{Cable, MAX_CABLE_NAME, MAX_CABLES, normalize_cable_name};
#[cfg(windows)]
pub use crate::platform::windows::service::ServiceState;

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    Pending,
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CableRunMode {
    OnDemand,
    Service,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Ok,
    Pending,
    Error,
}

#[derive(Clone, Debug)]
pub struct CableStatusSnapshot {
    pub cables: Vec<Cable>,
    pub driver_installed: bool,
    pub run_mode: CableRunMode,
    pub service_state: ServiceState,
    pub server_error: String,
    pub sync_status: Option<(StatusTone, String)>,
    pub driver_busy: bool,
    pub driver_notice: Option<(StatusTone, String)>,
    pub busy_message: Option<String>,
    pub log_path: String,
    pub device_change_gen: u64,
}

/// Ensures the default isolation cable (`"DFW Audio"`) is present in `cables`.
/// Returns `Ok(true)` if a new cable entry was added, `Ok(false)` if already present.
pub fn ensure_default_cable_in_list(cables: &mut Vec<Cable>) -> Result<bool, String> {
    let default_name = crate::identity::DEFAULT_CABLE_NAME;
    if cables
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case(default_name))
    {
        return Ok(false);
    }
    let cable = crate::config::new_cable(default_name, cables)?;
    cables.push(cable);
    Ok(true)
}

/// Dispatches internal elevated helper flags (`--vc-attach-broker`,
/// `--vc-install-service`, `--vc-uninstall-service`, `--vc-setup-default`, `--vc-service`).
/// Returns `Some(exit_code)` when this process acted as a helper and should exit.
pub fn try_handle_cli_helper(args: &[String]) -> Option<i32> {
    let prefix = crate::identity::CLI_PREFIX;
    let attach_flag = format!("--{prefix}attach-broker");
    let addr_flag = format!("--{prefix}broker-address");
    let token_flag = format!("--{prefix}broker-token");
    let listen_flag = format!("--{prefix}listen");
    let install_flag = format!("--{prefix}install-service");
    let uninstall_flag = format!("--{prefix}uninstall-service");
    let setup_default_flag = crate::identity::setup_default_flag();
    let service_flag = format!("--{prefix}service");

    let flag_value = |flag: &str| -> Option<String> {
        let pos = args.iter().position(|a| a == flag)?;
        args.get(pos + 1).cloned()
    };

    let is_service = args.iter().any(|a| a == &service_flag);
    let is_attach = args.iter().any(|a| a == &attach_flag);
    let install_cfg = flag_value(&install_flag);
    let is_uninstall = args.iter().any(|a| a == &uninstall_flag);
    let is_setup_default = args.iter().any(|a| a == &setup_default_flag);

    if !is_service && !is_attach && install_cfg.is_none() && !is_uninstall && !is_setup_default {
        return None;
    }

    if is_service {
        crate::config::use_service_data_dir();
    }
    let (logger, closer, log_path) = crate::new_application_logger(is_service);
    let code = if is_attach {
        let address = flag_value(&addr_flag).unwrap_or_default();
        let token = flag_value(&token_flag).unwrap_or_default();
        let listen = flag_value(&listen_flag)
            .unwrap_or_else(|| crate::config::default_listen().to_string());
        match crate::platform::run_attach_broker(&address, &token, &listen, &logger) {
            Ok(()) => 0,
            Err(err) => {
                crate::logf!(logger, "DFW virtual cable broker failed: {err}");
                1
            }
        }
    } else if let Some(cfg_path) = install_cfg {
        match crate::platform::install_service(std::path::Path::new(&cfg_path), &logger) {
            Ok(()) => 0,
            Err(err) => {
                crate::logf!(logger, "Install service failed: {err}");
                1
            }
        }
    } else if is_uninstall {
        match crate::platform::uninstall_service(&logger) {
            Ok(()) => 0,
            Err(err) => {
                crate::logf!(logger, "Uninstall service failed: {err}");
                1
            }
        }
    } else if is_setup_default {
        imp::run_setup_default(&logger)
    } else {
        // Windows service mode
        crate::platform::raise_process_priority(&logger);
        let config = crate::config::parse_config(&crate::config::load_config_content())
            .unwrap_or_default();
        let cables = crate::config::config_cables(&config);
        let listen = crate::config::config_string(&config, "listen", crate::config::default_listen());
        let latency_ms = crate::config::config_int(&config, "latency_ms", crate::uac2::DEFAULT_LATENCY_MS)
            .clamp(crate::uac2::MIN_LATENCY_MS, crate::uac2::MAX_LATENCY_MS);
        let diagnostics = crate::config::config_bool(&config, "diagnostics", false);
        let manager = std::sync::Arc::new(crate::AppServer::new(
            listen,
            latency_ms,
            None,
            diagnostics,
            cables,
            logger.clone(),
            log_path,
        ));
        match crate::platform::run_service(&manager) {
            Ok(()) => 0,
            Err(err) => {
                crate::logf!(logger, "Windows service failed: {err}");
                1
            }
        }
    };
    crate::logging::flush_log();
    if let Some(c) = closer {
        c.close();
    }
    Some(code)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::config::{
        application_data_dir, config_cables, config_file_name, config_file_path, ensure_config_file,
        load_config_content, parse_config, service_data_dir,
    };
    use crate::platform::windows::attach::{combined_output, find_usbip_executable, hide_command_window, single_line};
    use crate::platform::windows::control::{self, Snapshot, Tone};
    use crate::platform::windows::download::{download_latest_usbip_installer, is_name_resolution_error};
    use crate::platform::windows::remote::{self, Reply, Request};
    use crate::platform::windows::service::{ServiceState, run_elevated, service_state, start_service};
    use crate::platform::windows::win::{main_window, set_main_window as win_set_main_window, wide};
    use crate::uac2::DEFAULT_LATENCY_MS;
    use crate::{AppServer, LogCloser, logf, new_application_logger};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, ShellExecuteW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    const USBIP_RELEASE_PAGE: &str = "https://github.com/vadimgrn/usbip-win2/releases/latest";
    const ENV_POLL_INTERVAL: Duration = Duration::from_secs(2);
    const ENV_POLL_INTERVAL_BUSY: Duration = Duration::from_millis(500);

    fn map_tone(t: Tone) -> StatusTone {
        match t {
            Tone::Ok => StatusTone::Ok,
            Tone::Pending => StatusTone::Pending,
            Tone::Error => StatusTone::Error,
        }
    }

    struct Inner {
        run_mode: CableRunMode,
        driver_installed: bool,
        service_state: ServiceState,
        service_connected: bool,
        remote: Snapshot,
        driver_busy: bool,
        driver_notice: Option<(StatusTone, String)>,
        busy_message: Option<String>,
        action_error: Option<String>,
        last_env_check: Instant,
        env_refreshing: bool,
        last_ok_seen: bool,
    }

    pub struct EmbeddedController {
        manager: Arc<AppServer>,
        inner: Mutex<Inner>,
        wake: Arc<dyn Fn() + Send + Sync>,
        device_change_gen: AtomicU64,
        shutdown_called: AtomicBool,
        _log_closer: Mutex<Option<LogCloser>>,
    }

    impl EmbeddedController {
        pub fn start(wake: Arc<dyn Fn() + Send + Sync>, main_hwnd: isize) -> Arc<Self> {
            win_set_main_window(main_hwnd);
            let (logger, log_closer, log_path) = new_application_logger(false);
            ensure_config_file(&logger);

            let config = parse_config(&load_config_content()).unwrap_or_default();
            let cables = config_cables(&config);
            let listen = crate::config::config_string(&config, "listen", crate::config::default_listen());
            let latency_ms = crate::config::config_int(&config, "latency_ms", DEFAULT_LATENCY_MS)
                .clamp(crate::uac2::MIN_LATENCY_MS, crate::uac2::MAX_LATENCY_MS);
            let diagnostics = crate::config::config_bool(&config, "diagnostics", false);

            let manager = Arc::new(AppServer::new(
                listen,
                latency_ms,
                None,
                diagnostics,
                cables.clone(),
                logger.clone(),
                log_path,
            ));
            control::init(&manager);

            let driver_installed = find_usbip_executable().is_some();
            let svc_state = service_state();

            let ctrl = Arc::new(Self {
                manager,
                inner: Mutex::new(Inner {
                    run_mode: CableRunMode::OnDemand,
                    driver_installed,
                    service_state: svc_state,
                    service_connected: false,
                    remote: Snapshot::default(),
                    driver_busy: false,
                    driver_notice: None,
                    busy_message: None,
                    action_error: None,
                    last_env_check: Instant::now(),
                    env_refreshing: false,
                    last_ok_seen: false,
                }),
                wake: Arc::clone(&wake),
                device_change_gen: AtomicU64::new(0),
                shutdown_called: AtomicBool::new(false),
                _log_closer: Mutex::new(log_closer),
            });

            let weak_cb = Arc::downgrade(&ctrl);
            control::on_change(Arc::new(move || {
                if let Some(c) = weak_cb.upgrade() {
                    let snap = control::snapshot();
                    let is_ok = matches!(snap.status, Some((Tone::Ok, _)));
                    let bump = {
                        let mut g = c.lock();
                        let was_ok = g.last_ok_seen;
                        g.last_ok_seen = is_ok;
                        is_ok && !was_ok
                    };
                    if bump {
                        c.bump_devices();
                    }
                    (c.wake)();
                }
            }));

            // Détection service / démarrage à la demande en arrière-plan (zéro blocage au boot).
            let weak_init = Arc::downgrade(&ctrl);
            std::thread::Builder::new()
                .name("dfw-vc-init".into())
                .spawn(move || {
                    let Some(c) = weak_init.upgrade() else {
                        return;
                    };
                    c.init_backend(cables, svc_state, driver_installed);
                })
                .ok();

            ctrl
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
            self.inner.lock().unwrap_or_else(|p| p.into_inner())
        }

        fn bump_devices(&self) {
            self.device_change_gen.fetch_add(1, Ordering::Release);
            (self.wake)();
        }

        fn init_backend(&self, cables: Vec<Cable>, svc_state: ServiceState, driver_installed: bool) {
            let logger = &self.manager.logger;
            match svc_state {
                ServiceState::Running | ServiceState::Pending => {
                    if let Ok(reply) = call_service_within(if svc_state == ServiceState::Pending { 15 } else { 2 }) {
                        self.record_service_reply(&reply);
                        let mut g = self.lock();
                        g.run_mode = CableRunMode::Service;
                        g.service_state = service_state();
                        drop(g);
                        logf!(logger, "Connected to Windows service (v{})", reply.version);
                        self.bump_devices();
                        return;
                    }
                }
                ServiceState::Stopped => {
                    // Autorisé sans UAC grâce à la SDDL du service.
                    if start_service().is_ok()
                        && let Ok(reply) = call_service_within(10)
                    {
                        self.record_service_reply(&reply);
                        let mut g = self.lock();
                        g.run_mode = CableRunMode::Service;
                        g.service_state = service_state();
                        drop(g);
                        logf!(logger, "Started and connected to Windows service (v{})", reply.version);
                        self.bump_devices();
                        return;
                    }
                }
                ServiceState::NotInstalled => {}
            }

            // Repli « À la demande » : n'ouvre aucun port et ne demande jamais UAC si aucun câble n'est configuré.
            if !cables.is_empty() && driver_installed {
                logf!(logger, "Starting {} virtual cable(s) on demand", cables.len());
                control::start(cables);
            }
            (self.wake)();
        }

        fn record_service_reply(&self, reply: &Reply) {
            let changed = {
                let mut g = self.lock();
                let prev = g.remote.cables.clone();
                g.remote = reply.snapshot.clone();
                g.service_connected = true;
                g.remote.cables != prev || matches!(reply.snapshot.status, Some((Tone::Ok, _)))
            };
            if changed {
                self.bump_devices();
            }
        }

        pub fn set_main_window(&self, hwnd: isize) {
            if hwnd != 0 {
                win_set_main_window(hwnd);
            }
        }

        fn refresh_environment_silent(self: &Arc<Self>) {
            let mut g = self.lock();
            if g.env_refreshing {
                return;
            }
            g.env_refreshing = true;
            g.last_env_check = Instant::now();
            let is_service = g.run_mode == CableRunMode::Service;
            drop(g);

            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                ctrl.run_env_refresh(is_service);
            });
        }

        fn run_env_refresh(&self, is_service: bool) {
            let driver_installed = find_usbip_executable().is_some();
            let svc_state = service_state();
            let mut remote_reply = None;
            if is_service && svc_state == ServiceState::Running {
                remote_reply = remote::call(&Request::Status).ok();
            }

            let mut changed = false;
            {
                let mut g = self.lock();
                if g.driver_installed != driver_installed || g.service_state != svc_state {
                    changed = true;
                }
                g.driver_installed = driver_installed;
                g.service_state = svc_state;
                if let Some(reply) = remote_reply {
                    let prev_status = g.remote.status.clone();
                    let prev_cables = g.remote.cables.clone();
                    g.remote = reply.snapshot;
                    g.service_connected = true;
                    if g.remote.status != prev_status || g.remote.cables != prev_cables {
                        changed = true;
                    }
                } else if is_service && svc_state != ServiceState::Running {
                    g.service_connected = false;
                }
                g.env_refreshing = false;
            }
            if changed {
                (self.wake)();
            }
        }

        pub fn snapshot(self: &Arc<Self>) -> CableStatusSnapshot {
            let need_env = {
                let g = self.lock();
                let interval = if g.busy_message.is_some()
                    || matches!(g.remote.status, Some((Tone::Pending, _)))
                {
                    ENV_POLL_INTERVAL_BUSY
                } else {
                    ENV_POLL_INTERVAL
                };
                !g.env_refreshing && g.last_env_check.elapsed() >= interval
            };
            if need_env {
                self.refresh_environment_silent();
            }

            let g = self.lock();
            let (cables, server_error, raw_status) = match g.run_mode {
                CableRunMode::OnDemand => {
                    let s = control::snapshot();
                    (s.cables, s.server_error, s.status)
                }
                CableRunMode::Service => {
                    let err = if g.service_connected {
                        g.remote.server_error.clone()
                    } else {
                        "Service Windows déconnecté.".to_string()
                    };
                    (g.remote.cables.clone(), err, g.remote.status.clone())
                }
            };
            let final_error = g.action_error.clone().unwrap_or(server_error);
            let sync_status = raw_status.map(|(t, msg)| (map_tone(t), msg));
            CableStatusSnapshot {
                cables,
                driver_installed: g.driver_installed,
                run_mode: g.run_mode,
                service_state: g.service_state,
                server_error: final_error,
                sync_status,
                driver_busy: g.driver_busy,
                driver_notice: g.driver_notice.clone(),
                busy_message: g.busy_message.clone(),
                log_path: self.manager.log_path(),
                device_change_gen: self.device_change_gen.load(Ordering::Acquire),
            }
        }

        pub fn refresh_environment(self: &Arc<Self>) {
            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                let is_service = {
                    let mut g = ctrl.lock();
                    if g.env_refreshing {
                        return;
                    }
                    g.env_refreshing = true;
                    g.last_env_check = Instant::now();
                    g.run_mode == CableRunMode::Service
                };
                ctrl.run_env_refresh(is_service);
                (ctrl.wake)();
            });
        }

        pub fn add_cable(self: &Arc<Self>, name: String) {
            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                let normalized = match normalize_cable_name(&name) {
                    Ok(n) => n,
                    Err(e) => {
                        ctrl.lock().action_error = Some(e);
                        (ctrl.wake)();
                        return;
                    }
                };
                {
                    let mut g = ctrl.lock();
                    if g.busy_message.is_some() {
                        return;
                    }
                    g.action_error = None;
                    g.busy_message = Some(format!("Création du câble « {normalized} »…"));
                }
                (ctrl.wake)();

                let mode = ctrl.lock().run_mode;
                let res = match mode {
                    CableRunMode::Service => match remote::call(&Request::Add(&normalized)) {
                        Ok(reply) => {
                            ctrl.record_service_reply(&reply);
                            reply.result
                        }
                        Err(e) => Err(format!("Service Windows inaccessible : {e}")),
                    },
                    CableRunMode::OnDemand => {
                        let r = control::add_cable(&normalized);
                        if r.is_ok() {
                            ctrl.bump_devices();
                        }
                        r
                    }
                };

                {
                    let mut g = ctrl.lock();
                    g.busy_message = None;
                    if let Err(e) = res {
                        g.action_error = Some(e);
                    }
                }
                (ctrl.wake)();
            });
        }

        pub fn remove_cable(self: &Arc<Self>, serial: String) {
            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                {
                    let mut g = ctrl.lock();
                    if g.busy_message.is_some() {
                        return;
                    }
                    g.action_error = None;
                    g.busy_message = Some("Suppression du câble…".to_string());
                }
                (ctrl.wake)();

                let mode = ctrl.lock().run_mode;
                let res = match mode {
                    CableRunMode::Service => match remote::call(&Request::Remove(&serial)) {
                        Ok(reply) => {
                            ctrl.record_service_reply(&reply);
                            reply.result
                        }
                        Err(e) => Err(format!("Service Windows inaccessible : {e}")),
                    },
                    CableRunMode::OnDemand => {
                        let r = control::remove_cable(&serial);
                        if r.is_ok() {
                            ctrl.bump_devices();
                        }
                        r
                    }
                };

                {
                    let mut g = ctrl.lock();
                    g.busy_message = None;
                    if let Err(e) = res {
                        g.action_error = Some(e);
                    }
                }
                (ctrl.wake)();
            });
        }

        pub fn resync(self: &Arc<Self>) {
            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                {
                    let mut g = ctrl.lock();
                    if g.busy_message.is_some() {
                        return;
                    }
                    g.action_error = None;
                    g.busy_message = Some("Resynchronisation des câbles virtuels…".to_string());
                }
                (ctrl.wake)();

                let mode = ctrl.lock().run_mode;
                let res = match mode {
                    CableRunMode::Service => match remote::call(&Request::Sync) {
                        Ok(reply) => {
                            ctrl.record_service_reply(&reply);
                            reply.result
                        }
                        Err(e) => Err(format!("Service Windows inaccessible : {e}")),
                    },
                    CableRunMode::OnDemand => control::sync_now(),
                };

                {
                    let mut g = ctrl.lock();
                    g.busy_message = None;
                    if let Err(e) = res {
                        g.action_error = Some(e);
                    }
                }
                ctrl.bump_devices();
            });
        }

        pub fn download_and_install_driver(self: &Arc<Self>) {
            {
                let mut g = self.lock();
                if g.driver_busy {
                    return;
                }
                g.driver_busy = true;
                g.action_error = None;
                g.driver_notice = Some((
                    StatusTone::Pending,
                    "Vérification de la dernière version officielle de usbip-win2…".to_string(),
                ));
            }
            (self.wake)();

            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                let logger = &ctrl.manager.logger;
                let progress_ctrl = Arc::clone(&ctrl);
                let progress = move |msg: &str| {
                    progress_ctrl.lock().driver_notice = Some((StatusTone::Pending, msg.to_string()));
                    (progress_ctrl.wake)();
                };
                let download = download_latest_usbip_installer(
                    &driver_downloads_dir(),
                    &progress,
                    &open_url,
                    &|line| logf!(logger, "{line}"),
                );
                let (asset_path, asset_name) = match download {
                    Ok(v) => v,
                    Err(err) => {
                        open_url(USBIP_RELEASE_PAGE);
                        let mut msg = "Téléchargement automatique échoué — page GitHub ouverte.".to_string();
                        if is_name_resolution_error(&err) {
                            msg.push_str(" (erreur DNS)");
                        }
                        let mut g = ctrl.lock();
                        g.driver_busy = false;
                        g.driver_notice = Some((StatusTone::Error, msg));
                        g.action_error = Some(err.to_string());
                        drop(g);
                        (ctrl.wake)();
                        return;
                    }
                };

                {
                    ctrl.lock().driver_notice = Some((
                        StatusTone::Pending,
                        format!("Vérification de la signature de {asset_name}…"),
                    ));
                }
                (ctrl.wake)();

                if let Err(sig_err) = verify_authenticode_signature(&asset_path) {
                    logf!(logger, "Signature warning (continuing with official GitHub asset): {sig_err}");
                }

                if let Err(err) = start_installer_elevated(&asset_path) {
                    let mut g = ctrl.lock();
                    g.driver_busy = false;
                    g.driver_notice = Some((
                        StatusTone::Error,
                        format!("Impossible de lancer {asset_name} : {err}"),
                    ));
                    drop(g);
                    (ctrl.wake)();
                    return;
                }

                {
                    let mut g = ctrl.lock();
                    g.driver_busy = false;
                    g.driver_notice = Some((
                        StatusTone::Ok,
                        format!("Installeur {asset_name} lancé — acceptez UAC puis cliquez sur « Vérifier »."),
                    ));
                }
                (ctrl.wake)();
            });
        }

        pub fn install_service(self: &Arc<Self>) {
            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                {
                    let mut g = ctrl.lock();
                    if g.busy_message.is_some() {
                        return;
                    }
                    g.action_error = None;
                    g.busy_message = Some("Installation du service Windows…".to_string());
                }
                (ctrl.wake)();

                let args = crate::identity::install_service_args(&config_file_path());
                let res = run_elevated(&args, main_window()).and_then(|()| {
                    if ctrl.lock().run_mode == CableRunMode::OnDemand {
                        control::stop();
                    }
                    start_service()?;
                    let reply = call_service_within(10)
                        .map_err(|e| format!("le service ne répond pas : {e}"))?;
                    ctrl.record_service_reply(&reply);
                    let mut g = ctrl.lock();
                    g.run_mode = CableRunMode::Service;
                    g.service_state = service_state();
                    Ok(())
                });

                {
                    let mut g = ctrl.lock();
                    g.busy_message = None;
                    g.service_state = service_state();
                    if let Err(e) = res {
                        g.action_error = Some(format!("Service Windows : {e}"));
                    }
                }
                ctrl.bump_devices();
            });
        }

        pub fn start_service(self: &Arc<Self>) {
            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                {
                    let mut g = ctrl.lock();
                    if g.busy_message.is_some() {
                        return;
                    }
                    g.action_error = None;
                    g.busy_message = Some("Démarrage du service Windows…".to_string());
                }
                (ctrl.wake)();

                if ctrl.lock().run_mode == CableRunMode::OnDemand {
                    control::stop();
                }
                let res = start_service().and_then(|()| {
                    let reply = call_service_within(10)
                        .map_err(|e| format!("le service ne répond pas : {e}"))?;
                    ctrl.record_service_reply(&reply);
                    let mut g = ctrl.lock();
                    g.run_mode = CableRunMode::Service;
                    g.service_state = service_state();
                    Ok(())
                });

                {
                    let mut g = ctrl.lock();
                    g.busy_message = None;
                    g.service_state = service_state();
                    if let Err(e) = res {
                        g.action_error = Some(format!("Service Windows : {e}"));
                    }
                }
                ctrl.bump_devices();
            });
        }

        pub fn uninstall_service(self: &Arc<Self>) {
            let ctrl = Arc::clone(self);
            std::thread::spawn(move || {
                {
                    let mut g = ctrl.lock();
                    if g.busy_message.is_some() {
                        return;
                    }
                    g.action_error = None;
                    g.busy_message = Some("Désinstallation du service Windows…".to_string());
                }
                (ctrl.wake)();

                let was_service = ctrl.lock().run_mode == CableRunMode::Service;
                let res = run_elevated(&crate::identity::uninstall_service_flag(), main_window());
                match res {
                    Ok(()) => {
                        if was_service {
                            take_back_service_config(&ctrl.manager.logger);
                        }
                        let cables = config_cables(
                            &parse_config(&load_config_content()).unwrap_or_default(),
                        );
                        {
                            let mut g = ctrl.lock();
                            g.run_mode = CableRunMode::OnDemand;
                            g.service_connected = false;
                            g.service_state = service_state();
                            g.busy_message = None;
                        }
                        if !cables.is_empty() && find_usbip_executable().is_some() {
                            control::start(cables);
                        }
                    }
                    Err(e) => {
                        let mut g = ctrl.lock();
                        g.busy_message = None;
                        g.service_state = service_state();
                        g.action_error = Some(format!("Désinstallation du service : {e}"));
                    }
                }
                ctrl.bump_devices();
            });
        }

        pub fn shutdown(&self) {
            if self.shutdown_called.swap(true, Ordering::SeqCst) {
                return;
            }
            if self.lock().run_mode == CableRunMode::OnDemand {
                control::stop();
            }
        }
    }

    fn call_service_within(seconds: u64) -> Result<Reply, String> {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            match remote::call(&Request::Status) {
                Ok(reply) => return Ok(reply),
                Err(err) if Instant::now() >= deadline => return Err(err),
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    }

    fn take_back_service_config(logger: &crate::logging::Logger) {
        let source = service_data_dir().join(config_file_name());
        let copied = std::fs::read(&source).and_then(|content| {
            std::fs::create_dir_all(application_data_dir())?;
            std::fs::write(config_file_path(), content)
        });
        match copied {
            Ok(()) => logf!(logger, "Copied service config back from {}", source.display()),
            Err(err) => logf!(logger, "Could not copy service config back: {err}"),
        }
    }

    fn driver_downloads_dir() -> PathBuf {
        if let Ok(downloads) = windows_downloads_dir() {
            return downloads;
        }
        if let Ok(home) = std::env::var("USERPROFILE")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home).join("Downloads");
        }
        std::env::temp_dir().join("Downloads")
    }

    fn windows_downloads_dir() -> Result<PathBuf, String> {
        let mut raw: *mut u16 = null_mut();
        let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, 0, null_mut(), &mut raw) };
        if hr < 0 || raw.is_null() {
            return Err(format!("SHGetKnownFolderPath failed (0x{:08X})", hr as u32));
        }
        let path = unsafe {
            let mut len = 0;
            while len < 32768 && *raw.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(raw, len);
            let s = String::from_utf16_lossy(slice);
            CoTaskMemFree(raw.cast());
            PathBuf::from(s)
        };
        Ok(path)
    }

    fn open_url(url: &str) {
        let (verb, target) = (wide("open"), wide(url));
        unsafe {
            ShellExecuteW(main_window(), verb.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL);
        }
    }

    fn verify_authenticode_signature(path: &Path) -> Result<(), String> {
        let system_root = std::env::var("SystemRoot").unwrap_or_default();
        let program_files = std::env::var("ProgramFiles").unwrap_or_default();
        let candidates = [
            PathBuf::from(system_root).join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe"),
            PathBuf::from(program_files).join("PowerShell").join("7").join("pwsh.exe"),
        ];
        let Some(powershell) = candidates.into_iter().find(|c| c.is_file()) else {
            return Err("PowerShell introuvable".into());
        };
        let escaped = path.display().to_string().replace('\'', "''");
        let script = format!(
            "$s=Get-AuthenticodeSignature -LiteralPath '{escaped}'; Write-Output ('Status=' + $s.Status); if ($s.Status -ne 'Valid') {{ exit 23 }}"
        );
        let mut command = Command::new(powershell);
        command.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script]);
        hide_command_window(&mut command);
        let (text, result) = combined_output(&mut command);
        match result {
            Ok(()) => Ok(()),
            Err(err) => Err(if text.is_empty() { err } else { single_line(&text) }),
        }
    }

    fn start_installer_elevated(path: &Path) -> Result<(), String> {
        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        let path_text = path.display().to_string();
        let dir = path.parent().map(|d| d.display().to_string()).unwrap_or_default();
        let is_msi = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("msi"));
        let (file, params) = if is_msi {
            ("msiexec.exe".to_string(), format!("/i \"{path_text}\""))
        } else {
            (path_text.clone(), String::new())
        };
        let (v, f, p, d) = (wide("runas"), wide(&file), wide(&params), wide(&dir));
        let res = unsafe {
            ShellExecuteW(main_window(), v.as_ptr(), f.as_ptr(), p.as_ptr(), d.as_ptr(), SW_SHOWNORMAL) as isize
        };
        if res > 32 {
            return Ok(());
        }
        let (v2, f2, d2) = (wide("open"), wide(&path_text), wide(&dir));
        let fallback = unsafe {
            ShellExecuteW(main_window(), v2.as_ptr(), f2.as_ptr(), null(), d2.as_ptr(), SW_SHOWNORMAL) as isize
        };
        if fallback > 32 {
            Ok(())
        } else {
            Err(format!("code ShellExecute {res}/{fallback}"))
        }
    }

    fn run_installer_and_wait(path: &Path) -> Result<(), String> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
        use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};

        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        let path_text = path.display().to_string();
        let dir = path.parent().map(|d| d.display().to_string()).unwrap_or_default();
        let is_msi = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("msi"));
        let (file, params) = if is_msi {
            ("msiexec.exe".to_string(), format!("/i \"{path_text}\""))
        } else {
            (path_text.clone(), String::new())
        };

        let try_verb = |verb_name: &str, f: &str, p: &str| -> Result<(), String> {
            let (v, fw, pw, dw) = (wide(verb_name), wide(f), wide(p), wide(&dir));
            unsafe {
                let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
                info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
                info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
                info.hwnd = null_mut();
                info.lpVerb = v.as_ptr();
                info.lpFile = fw.as_ptr();
                info.lpParameters = if p.is_empty() { null() } else { pw.as_ptr() };
                info.lpDirectory = dw.as_ptr();
                info.nShow = SW_SHOWNORMAL;
                if ShellExecuteExW(&mut info) == 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                if !info.hProcess.is_null() {
                    WaitForSingleObject(info.hProcess, INFINITE);
                    CloseHandle(info.hProcess);
                }
                Ok(())
            }
        };

        try_verb("runas", &file, &params).or_else(|_| try_verb("open", &path_text, ""))
    }

    /// Runs from the Windows installer (`--vc-setup-default`): ensures the default
    /// `"DFW Audio"` cable is saved, downloads/runs `usbip-win2` if missing, then
    /// installs and starts the `DFWVirtualCables` Windows service.
    /// Always returns `0` on user cancellation or network failure so the main app
    /// installation completes cleanly (and the cable remains installable later in-app).
    pub(crate) fn run_setup_default(logger: &crate::logging::Logger) -> i32 {
        ensure_config_file(logger);

        let svc_cfg_path = service_data_dir().join(config_file_name());
        let mut cables = if service_state() != ServiceState::NotInstalled {
            std::fs::read_to_string(&svc_cfg_path)
                .ok()
                .and_then(|raw| parse_config(&raw).ok())
                .map(|parsed| config_cables(&parsed))
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| config_cables(&parse_config(&load_config_content()).unwrap_or_default()))
        } else {
            let mut list = config_cables(&parse_config(&load_config_content()).unwrap_or_default());
            if list.is_empty()
                && let Ok(raw) = std::fs::read_to_string(&svc_cfg_path)
                && let Ok(parsed) = parse_config(&raw)
            {
                let svc_cables = config_cables(&parsed);
                if !svc_cables.is_empty() {
                    list = svc_cables;
                }
            }
            list
        };
        match ensure_default_cable_in_list(&mut cables) {
            Ok(added) => {
                if added || !config_file_path().exists() {
                    if let Err(err) = crate::config::save_cables(&cables) {
                        logf!(logger, "setup-default: could not save cables: {err}");
                    }
                }
            }
            Err(err) => logf!(logger, "setup-default: could not add default cable: {err}"),
        }

        if find_usbip_executable().is_none() {
            logf!(logger, "setup-default: usbip-win2 not found; downloading official installer");
            match download_latest_usbip_installer(
                &driver_downloads_dir(),
                &|msg| logf!(logger, "setup-default: {msg}"),
                &|_| {},
                &|line| logf!(logger, "setup-default: {line}"),
            ) {
                Ok((asset_path, asset_name)) => {
                    if let Err(sig_err) = verify_authenticode_signature(&asset_path) {
                        logf!(logger, "setup-default: Authenticode warning for {asset_name}: {sig_err}");
                    }
                    if let Err(err) = run_installer_and_wait(&asset_path) {
                        logf!(logger, "setup-default: usbip-win2 installer did not complete: {err}");
                        return 0;
                    }
                }
                Err(err) => {
                    logf!(logger, "setup-default: usbip-win2 download failed: {err}");
                    return 0;
                }
            }
        }

        if find_usbip_executable().is_none() {
            logf!(logger, "setup-default: usbip-win2 still absent after installer; skipping service setup");
            return 0;
        }

        let install_args = crate::identity::install_service_args(&config_file_path());
        if let Err(err) = run_elevated(&install_args, null_mut()) {
            logf!(logger, "setup-default: service installation skipped/failed: {err}");
            return 0;
        }
        if let Err(err) = start_service() {
            logf!(logger, "setup-default: service start skipped/failed: {err}");
            return 0;
        }
        logf!(logger, "setup-default: default virtual cable and Windows service are active");
        0
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    use std::sync::Arc;

    pub(crate) fn run_setup_default(_logger: &crate::logging::Logger) -> i32 {
        0
    }

    pub struct EmbeddedController;

    impl EmbeddedController {
        pub fn start(_wake: Arc<dyn Fn() + Send + Sync>, _main_hwnd: isize) -> Arc<Self> {
            Arc::new(Self)
        }
        pub fn set_main_window(&self, _hwnd: isize) {}
        pub fn snapshot(self: &Arc<Self>) -> CableStatusSnapshot {
            CableStatusSnapshot {
                cables: Vec::new(),
                driver_installed: false,
                run_mode: CableRunMode::OnDemand,
                service_state: ServiceState::NotInstalled,
                server_error: String::new(),
                sync_status: None,
                driver_busy: false,
                driver_notice: None,
                busy_message: None,
                log_path: String::new(),
                device_change_gen: 0,
            }
        }
        pub fn refresh_environment(self: &Arc<Self>) {}
        pub fn add_cable(self: &Arc<Self>, _name: String) {}
        pub fn remove_cable(self: &Arc<Self>, _serial: String) {}
        pub fn resync(self: &Arc<Self>) {}
        pub fn download_and_install_driver(self: &Arc<Self>) {}
        pub fn install_service(self: &Arc<Self>) {}
        pub fn start_service(self: &Arc<Self>) {}
        pub fn uninstall_service(self: &Arc<Self>) {}
        pub fn shutdown(&self) {}
    }
}

pub use imp::EmbeddedController;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_default_cable_adds_once_and_is_idempotent() {
        let mut cables = Vec::new();
        assert_eq!(ensure_default_cable_in_list(&mut cables), Ok(true));
        assert_eq!(cables.len(), 1);
        assert_eq!(cables[0].name, crate::identity::DEFAULT_CABLE_NAME);

        // Idempotent when called again.
        assert_eq!(ensure_default_cable_in_list(&mut cables), Ok(false));
        assert_eq!(cables.len(), 1);

        // Case-insensitive match prevents duplicates.
        let mut lower = vec![Cable {
            id: 2,
            serial: "AABBCCDD".into(),
            name: "dfw audio".into(),
        }];
        assert_eq!(ensure_default_cable_in_list(&mut lower), Ok(false));
        assert_eq!(lower.len(), 1);

        // Existing custom cables are preserved.
        let mut custom = vec![Cable {
            id: 1,
            serial: "11223344".into(),
            name: "Jeux".into(),
        }];
        assert_eq!(ensure_default_cable_in_list(&mut custom), Ok(true));
        assert_eq!(custom.len(), 2);
        assert_eq!(custom[0].name, "Jeux");
        assert_eq!(custom[1].name, crate::identity::DEFAULT_CABLE_NAME);
    }
}
