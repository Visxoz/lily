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
            Common::COMDLG_FILTERSPEC, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
            FileSaveDialog, IFileDialog, SIGDN_FILESYSPATH,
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
    /// A file to write, named this at first: a PNG picture by its
    /// extension, else JSON.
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
                Pick::Folder | Pick::Open | Pick::Csv => &FileOpenDialog,
            };
            // Before the dialog, so it outlives it.
            let filter_name: HSTRING;
            let dialog: IFileDialog = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut options = dialog.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
            if let Pick::Folder = kind {
                options |= FOS_PICKFOLDERS;
            } else {
                let (name, spec, extension) = match &kind {
                    Pick::Save(file) if file.ends_with(".png") => {
                        (tr!("PNG picture"), w!("*.png"), w!("png"))
                    }
                    Pick::Csv => ("CSV", w!("*.csv"), w!("csv")),
                    _ => ("JSON", w!("*.json"), w!("json")),
                };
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
            let name = dialog
                .GetResult()
                .ok()?
                .GetDisplayName(SIGDN_FILESYSPATH)
                .ok()?;
            let path = name.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(name.0 as *const _));
            path
        })();
        CoUninitialize();
        picked
    }
}
