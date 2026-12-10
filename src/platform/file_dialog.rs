//! Windows' file dialogs: music folders, settings backups, lyric cards and
//! playlists to import.

use std::path::PathBuf;

use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
        },
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS,
            FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IShellItem,
            SIGDN_FILESYSPATH,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

use crate::i18n::tr;

pub enum Pick {
    Folder,
    /// A JSON file to read.
    Open,
    /// A CSV file to read.
    Csv,
    /// One or more JSON files (listening history exports).
    JsonFiles,
    /// One or more audio files to upload.
    AudioFiles,
    /// A file to write, named this at first: PNG or MP4 by extension, else JSON.
    Save(String),
}

/// On a thread of its own, as the dialog runs its own message loop; owned by
/// `owner` to stay in front of it. `done` gets `None` on a cancel.
pub fn pick(owner: isize, kind: Pick, done: impl FnOnce(Option<PathBuf>) + Send + 'static) {
    std::thread::Builder::new()
        .name("file-dialog".into())
        .spawn(move || done(show(HWND(owner as *mut _), kind)))
        .expect("file dialog thread spawns");
}

/// Like `pick`, allowing multiple files via `FOS_ALLOWMULTISELECT`; empty on cancel.
pub fn pick_many(owner: isize, kind: Pick, done: impl FnOnce(Vec<PathBuf>) + Send + 'static) {
    std::thread::Builder::new()
        .name("file-dialog".into())
        .spawn(move || done(show_many(HWND(owner as *mut _), kind)))
        .expect("file dialog thread spawns");
}

fn filter_for(kind: &Pick) -> (&'static str, PCWSTR, PCWSTR) {
    match kind {
        Pick::Save(file) if file.ends_with(".png") => (tr!("PNG picture"), w!("*.png"), w!("png")),
        Pick::Save(file) if file.ends_with(".mp4") => (tr!("MP4 video"), w!("*.mp4"), w!("mp4")),
        Pick::Csv => ("CSV", w!("*.csv"), w!("csv")),
        Pick::AudioFiles => (
            tr!("Audio files"),
            w!("*.mp3;*.m4a;*.wma;*.flac;*.ogg"),
            w!("mp3"),
        ),
        Pick::Folder | Pick::Open | Pick::JsonFiles | Pick::Save(_) => {
            ("JSON", w!("*.json"), w!("json"))
        }
    }
}

/// Reads the filesystem path out of `item` and frees the COM string once.
/// Safety: must be called on a thread where COM is initialised.
unsafe fn item_path(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: `item` is a live COM object on an initialised thread; the display name
    // is copied into a `PathBuf` before being freed once with `CoTaskMemFree`.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}

fn show(owner: HWND, kind: Pick) -> Option<PathBuf> {
    // SAFETY: COM is up on this thread for the dialog's life, and the dialog
    // and its result are released before it shuts down. The filter's strings
    // outlive the dialog, and the path is copied out before its string is freed, once.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .ok()?;
        let picked = (|| {
            let class = match kind {
                Pick::Save(_) => &FileSaveDialog,
                Pick::Folder | Pick::Open | Pick::Csv | Pick::JsonFiles | Pick::AudioFiles => {
                    &FileOpenDialog
                }
            };
            // Before the dialog, so it outlives it.
            let filter_name: HSTRING;
            let dialog: IFileDialog = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut options = dialog.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
            if let Pick::Folder = kind {
                options |= FOS_PICKFOLDERS;
            } else {
                let (name, spec, extension) = filter_for(&kind);
                filter_name = HSTRING::from(name);
                let filter = COMDLG_FILTERSPEC {
                    pszName: PCWSTR(filter_name.as_ptr()),
                    pszSpec: spec,
                };
                dialog.SetFileTypes(&[filter]).ok()?;
                dialog.SetDefaultExtension(extension).ok()?;
            }
            if let Pick::Save(name) = &kind {
                dialog.SetFileName(&HSTRING::from(name.as_str())).ok()?;
            }
            dialog.SetOptions(options).ok()?;
            // Cancelling answers with an error.
            dialog.Show(Some(owner)).ok()?;
            let item = dialog.GetResult().ok()?;
            item_path(&item)
        })();
        CoUninitialize();
        picked
    }
}

fn show_many(owner: HWND, kind: Pick) -> Vec<PathBuf> {
    // SAFETY: COM is initialised for the dialog's lifetime and released after every
    // shell interface (`IFileOpenDialog`, `IShellItemArray`, `IShellItem`) drops.
    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .is_err()
        {
            return Vec::new();
        }
        let picked = (|| -> Option<Vec<PathBuf>> {
            // Before the dialog, so it outlives it.
            let filter_name: HSTRING;
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut options =
                dialog.GetOptions().ok()? | FOS_FORCEFILESYSTEM | FOS_ALLOWMULTISELECT;
            if matches!(kind, Pick::Folder) {
                options |= FOS_PICKFOLDERS;
            } else {
                let (name, spec, extension) = filter_for(&kind);
                filter_name = HSTRING::from(name);
                let filter = COMDLG_FILTERSPEC {
                    pszName: PCWSTR(filter_name.as_ptr()),
                    pszSpec: spec,
                };
                dialog.SetFileTypes(&[filter]).ok()?;
                dialog.SetDefaultExtension(extension).ok()?;
            }
            dialog.SetOptions(options).ok()?;
            // Cancelling answers with an error.
            dialog.Show(Some(owner)).ok()?;
            let results = dialog.GetResults().ok()?;
            let count = results.GetCount().ok()?;
            let mut paths = Vec::with_capacity(count as usize);
            for i in 0..count {
                if let Ok(item) = results.GetItemAt(i)
                    && let Some(path) = item_path(&item)
                {
                    paths.push(path);
                }
            }
            Some(paths)
        })()
        .unwrap_or_default();
        CoUninitialize();
        picked
    }
}
