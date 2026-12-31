//! Attaches the cables to Windows with usbip-win2's usbip.exe.

use std::env;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};

use super::win::wide;
use crate::config::Cable;
use crate::identity::PRODUCT_ID_BASE;
use crate::logf;
use crate::logging::Logger;
use crate::uac2::bus_id;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CR_SUCCESS: u32 = 0;
const CM_LOCATE_DEVNODE_NORMAL: u32 = 0;
const CM_LOCATE_DEVNODE_PHANTOM: u32 = 1;
const USBIP_UDE_DEVICE_ID: &str = r"ROOT\USBIP_WIN2\UDE";
const ERROR_SUCCESS_REBOOT_REQUIRED: i32 = 3010;

type CmLocateDevNodeWFn =
    unsafe extern "system" fn(pdn_dev_inst: *mut u32, p_device_id: *const u16, ul_flags: u32) -> u32;

fn locate_devnode_fn() -> Option<CmLocateDevNodeWFn> {
    static FN: OnceLock<Option<CmLocateDevNodeWFn>> = OnceLock::new();
    *FN.get_or_init(|| {
        let lib_name = wide("cfgmgr32.dll");
        // SAFETY: loads the standard Windows system library and resolves a documented export.
        unsafe {
            let module = LoadLibraryW(lib_name.as_ptr());
            if module.is_null() {
                return None;
            }
            let proc = GetProcAddress(module, c"CM_Locate_DevNodeW".as_ptr().cast())?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, CmLocateDevNodeWFn>(proc))
        }
    })
}

fn locate_devnode(instance_id: &str, flags: u32) -> bool {
    let Some(func) = locate_devnode_fn() else {
        return false;
    };
    let wide_id = wide(instance_id);
    let mut dev_inst: u32 = 0;
    // SAFETY: wide_id is NUL-terminated and outlives the call; dev_inst is writable.
    unsafe { func(&mut dev_inst, wide_id.as_ptr(), flags) == CR_SUCCESS }
}

/// Reports whether `instance_id` is currently connected and present in the PnP tree.
pub fn is_devnode_present(instance_id: &str) -> bool {
    locate_devnode(instance_id, CM_LOCATE_DEVNODE_NORMAL)
}

/// Reports whether `instance_id` exists in the PnP tree (connected or phantom/disconnected).
pub fn is_devnode_exists_or_phantom(instance_id: &str) -> bool {
    locate_devnode(instance_id, CM_LOCATE_DEVNODE_PHANTOM)
}

