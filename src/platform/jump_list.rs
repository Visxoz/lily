//! The taskbar's jump list: Search, Downloads and Play, each launching the
//! exe with its argument, which a running copy is handed (`launch`).

use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT,
        },
        UI::Shell::{
            Common::{IObjectArray, IObjectCollection},
            DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW,
            PropertiesSystem::IPropertyStore,
            ShellLink,
        },
    },
    core::{GUID, HSTRING, Interface, Result},
};

use crate::i18n::tr_noop;

/// A task's name, which it shows only with; not in the feature this crate builds.
const TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
    pid: 2,
};
/// Named in English, shown through `i18n::text`.
const TASKS: [(&str, &str); 3] = [
    (tr_noop!("Search"), "--search"),
    (tr_noop!("Downloads"), "--downloads"),
    (tr_noop!("Play"), "--play"),
];

/// Kept by Windows, so set once a launch, on a thread of its own as COM
/// wants one; its shortcuts follow the exe should it have moved.
pub fn set() {
    let spawned = std::thread::Builder::new()
        .name("jump-list".into())
        .spawn(|| {
            if let Err(e) = build() {
                log::warn!("could not set the jump list: {e}");
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not set the jump list: {e}");
    }
}

fn build() -> Result<()> {
    let exe = HSTRING::from(std::env::current_exe()?.as_path());
    // SAFETY: COM is up on this thread for every call, and each object made
    // is released before it shuts down; the strings outlive the calls.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
        let built = (|| {
            let list: ICustomDestinationList =
                CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
            let mut slots = 0;
            // Tasks only, so what the user removed asks nothing of them.
            let _removed: IObjectArray = list.BeginList(&mut slots)?;
            let tasks: IObjectCollection =
                CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
            for (title, argument) in TASKS {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                link.SetPath(&exe)?;
                link.SetArguments(&HSTRING::from(argument))?;
                link.SetIconLocation(&exe, 0)?;
                let properties: IPropertyStore = link.cast()?;
                properties.SetValue(&TITLE, &PROPVARIANT::from(crate::i18n::text(title)))?;
                properties.Commit()?;
                tasks.AddObject(&link)?;
            }
            list.AddUserTasks(&tasks.cast::<IObjectArray>()?)?;
            list.CommitList()
        })();
        CoUninitialize();
        built
    }
}
