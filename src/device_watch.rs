//! Windows Core Audio endpoint notifications for the tray microphone list.
//!
//! The callback only forwards a signal: Windows forbids blocking or enumerating
//! devices inside IMMNotificationClient methods. A worker thread coalesces bursts
//! and the main loop re-reads the input list outside the callback.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;
use tracing::{info, warn};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::core::{GUID, PCWSTR, Result, implement};

/// Windows raises several notifications for one plug or service start.
const COALESCE: Duration = Duration::from_millis(300);
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(2);

/// PKEY_Device_FriendlyName, the name shown in the menu.
const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

#[implement(IMMNotificationClient)]
struct EndpointListener {
    changed: Sender<()>,
}

impl EndpointListener {
    fn signal(&self) {
        let _ = self.changed.send(());
    }
}

impl IMMNotificationClient_Impl for EndpointListener_Impl {
    fn OnDeviceStateChanged(&self, _device: &PCWSTR, _state: DEVICE_STATE) -> Result<()> {
        self.signal();
        Ok(())
    }

    fn OnDeviceAdded(&self, _device: &PCWSTR) -> Result<()> {
        self.signal();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device: &PCWSTR) -> Result<()> {
        self.signal();
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, _role: ERole, _device: &PCWSTR) -> Result<()> {
        if flow != eRender {
            self.signal();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _device: &PCWSTR, key: &PROPERTYKEY) -> Result<()> {
        if *key == FRIENDLY_NAME {
            self.signal();
        }
        Ok(())
    }
}

/// Registers for endpoint changes and returns one coalesced signal per burst.
///
/// Call before the first enumeration so a device that appears in between is
/// still reported. Returns `None` when registration fails; the list then stays
/// as read at startup.
pub(crate) fn start() -> Option<Receiver<()>> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (out_tx, out_rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("scribetray-device-watch".to_owned())
        .spawn(move || {
            let (raw_tx, raw_rx) = mpsc::channel();
            // The enumerator and listener must stay alive for the process lifetime.
            let registration = register(raw_tx);
            let _keep = match registration {
                Ok(keep) => {
                    let _ = ready_tx.send(Ok(()));
                    keep
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            coalesce(&raw_rx, &out_tx);
        });
    if let Err(error) = spawned {
        warn!("could not start the device watcher: {error}");
        return None;
    }
    match ready_rx.recv_timeout(REGISTRATION_TIMEOUT) {
        Ok(Ok(())) => {
            info!("watching audio endpoint changes");
            Some(out_rx)
        }
        Ok(Err(error)) => {
            warn!("could not watch audio endpoint changes: {error}");
            None
        }
        Err(_) => {
            warn!("audio endpoint watcher did not register in time");
            None
        }
    }
}

fn register(changed: Sender<()>) -> Result<(IMMDeviceEnumerator, IMMNotificationClient)> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let listener: IMMNotificationClient = EndpointListener { changed }.into();
        enumerator.RegisterEndpointNotificationCallback(&listener)?;
        Ok((enumerator, listener))
    }
}

fn coalesce(raw: &Receiver<()>, out: &Sender<()>) {
    while raw.recv().is_ok() {
        loop {
            match raw.recv_timeout(COALESCE) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if out.send(()).is_err() {
            return;
        }
    }
}

