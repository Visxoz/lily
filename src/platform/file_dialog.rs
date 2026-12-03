//! Windows' file dialogs, for adding a folder of music and for backing the
//! settings up to a file and restoring them from one.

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
    core::{HSTRING, w},
};

pub enum Pick {
    Folder,
    /// A JSON file to read.
    Open,
    /// A JSON file to write, suggesting this name.
    Save(&'static str),
}

/// Asks on a thread of its own, as the dialog runs its own message loop,
/// owned by the window `owner` so it stays in front of it. `done` gets the
/// path, or `None` should the dialog be cancelled.
pub fn pick(owner: isize, kind: Pick, done: impl FnOnce(Option<PathBuf>) + Send + 'static) {
    std::thread::Builder::new()
        .name("file-dialog".into())
        .spawn(move || done(show(HWND(owner as *mut _), kind)))
        .expect("file dialog thread spawns");
}

fn show(owner: HWND, kind: Pick) -> Option<PathBuf> {
    // SAFETY: COM is set up on this thread for the dialog's life, and the
    // dialog and its result are released before COM is shut down again. The
    // filter's strings are static, and the path is copied out of the string
    // the dialog allocated before that is freed, once.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .ok()?;
        let picked = (|| {
            let class = match kind {
                Pick::Save(_) => &FileSaveDialog,
                Pick::Folder | Pick::Open => &FileOpenDialog,
            };
            let dialog: IFileDialog = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut options = dialog.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
            if let Pick::Folder = kind {
                options |= FOS_PICKFOLDERS;
            } else {
                let json = COMDLG_FILTERSPEC {
                    pszName: w!("JSON"),
                    pszSpec: w!("*.json"),
                };
                dialog.SetFileTypes(&[json]).ok()?;
                dialog.SetDefaultExtension(w!("json")).ok()?;
            }
            if let Pick::Save(name) = kind {
                dialog.SetFileName(&HSTRING::from(name)).ok()?;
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
