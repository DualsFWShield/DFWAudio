//! Windows integration.

pub(crate) mod attach;
pub(crate) mod broker;
pub(crate) mod control;
pub(crate) mod download;
pub(crate) mod priority;
pub(crate) mod remote;
pub(crate) mod service;
pub(crate) mod win;

pub use broker::run_attach_broker;
pub use priority::{enter_audio_thread, raise_process_priority};
pub use service::{install_service, run_service, uninstall_service};
