//! Constantes d'identité DFW Audio Router pour les câbles virtuels USB Audio 2.0.

use std::path::Path;

pub const APP_FOLDER: &str = "DFWAudioRouter";
pub const CONFIG_FILE: &str = "virtual-cables.toml";
pub const LOG_FILE: &str = "dfw-virtual-cables.log";

pub const SERVICE_NAME: &str = "DFWVirtualCables";
pub const SERVICE_DISPLAY_NAME: &str = "DFW Audio Router — Câbles virtuels";
pub const SERVICE_DESCRIPTION: &str =
    "Câbles audio virtuels USB Audio Class 2.0 pour DFW Audio Router (via USB/IP).";
pub const SERVICE_FOLDER: &str = "DFW Audio Router";
pub const SERVICE_EXE: &str = "dfw-audio.exe";

pub const PIPE_NAME: &str = r"\\.\pipe\DFWVirtualCables";
pub const MANUFACTURER: &str = "DFW Audio Router";
pub const PRODUCT_ID_BASE: u32 = 0xCC00;
pub const DEFAULT_LISTEN: &str = "127.0.0.1:3241";
pub const DEFAULT_CABLE_NAME: &str = "DFW Audio";
pub const CLI_PREFIX: &str = "vc-";

pub fn attach_broker_args(address: &str, token: &str, listen: &str) -> String {
    format!(
        "--{CLI_PREFIX}attach-broker --{CLI_PREFIX}broker-address {address} --{CLI_PREFIX}broker-token {token} --{CLI_PREFIX}listen \"{listen}\""
    )
}

pub fn service_flag() -> String {
    format!("--{CLI_PREFIX}service")
}

pub fn install_service_args(config_path: &Path) -> String {
    format!("--{CLI_PREFIX}install-service \"{}\"", config_path.display())
}

pub fn uninstall_service_flag() -> String {
    format!("--{CLI_PREFIX}uninstall-service")
}

pub fn setup_default_flag() -> String {
    format!("--{CLI_PREFIX}setup-default")
}
