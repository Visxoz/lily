//! Windows integration: the tray icon, media overlay, single instance, jump
//! list, file dialogs, network changes and DPAPI-encrypted storage.

pub mod file_dialog;
pub mod jump_list;
pub mod media_controls;
pub mod network;
pub mod secret;
pub mod single_instance;
pub mod tray;

use std::{ffi::OsStr, os::windows::ffi::OsStrExt, path::Path, ptr::null};

use windows_sys::{
    Win32::{
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        },
        UI::{
            Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::w,
};

/// Opens a checked web link, or one of the app's folders. Never anything
/// from outside, as the shell runs whatever it's given.
pub fn shell_open(target: &OsStr) {
    let wide = |s: &OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let target = wide(target);
    // Else what starts holds the app's folder as its working directory.
    let dir = std::env::var_os("SystemRoot")
        .map(|root| wide(Path::new(&root).join("System32").as_os_str()));
    // Its own thread, as the shell can wait on what it starts.
    std::thread::spawn(move || {
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            // For threads without a message loop, as this one.
            fMask: SEE_MASK_NOASYNC,
            lpVerb: w!("open"),
            lpFile: target.as_ptr(),
            lpDirectory: dir.as_ref().map_or(null(), |d| d.as_ptr()),
            nShow: SW_SHOWNORMAL,
            ..Default::default()
        };
        let com = (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32;
        // SAFETY: COM is set up around the call, as ShellExecuteEx asks, and
        // taken down only if that succeeded; `info` and its strings outlive it.
        let error = unsafe {
            let started = CoInitializeEx(null(), com) >= 0;
            let error = (ShellExecuteExW(&mut info) == 0).then(std::io::Error::last_os_error);
            if started {
                CoUninitialize();
            }
            error
        };
        if let Some(e) = error {
            log::warn!("the shell could not open it: {e}");
        }
    });
}

/// Whether Windows' apps are in light mode, light where it isn't set, as
/// Windows itself takes it.
pub fn apps_light() -> bool {
    windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|key| key.get_u32("AppsUseLightTheme"))
        != Ok(0)
}
