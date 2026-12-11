//! Windows integration: the tray icon, global hotkeys, media overlay, single
//! instance, jump list, file dialogs, network changes and DPAPI-encrypted storage.

pub mod file_dialog;
pub mod hotkeys;
pub mod jump_list;
pub mod media_controls;
pub mod media_foundation;
pub mod network;
pub mod romanise;
pub mod secret;
pub mod single_instance;
pub mod tray;
pub use tray::wide;

use std::{
    ffi::{CStr, OsStr},
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
};

use windows_sys::{
    Win32::{
        Graphics::Dwm::DwmGetColorizationColor,
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Memory::{HeapOptimizeResources, HeapSetInformation},
            Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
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

/// `name` from a System32 library, looked up at run time so a Windows or
/// edition without it still starts; the library is never freed.
///
/// # Safety
/// `library` must be null-terminated, and `F` the function's own signature.
pub unsafe fn system_function<F: Copy>(library: *const u16, name: &CStr) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: the caller vouches for `library`; only System32 is searched, so
    // nothing beside the exe can stand in.
    let module = unsafe { LoadLibraryExW(library, null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `name` is null-terminated and `module` is loaded.
    let found = unsafe { GetProcAddress(module, name.as_ptr().cast()) }?;
    // SAFETY: the caller vouches for the signature; both are function pointers.
    Some(unsafe { std::mem::transmute_copy(&found) })
}

/// Whether Windows' apps are in light mode, light where it isn't set, as
/// Windows itself takes it.
pub fn apps_light() -> bool {
    windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|key| key.get_u32("AppsUseLightTheme"))
        != Ok(0)
}

/// Windows' accent colour as `0xRRGGBB`, or none should DWM not say.
pub fn accent_colour() -> Option<u32> {
    let (mut colour, mut opaque) = (0u32, 0);
    // SAFETY: both point at locals that outlive the call.
    let hr = unsafe { DwmGetColorizationColor(&mut colour, &mut opaque) };
    // DWM hands back 0xAARRGGBB; the alpha is only its glass blend.
    (hr >= 0).then_some(colour & 0xff_ffff)
}

/// Whether Windows' Battery Saver is currently on.
pub fn battery_saver() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: `status` is valid for writes and outlives the call.
    unsafe { GetSystemPowerStatus(&mut status) != 0 && status.SystemStatusFlag == 1 }
}

// Decommits free SegmentHeap spans across Rust, Skia, and QuickJS heaps.
pub fn trim_heap() {
    #[repr(C)]
    #[allow(dead_code)]
    struct HeapOptimizeResourcesInformation {
        version: u32,
        flags: u32,
    }
    let info = HeapOptimizeResourcesInformation {
        version: 1,
        flags: 0,
    };
    // SAFETY: null heap optimizes all process heaps and info lives through the call.
    unsafe {
        HeapSetInformation(
            null_mut(),
            HeapOptimizeResources,
            (&raw const info).cast(),
            size_of::<HeapOptimizeResourcesInformation>(),
        );
    }
}
