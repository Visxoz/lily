//! Hears Windows say the internet is back, for a song stopped offline.

use std::{
    ffi::c_void,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::Notify;
use windows_sys::{
    Win32::{
        Foundation::{HANDLE, NO_ERROR, WIN32_ERROR},
        NetworkManagement::IpHelper::{
            CancelMibChangeNotify2, PNETWORK_CONNECTIVITY_HINT_CHANGE_CALLBACK,
        },
        Networking::WinSock::{
            NL_NETWORK_CONNECTIVITY_HINT, NL_NETWORK_CONNECTIVITY_LEVEL_HINT,
            NetworkConnectivityLevelHintInternetAccess,
        },
        System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    s, w,
};

/// `NotifyNetworkConnectivityHintChange`, looked up, as importing it would
/// stop the app starting before Windows 10 2004.
type NotifyHintChange = unsafe extern "system" fn(
    PNETWORK_CONNECTIVITY_HINT_CHANGE_CALLBACK,
    *const c_void,
    bool,
    *mut HANDLE,
) -> WIN32_ERROR;

#[derive(Default)]
struct Context {
    back: Notify,
    /// So a change while still online, such as a VPN coming up, says nothing.
    offline: AtomicBool,
}

/// Registered for Windows' network changes until dropped.
pub struct Online {
    handle: HANDLE,
    /// On the heap, so its address holds as `Online` moves.
    context: Arc<Context>,
}

// SAFETY: the registration may be cancelled from any thread.
unsafe impl Send for Online {}

impl Online {
    /// Listens from now on, or `None` where Windows can't say.
    pub fn watch() -> Option<Self> {
        let notify = notify_hint_change()?;
        let context = Arc::new(Context::default());
        let mut handle = std::ptr::null_mut();
        // SAFETY: `context` outlives the registration, which `Drop` cancels
        // before letting it go; the out pointer is to a live local.
        let error = unsafe {
            notify(
                Some(changed),
                Arc::as_ptr(&context).cast(),
                // The first callback says where things stand, setting `offline`.
                true,
                &mut handle,
            )
        };
        if error != NO_ERROR {
            log::warn!("could not watch the network: error {error}");
            return None;
        }
        Some(Self { handle, context })
    }

    /// Waits for the internet, then stops listening.
    pub async fn back(self) {
        self.context.back.notified().await;
    }
}

impl Drop for Online {
    fn drop(&mut self) {
        // SAFETY: `watch`'s handle, cancelled only here; success waits out a
        // running callback, so none reads `context` after.
        let error = unsafe { CancelMibChangeNotify2(self.handle) };
        if error != NO_ERROR {
            // Still registered, so callbacks may yet read it.
            std::mem::forget(Arc::clone(&self.context));
            log::warn!("could not stop watching the network: error {error}");
        }
    }
}

unsafe extern "system" fn changed(context: *const c_void, hint: NL_NETWORK_CONNECTIVITY_HINT) {
    // SAFETY: the `Context` `watch` registered, alive until cancelled.
    let context = unsafe { &*context.cast::<Context>() };
    if came_back(&context.offline, hint.ConnectivityLevel) {
        context.back.notify_one();
    }
}

/// Whether `level` has the internet after it was seen without.
fn came_back(offline: &AtomicBool, level: NL_NETWORK_CONNECTIVITY_LEVEL_HINT) -> bool {
    let online = level == NetworkConnectivityLevelHintInternetAccess;
    offline.swap(!online, Ordering::Relaxed) && online
}

fn notify_hint_change() -> Option<NotifyHintChange> {
    static FOUND: OnceLock<Option<NotifyHintChange>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY: a null-terminated literal, from System32 only; never freed.
        let module = unsafe {
            LoadLibraryExW(
                w!("iphlpapi.dll"),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return None;
        }
        // SAFETY: a null-terminated literal, and `module` is loaded.
        let found = unsafe { GetProcAddress(module, s!("NotifyNetworkConnectivityHintChange")) }?;
        // SAFETY: Windows' own signature for it; both are function pointers.
        Some(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, NotifyHintChange>(found)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Networking::WinSock::{
        NetworkConnectivityLevelHintConstrainedInternetAccess, NetworkConnectivityLevelHintNone,
    };

    #[test]
    fn tells_only_the_internet_coming_back() {
        let offline = AtomicBool::new(false);
        let online = NetworkConnectivityLevelHintInternetAccess;
        assert!(
            !came_back(&offline, online),
            "still the network it stopped on"
        );
        assert!(!came_back(&offline, online), "a change while online");
        assert!(!came_back(&offline, NetworkConnectivityLevelHintNone));
        assert!(!came_back(
            &offline,
            NetworkConnectivityLevelHintConstrainedInternetAccess
        ));
        assert!(came_back(&offline, online));
        assert!(!came_back(&offline, online), "once");
    }
}
