use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use std::ffi::c_void;
#[cfg(target_os = "windows")]
use std::sync::mpsc::{self, Receiver, SyncSender};

#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::{HANDLE, NO_ERROR};
#[cfg(target_os = "windows")]
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, MibInitialNotification,
    NotifyIpInterfaceChange,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

pub const DEFAULT_NETWORK_CHANGE_DEBOUNCE: Duration = Duration::from_millis(1_500);

/// Coalesces bursts of OS interface/route change callbacks into a single signal
/// separated by at least `min_interval`.
#[derive(Debug)]
pub struct NetworkChangeDebouncer {
    min_interval: Duration,
    last_emitted: Option<Instant>,
}

impl Default for NetworkChangeDebouncer {
    fn default() -> Self {
        Self::new(DEFAULT_NETWORK_CHANGE_DEBOUNCE)
    }
}

impl NetworkChangeDebouncer {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emitted: None,
        }
    }

    pub fn should_emit(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_emitted
            && now.saturating_duration_since(prev) < self.min_interval
        {
            return false;
        }
        self.last_emitted = Some(now);
        true
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn ip_interface_change_cb(
    caller_context: *const c_void,
    _row: *const MIB_IPINTERFACE_ROW,
    notification_type: MIB_NOTIFICATION_TYPE,
) {
    if notification_type == MibInitialNotification || caller_context.is_null() {
        return;
    }
    // Safety: `ctx_ptr` remains valid until `CancelMibChangeNotify2` returns in `stop()`.
    let tx = unsafe { &*(caller_context as *const SyncSender<()>) };
    let _ = tx.try_send(());
}

/// Watches Windows IP interface changes via `NotifyIpInterfaceChange` without polling.
#[cfg(target_os = "windows")]
pub struct WindowsNetworkChangeWatcher {
    notify_handle: HANDLE,
    ctx_ptr: *mut SyncSender<()>,
}

#[cfg(target_os = "windows")]
// Safety: `notify_handle` and `ctx_ptr` are only synchronized through `CancelMibChangeNotify2`
// and never aliased across threads after `stop()`.
unsafe impl Send for WindowsNetworkChangeWatcher {}

#[cfg(target_os = "windows")]
impl WindowsNetworkChangeWatcher {
    pub fn start() -> Result<(Self, Receiver<()>), String> {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let ctx_ptr = Box::into_raw(Box::new(tx));
        let mut notify_handle: HANDLE = std::ptr::null_mut();

        let status = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(ip_interface_change_cb),
                ctx_ptr as *const c_void,
                0,
                &mut notify_handle,
            )
        };
        if status != NO_ERROR || notify_handle.is_null() {
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            return Err(format!(
                "NotifyIpInterfaceChange failed with Win32 error {status}"
            ));
        }

        Ok((
            Self {
                notify_handle,
                ctx_ptr,
            },
            rx,
        ))
    }

    pub fn stop(&mut self) {
        // CancelMibChangeNotify2 blocks until any in-flight OS callback finishes before we
        // reclaim `ctx_ptr`.
        if !self.notify_handle.is_null() {
            unsafe {
                let _ = CancelMibChangeNotify2(self.notify_handle);
            }
            self.notify_handle = std::ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            unsafe {
                drop(Box::from_raw(self.ctx_ptr));
            }
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsNetworkChangeWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debouncer_coalesces_bursts_and_allows_events_after_interval() {
        let mut debouncer = NetworkChangeDebouncer::new(Duration::from_millis(1_500));
        let t0 = Instant::now();
        assert!(debouncer.should_emit(t0));
        assert!(!debouncer.should_emit(t0 + Duration::from_millis(200)));
        assert!(!debouncer.should_emit(t0 + Duration::from_millis(1_499)));
        assert!(debouncer.should_emit(t0 + Duration::from_millis(1_500)));
        assert!(!debouncer.should_emit(t0 + Duration::from_millis(2_000)));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_network_watcher_starts_and_stops_cleanly() {
        let (mut watcher, rx) = WindowsNetworkChangeWatcher::start().expect("start watcher");
        watcher.stop();
        drop(watcher);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    }
}
