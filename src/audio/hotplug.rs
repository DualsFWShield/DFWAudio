//! Surveillance hotplug des périphériques audio via `IMMNotificationClient`.
//! Zéro sondage périodique : le thread COM dort jusqu'à un événement Windows réel
//! (branchement, débranchement, changement de sortie par défaut) et réveille l'UI
//! une seule fois.

use super::ComGuard;
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::{implement, PCWSTR};
use windows::Win32::Media::Audio::{
    EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    MMDeviceEnumerator, DEVICE_STATE, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::Foundation::PROPERTYKEY;

#[derive(Clone, Debug)]
pub enum HotplugEvent {
    DeviceStateChanged { id: String, active: bool },
    DeviceAdded(String),
    DeviceRemoved(String),
    DefaultChanged,
}

fn pcwstr_to_string(p: &PCWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { p.to_string() }.unwrap_or_default()
}

#[implement(IMMNotificationClient)]
struct NotificationClient {
    tx: Sender<HotplugEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl NotificationClient {
    fn emit(&self, ev: HotplugEvent) {
        let _ = self.tx.send(ev);
        (self.wake)();
    }
}

impl IMMNotificationClient_Impl for NotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        let id = pcwstr_to_string(pwstrdeviceid);
        let active = dwnewstate == DEVICE_STATE_ACTIVE;
        self.emit(HotplugEvent::DeviceStateChanged { id, active });
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.emit(HotplugEvent::DeviceAdded(pcwstr_to_string(pwstrdeviceid)));
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.emit(HotplugEvent::DeviceRemoved(pcwstr_to_string(pwstrdeviceid)));
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        _flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.emit(HotplugEvent::DefaultChanged);
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

pub struct HotplugWatcher {
    rx: Receiver<HotplugEvent>,
    stop_tx: Sender<()>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl HotplugWatcher {
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = unbounded();
        let (stop_tx, stop_rx) = unbounded();
        let join = thread::Builder::new()
            .name("dfw-hotplug".into())
            .spawn(move || {
                let _com = ComGuard::new();
                let Ok(enumerator) = (unsafe {
                    CoCreateInstance::<_, IMMDeviceEnumerator>(
                        &MMDeviceEnumerator,
                        None,
                        CLSCTX_ALL,
                    )
                }) else {
                    return;
                };
                let client: IMMNotificationClient = NotificationClient { tx, wake }.into();
                let registered =
                    unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_ok();
                loop {
                    match stop_rx.recv_timeout(Duration::from_secs(60)) {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
                if registered {
                    unsafe {
                        let _ = enumerator.UnregisterEndpointNotificationCallback(&client);
                    }
                }
            })
            .ok();
        Self {
            rx,
            stop_tx,
            join: Mutex::new(join),
        }
    }

    pub fn try_recv(&self) -> Option<HotplugEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for HotplugWatcher {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(join) = self.join.lock().take() {
            let _ = join.join();
        }
    }
}