/// Waits until `instance_id` is no longer present in the PnP tree.
pub fn wait_devnode_absent(instance_id: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !is_devnode_present(instance_id) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until every cable in `cables` has a present USB PnP devnode.
/// Returns the cables still missing when `timeout` expires.
pub fn wait_cables_present(cables: &[Cable], timeout: Duration) -> Vec<Cable> {
    if cables.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + timeout;
    loop {
        let missing: Vec<Cable> = cables
            .iter()
            .filter(|c| !is_devnode_present(&cable_instance_id(c.id, &c.serial)))
            .cloned()
            .collect();
        if missing.is_empty() || Instant::now() >= deadline {
            return missing;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Outcome of attempting to restart the `usbip-win2` UDE virtual host controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResetOutcome {
    Restarted,
    RebootRequired,
    Failed(String),
}

pub fn find_usbip_executable() -> Option<PathBuf> {
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let candidate = dir.join("usbip.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let program_files = env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_default();
    let mut candidates = vec![
        program_files.join("USBip").join("usbip.exe"),
        program_files.join("usbip-win2").join("usbip.exe"),
        program_files.join("usbip").join("usbip.exe"),
    ];
    if let Some(x86) = env::var_os("ProgramFiles(x86)").filter(|v| !v.is_empty()) {
        let x86 = PathBuf::from(x86);
        candidates.push(x86.join("USBip").join("usbip.exe"));
        candidates.push(x86.join("usbip-win2").join("usbip.exe"));
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// Hides the console window of a child process.
pub fn hide_command_window(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

/// Runs a command and returns its combined standard output and error, its raw
/// exit code (if exited), and whether it succeeded (`Err` holds the exit description).
pub fn combined_output_with_code(command: &mut Command) -> (String, Option<i32>, Result<(), String>) {
    let (mut reader, writer) = match std::io::pipe() {
        Ok(pipe) => pipe,
        Err(err) => return (String::new(), None, Err(err.to_string())),
    };
    let stderr = match writer.try_clone() {
        Ok(stderr) => stderr,
        Err(err) => return (String::new(), None, Err(err.to_string())),
    };
    command.stdin(Stdio::null()).stdout(writer).stderr(stderr);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return (String::new(), None, Err(err.to_string())),
    };
    // The command's copies of the pipe's write end must close before the read
    // can reach end of file.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut output = Vec::new();
    let _ = reader.read_to_end(&mut output);
    let status = child.wait();
    let text = String::from_utf8_lossy(&output).trim().to_string();
    let (code, result) = match status {
        Ok(status) if status.success() => (status.code(), Ok(())),
        Ok(status) => {
            let c = status.code();
            let desc = match c {
                Some(code) => format!("exit status {code}"),
                None => status.to_string(),
            };
            (c, Err(desc))
        }
        Err(err) => (None, Err(err.to_string())),
    };
    (text, code, result)
}

/// Runs a command and returns its combined standard output and error, as text,
/// and whether it succeeded (`Err` holds the exit description).
pub fn combined_output(command: &mut Command) -> (String, Result<(), String>) {
    let (text, _, result) = combined_output_with_code(command);
    (text, result)
}

/// Joins multi-line output into one log line.
pub fn single_line(text: &str) -> String {
    text.replace("\r\n", " | ").replace('\n', " | ")
}

fn run_usbip(executable: &Path, logger: &Logger, arguments: &[&str]) -> Result<String, String> {
    logf!(logger, "usbip.exe {}", arguments.join(" "));
    let mut command = Command::new(executable);
    command.args(arguments);
    hide_command_window(&mut command);
    let (text, result) = combined_output(&mut command);
    if !text.is_empty() {
        logf!(logger, "usbip: {}", single_line(&text));
    }
    match result {
        Ok(()) => Ok(text),
        Err(err) => Err(format!("usbip {}: {err}", arguments.join(" "))),
    }
}

/// Reports the port number of a `usbip port` line such as "Port 01: <...>".
fn port_number(line: &str) -> Option<&str> {
    let rest = line.get(..4).filter(|p| p.eq_ignore_ascii_case("port")).map(|_| &line[4..])?;
    let digits = rest.trim_start();
    if digits.len() == rest.len() {
        return None; // at least one space after "Port"
    }
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    if end == 0 || !digits[end..].starts_with(':') {
        return None;
    }
    Some(&digits[..end])
}

/// Where usbip.exe reaches this application's USB/IP server: the host and
/// port of the LISTEN address, with a wildcard host replaced by loopback.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerTarget {
    host: String,
    port: u16,
}

impl ServerTarget {
    /// Parses a LISTEN address such as 127.0.0.1:3240
    /// The host is limited to the characters of host names and
    /// IP addresses, since the elevated broker passes it to usbip.exe.
    pub fn from_listen(listen: &str) -> Result<ServerTarget, String> {
        let invalid = || format!("invalid USB/IP listen address {listen:?}");
        let (host, port) = listen.trim().rsplit_once(':').ok_or_else(invalid)?;
        let port: u16 = port.parse().map_err(|_| invalid())?;
        let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        if !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':')) {
            return Err(invalid());
        }
        let host = match host {
            "" | "0.0.0.0" => "127.0.0.1",
            "::" => "::1",
            host => host,
        };
        Ok(ServerTarget { host: host.to_string(), port })
    }

    /// The start of the URLs `usbip port` shows for this server's devices.
    fn url_prefix(&self) -> String {
        if self.host.contains(':') {
            format!("usbip://[{}]:{}/", self.host, self.port)
        } else {
            format!("usbip://{}:{}/", self.host, self.port)
        }
    }

    /// Arguments for a usbip.exe subcommand that talks to this server.
    fn command<'a>(&'a self, port: &'a str, subcommand: &[&'a str]) -> Vec<&'a str> {
        let mut arguments = vec!["--tcp-port", port, subcommand[0], "-r", self.host.as_str()];
        arguments.extend_from_slice(&subcommand[1..]);
        arguments
    }
}

/// Returns the ports `usbip port` lists for this server's devices, with the
/// bus ID attached to each.
fn own_ports(output: &str, target: &ServerTarget) -> Vec<(String, String)> {
    let prefix = target.url_prefix();
    let mut current_port: Option<String> = None;
    let mut ports = Vec::new();
    for line in output.split('\n') {
        let trimmed = line.trim();
        if let Some(port) = port_number(trimmed) {
            current_port = Some(port.to_string());
            continue;
        }
        if let Some(start) = trimmed.find(&prefix)
            && let Some(port) = current_port.take()
        {
            let bus_id = trimmed[start + prefix.len()..].split_whitespace().next().unwrap_or("");
            ports.push((port, bus_id.to_string()));
        }
    }
    ports
}

/// What a synchronization changes.
#[derive(Debug, Default, PartialEq)]
struct SyncPlan {
    /// The ports to detach.
    detach: Vec<String>,
    /// The bus IDs to stop usbip-win2 reattaching by itself, because their
    /// cables are gone.
    stop: Vec<String>,
    /// The bus IDs to attach.
    attach: Vec<String>,
}

/// Plans a synchronization. A full one replaces every attachment; otherwise
/// cables that are already attached AND healthy stay as they are, while removed
/// ones, duplicate ports, or unhealthy (phantom/missing PnP) attachments are
/// detached and re-attached.
fn plan_sync_with_health(
    attached: &[(String, String)],
    ids: &[u32],
    healthy_ids: &[u32],
    full: bool,
) -> SyncPlan {
    let wanted: Vec<String> = ids.iter().map(|id| bus_id(*id)).collect();
    let healthy: Vec<String> = healthy_ids.iter().map(|id| bus_id(*id)).collect();
    let mut plan = SyncPlan::default();
    let mut kept: Vec<&str> = Vec::new();
    for (port, bus) in attached {
        if !full
            && wanted.contains(bus)
            && healthy.contains(bus)
            && !kept.contains(&bus.as_str())
        {
            kept.push(bus);
            continue;
        }
        plan.detach.push(port.clone());
        if !wanted.contains(bus) && !plan.stop.contains(bus) {
            plan.stop.push(bus.clone());
        }
    }
    plan.attach = wanted.into_iter().filter(|bus| !kept.contains(&bus.as_str())).collect();
    plan
}

/// Plans a synchronization treating every wanted cable as healthy.
#[cfg(test)]
fn plan_sync(attached: &[(String, String)], ids: &[u32], full: bool) -> SyncPlan {
    plan_sync_with_health(attached, ids, ids, full)
}

/// Detaches any port attached to `bus_id(id)` on `target` and stops automatic
/// reattach attempts for that bus ID before the server stops exporting it.
pub fn detach_cable_bus(id: u32, target: &ServerTarget, logger: &Logger) -> Result<(), String> {
    let Some(executable) = find_usbip_executable() else {
        return Err("usbip.exe was not found; install the driver from the main window".into());
    };
    let port_str = target.port.to_string();
    let bus = bus_id(id);
    logf!(logger, "Detaching cable bus {bus} before removing it from server");
    let attached = match run_usbip(&executable, logger, &["port"]) {
        Ok(output) => own_ports(&output, target),
        Err(err) => {
            logf!(logger, "Could not inspect USB/IP ports before detach of {bus}: {err}");
            Vec::new()
        }
    };
    let mut last_err = None;
    for (port, attached_bus) in attached {
        if attached_bus == bus {
            if let Err(err) = run_usbip(&executable, logger, &["detach", "-p", &port]) {
                logf!(logger, "Could not detach Virtual Cables port {port} ({bus}): {err}");
                last_err = Some(err);
            }
        }
    }
    if let Err(err) = run_usbip(&executable, logger, &target.command(&port_str, &["attach", "-b", &bus, "--stop"])) {
        logf!(logger, "Stop reattach for {bus} (best-effort): {err}");
    }
    match last_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Attaches exactly the cables with these IDs (bus IDs 1-<id>) to Windows and
/// detaches this server's other devices. With `full`, every cable is detached
/// and attached again, which clears attachments left from an earlier run;
/// otherwise attached cables listed in `healthy_ids` are left alone.
pub fn run_attach_helper_with_health(
    ids: &[u32],
    healthy_ids: &[u32],
    full: bool,
    target: &ServerTarget,
    logger: &Logger,
) -> Result<(), String> {
    let count = ids.len();
    let Some(executable) = find_usbip_executable() else {
        return Err("usbip.exe was not found; install the driver from the main window".into());
    };
    let kind = if full { "full" } else { "incremental" };
    logf!(logger, "Elevated Windows device synchronization ({kind}) started for {count} cable(s)");
    logf!(logger, "usbip.exe: {}", executable.display());
    let port = target.port.to_string();

    let attached = match run_usbip(&executable, logger, &["port"]) {
        Ok(output) => own_ports(&output, target),
        Err(err) => {
            logf!(logger, "Could not inspect existing USB/IP ports: {err}");
            Vec::new()
        }
    };
    let plan = plan_sync_with_health(&attached, ids, healthy_ids, full);
    for port in &plan.detach {
        if let Err(err) = run_usbip(&executable, logger, &["detach", "-p", port]) {
            logf!(logger, "Could not detach Virtual Cables port {port}: {err}");
        }
    }
    for bus_id in &plan.stop {
        if let Err(err) = run_usbip(&executable, logger, &target.command(&port, &["attach", "-b", bus_id, "--stop"])) {
            logf!(logger, "Could not stop reattaching {bus_id}: {err}");
        }
    }
    for bus_id in &plan.attach {
        // Low-latency receive completes each URB from usbip-win2's network
        // event callback instead of a per-device receive thread, so replies
        // reach Windows without a thread switch. Audio sends small URBs at a
        // high rate, which is what that mode is for. usbip-win2 releases
        // without the option reject it, so the attach is retried without it.
        let low_latency = ["attach", "-b", bus_id, "--receive-mode", "low-latency"];
        if let Err(err) = run_usbip(&executable, logger, &target.command(&port, &low_latency)) {
            logf!(logger, "Low-latency attach of {bus_id} failed ({err}); retrying with the default receive mode");
            if let Err(err) = run_usbip(&executable, logger, &target.command(&port, &["attach", "-b", bus_id])) {
                return Err(format!("attach {bus_id} failed: {err}"));
            }
        }
    }
    logf!(logger, "Windows device synchronization completed for {count} cable(s)");
    Ok(())
}

/// Attaches exactly the cables with these IDs (bus IDs 1-<id>) to Windows and
/// detaches this server's other devices.
pub fn run_attach_helper(ids: &[u32], full: bool, target: &ServerTarget, logger: &Logger) -> Result<(), String> {
    run_attach_helper_with_health(ids, ids, full, target, logger)
}

/// Validates a `usbip2_ude` root instance ID read from the registry.
fn is_valid_ude_instance_id(inst: &str) -> bool {
    let trimmed = inst.trim();
    trimmed.len() >= 6
        && trimmed.len() <= 128
        && trimmed
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ROOT\\"))
        && !trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

fn read_ude_instance_from_registry() -> Option<String> {
    let subkey = wide(r"SYSTEM\CurrentControlSet\Services\usbip2_ude\Enum");
    let value_name = wide("0");
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: reads a standard read-only HKLM REG_SZ value.
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return None;
        }
        let mut reg_type: u32 = 0;
        let mut buf = [0u16; 256];
        let mut byte_len = (buf.len() * 2) as u32;
        let status = RegQueryValueExW(
            key,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut reg_type,
            buf.as_mut_ptr().cast(),
            &mut byte_len,
        );
        RegCloseKey(key);
        if status != 0 || reg_type != REG_SZ {
            return None;
        }
        let u16_len = (byte_len as usize) / 2;
        let slice = &buf[..u16_len.min(buf.len())];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let s = String::from_utf16_lossy(&slice[..end]);
        is_valid_ude_instance_id(&s).then_some(s)
    }
}

fn run_pnputil(pnputil: &Path, args: &[&str], logger: &Logger) -> (Option<i32>, Result<(), String>) {
    logf!(logger, "pnputil.exe {}", args.join(" "));
    let mut command = Command::new(pnputil);
    command.args(args);
    hide_command_window(&mut command);
    let (text, code, result) = combined_output_with_code(&mut command);
    if !text.is_empty() {
        logf!(logger, "pnputil: {}", single_line(&text));
    }
    (code, result)
}

/// Resets the `usbip-win2` UDE virtual host controller (`ROOT\USBIP_WIN2\UDE`)
/// when its emulated root hub gets stuck and stops enumerating newly attached
/// virtual cables. Only targets `usbip-win2`, never physical USB controllers.
pub fn reset_ude_controller(_target: &ServerTarget, logger: &Logger) -> ResetOutcome {
    logf!(logger, "Resetting virtual USB host controller ({USBIP_UDE_DEVICE_ID})");
    if let Some(usbip) = find_usbip_executable() {
        if let Err(err) = run_usbip(&usbip, logger, &["detach", "--all"]) {
            logf!(logger, "Pre-reset detach --all (best-effort): {err}");
        }
        if let Err(err) = run_usbip(&usbip, logger, &["attach", "--stop-all"]) {
            logf!(logger, "Pre-reset attach --stop-all (best-effort): {err}");
        }
    }

    let pnputil = PathBuf::from(env::var("SystemRoot").unwrap_or_default())
        .join("System32")
        .join("pnputil.exe");

    let (code, res) = run_pnputil(&pnputil, &["/restart-device", "/deviceid", USBIP_UDE_DEVICE_ID], logger);
    if code == Some(ERROR_SUCCESS_REBOOT_REQUIRED) {
        return ResetOutcome::RebootRequired;
    }
    if res.is_err() {
        if let Some(inst) = read_ude_instance_from_registry() {
            logf!(logger, "Fallback reset using UDE instance ID {inst}");
            let (c2, r2) = run_pnputil(&pnputil, &["/restart-device", &inst], logger);
            if c2 == Some(ERROR_SUCCESS_REBOOT_REQUIRED) {
                return ResetOutcome::RebootRequired;
            }
            if r2.is_err() {
                let (c3, _) = run_pnputil(&pnputil, &["/disable-device", &inst], logger);
                if c3 == Some(ERROR_SUCCESS_REBOOT_REQUIRED) {
                    return ResetOutcome::RebootRequired;
                }
                std::thread::sleep(Duration::from_millis(600));
                let (c4, r4) = run_pnputil(&pnputil, &["/enable-device", &inst], logger);
                if c4 == Some(ERROR_SUCCESS_REBOOT_REQUIRED) {
                    return ResetOutcome::RebootRequired;
                }
                if let Err(err) = r4 {
                    return ResetOutcome::Failed(format!("impossible de redémarrer {inst} ({err})"));
                }
            }
        } else {
            return ResetOutcome::Failed(format!(
                "impossible de redémarrer {USBIP_UDE_DEVICE_ID} ({})",
                res.unwrap_err()
            ));
        }
    }

    if let Some(usbip) = find_usbip_executable() {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if run_usbip(&usbip, logger, &["port"]).is_ok() {
                logf!(logger, "Virtual USB host controller responded after reset");
                return ResetOutcome::Restarted;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        logf!(logger, "Warning: usbip.exe port did not respond within 5 s after controller reset");
    }
    ResetOutcome::Restarted
}

/// The Windows instance ID of a cable's USB device, which its USB vendor ID,
/// product ID and serial number make up.
pub fn cable_instance_id(id: u32, serial: &str) -> String {
    format!("USB\\VID_FFFF&PID_{:04X}\\{serial}", PRODUCT_ID_BASE + id)
}

/// Removes a removed cable's phantom devices from Windows: its USB device and,
/// with it, the audio device and Windows Sound endpoints beneath it. Never
/// invokes `pnputil /remove-device` while the USB devnode is still present, as
/// issuing Query-and-Remove on a live child can stall the `usbip2_ude` root hub.
pub fn remove_cable_device(id: u32, serial: &str, logger: &Logger) -> Result<(), String> {
    let instance = cable_instance_id(id, serial);
    if !wait_devnode_absent(&instance, Duration::from_secs(4)) {
        logf!(
            logger,
            "Skipping pnputil /remove-device for {instance}: device is still present on the USB bus"
        );
        return Ok(());
    }
    if !is_devnode_exists_or_phantom(&instance) {
        logf!(logger, "Device {instance} already absent from PnP; skipping pnputil removal");
        return Ok(());
    }
    let pnputil = PathBuf::from(env::var("SystemRoot").unwrap_or_default()).join("System32").join("pnputil.exe");
    logf!(logger, "pnputil.exe /remove-device {instance} /subtree");
    let mut command = Command::new(&pnputil);
    command.args(["/remove-device", &instance, "/subtree"]);
    hide_command_window(&mut command);
    let (text, result) = combined_output(&mut command);
    if !text.is_empty() {
        logf!(logger, "pnputil: {}", single_line(&text));
    }
    result.map_err(|err| format!("pnputil /remove-device {instance}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_own_ports_in_usbip_port_output() {
        let output = "Imported USB devices\r\n====================\r\nPort 01: <Port in Use> at Full Speed(12Mbps)\r\n       unknown vendor : unknown product (ffff:ca01)\r\n       ?-? -> usbip://127.0.0.1:3240/1-1\r\nport 02: <Port in Use> at Full Speed(12Mbps)\r\n       ?-? -> usbip://192.168.1.5:3240/1-1\r\nPORT   3: <Port in Use>\r\n       ?-? -> usbip://127.0.0.1:3240/1-2\r\nPort 04: <Port in Use>\r\n       ?-? -> usbip://127.0.0.1:4000/1-3\r\n";
        let port = |port: &str, bus: &str| (port.to_string(), bus.to_string());
        let default = ServerTarget::from_listen("127.0.0.1:3240").unwrap();
        assert_eq!(own_ports(output, &default), [port("01", "1-1"), port("3", "1-2")]);
        let other_port = ServerTarget::from_listen("0.0.0.0:4000").unwrap();
        assert_eq!(own_ports(output, &other_port), [port("04", "1-3")]);
    }

    #[test]
    fn server_targets_follow_the_listen_address() {
        let target = |listen: &str| ServerTarget::from_listen(listen).map(|t| (t.host, t.port));
        assert_eq!(target("127.0.0.1:3240"), Ok(("127.0.0.1".into(), 3240)));
        assert_eq!(target("0.0.0.0:4000"), Ok(("127.0.0.1".into(), 4000)), "wildcard means loopback");
        assert_eq!(target(":5000"), Ok(("127.0.0.1".into(), 5000)));
        assert_eq!(target("[::]:3240"), Ok(("::1".into(), 3240)));
        assert_eq!(target("[::1]:3240"), Ok(("::1".into(), 3240)));
        assert_eq!(target("my-pc.local:3240"), Ok(("my-pc.local".into(), 3240)));
        for bad in ["127.0.0.1", "127.0.0.1:x", "127.0.0.1:70000", "a b:3240", "a\"b:3240", "-x&y:3240"] {
            assert!(ServerTarget::from_listen(bad).is_err(), "{bad:?}");
        }
        assert_eq!(ServerTarget::from_listen("[::1]:3240").unwrap().url_prefix(), "usbip://[::1]:3240/");
        let target = ServerTarget::from_listen("0.0.0.0:4000").unwrap();
        assert_eq!(
            target.command("4000", &["attach", "-b", "1-2"]),
            ["--tcp-port", "4000", "attach", "-r", "127.0.0.1", "-b", "1-2"]
        );
    }

    #[test]
    fn sync_plans_change_only_what_differs() {
        let port = |port: &str, bus: &str| (port.to_string(), bus.to_string());
        let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let plan = |detach: &[&str], stop: &[&str], attach: &[&str]| SyncPlan {
            detach: strings(detach),
            stop: strings(stop),
            attach: strings(attach),
        };
        let attached = [port("1", "1-1"), port("2", "1-2"), port("3", "1-1")];

        // Cable 2 removed, cable 4 added; 1 stays, and its second port goes.
        assert_eq!(plan_sync(&attached, &[1, 4], false), plan(&["2", "3"], &["1-2"], &["1-4"]));
        // Nothing changed: nothing to do.
        assert_eq!(plan_sync(&attached[..2], &[1, 2], false), plan(&[], &[], &[]));
        // A full synchronization replaces everything.
        assert_eq!(plan_sync(&attached, &[1, 4], true), plan(&["1", "2", "3"], &["1-2"], &["1-1", "1-4"]));
        // No cables: everything is detached and stays detached.
        assert_eq!(plan_sync(&attached, &[], false), plan(&["1", "2", "3"], &["1-1", "1-2"], &[]));
    }

    #[test]
    fn sync_plans_reattach_unhealthy_cables_while_keeping_healthy_ones() {
        let port = |port: &str, bus: &str| (port.to_string(), bus.to_string());
        let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let plan = |detach: &[&str], stop: &[&str], attach: &[&str]| SyncPlan {
            detach: strings(detach),
            stop: strings(stop),
            attach: strings(attach),
        };
        let attached = [port("1", "1-1"), port("2", "1-2")];
        // Cable 1 is healthy (present in PnP), cable 2 is phantom/missing PnP.
        assert_eq!(plan_sync_with_health(&attached, &[1, 2], &[1], false), plan(&["2"], &[], &["1-2"]));
        // Neither cable is healthy: both are detached and reattached without --stop.
        assert_eq!(plan_sync_with_health(&attached, &[1, 2], &[], false), plan(&["1", "2"], &[], &["1-1", "1-2"]));
    }

    #[test]
    fn validates_ude_instance_ids() {
        assert!(is_valid_ude_instance_id(r"ROOT\USB\0001"));
        assert!(is_valid_ude_instance_id(r"root\usb\0002"));
        for bad in ["", "ROOT\\", r"USB\VID_FFFF&PID_CC01\1234", "ROOT\\USB 0001", "ROOT\\USB\n0001", "PCI\\VEN_1022"] {
            assert!(!is_valid_ude_instance_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn cable_instance_ids() {
        assert_eq!(cable_instance_id(1, "8F3A2C1D"), "USB\\VID_FFFF&PID_CC01\\8F3A2C1D");
        assert_eq!(cable_instance_id(255, "VCABLE-255"), "USB\\VID_FFFF&PID_CCFF\\VCABLE-255");
    }

    #[test]
    fn port_line_syntax() {
        assert_eq!(port_number("Port 01: x"), Some("01"));
        assert_eq!(port_number("port\t7:"), Some("7"));
        assert_eq!(port_number("Port01: x"), None);
        assert_eq!(port_number("Port 01 x"), None);
        assert_eq!(port_number("Portal 1:"), None);
    }

    #[test]
    fn combined_output_captures_both_streams() {
        let mut command = Command::new("cmd");
        command.args(["/C", "echo out & echo err 1>&2 & exit 3"]);
        hide_command_window(&mut command);
        let (text, result) = combined_output(&mut command);
        assert!(text.contains("out") && text.contains("err"), "{text:?}");
        assert_eq!(result, Err("exit status 3".into()));
    }
}
