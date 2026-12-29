//! The desktop side of an installed site ([`crate::webapps`]): the shortcuts that open it, and the
//! taskbar name that tells its window apart from the browser's own.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use tao::platform::windows::WindowExtWindows;
use windows::Win32::Foundation::{HANDLE, PROPERTYKEY};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemAlloc, CoTaskMemFree, IPersistFile};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
};
use windows::core::{GUID, HSTRING, Interface};

use crate::downloads::unique_path;

/// Whether sites can be installed. The program of a package has no path that a shortcut could name.
pub const SITE_SHORTCUTS: bool = !crate::branding::FROM_STORE;

/// `PKEY_AppUserModel_ID`: the name the desktop groups a window and its shortcut under.
const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

/// A taskbar name as the property value the shell documents for it: a wide string on the COM heap.
fn app_id_value(identity: &str) -> windows::core::Result<PROPVARIANT> {
    use std::mem::{ManuallyDrop, size_of};
    use windows::Win32::Foundation::E_OUTOFMEMORY;
    use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::PWSTR;

    let text: Vec<u16> = identity.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the text is on the COM heap, where the drop of a PROPVARIANT frees it.
    let memory = unsafe { CoTaskMemAlloc(text.len() * size_of::<u16>()) }.cast::<u16>();
    if memory.is_null() {
        return Err(windows::core::Error::from_hresult(E_OUTOFMEMORY));
    }
    // SAFETY: the new allocation holds every code unit of the text.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), memory, text.len()) };
    Ok(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_LPWSTR,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { pwszVal: PWSTR(memory) },
            }),
        },
    })
}

/// Files that start this program with `--app=<id>`. A file that is there already is never replaced.
/// An error when there is no place for any.
pub fn create_site_shortcuts(name: &str, id: &str, icon: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    let program = std::env::current_exe()?;
    let mut made = Vec::new();
    let mut error = None;
    for folder in [&FOLDERID_Desktop, &FOLDERID_Programs] {
        match folder_path(folder).and_then(|dir| write_shortcut(&dir, name, &program, id, icon)) {
            Ok(file) => made.push(file),
            Err(e) => error = Some(e),
        }
    }
    match error {
        Some(e) if made.is_empty() => Err(e),
        Some(e) => {
            tracing::warn!("only one shortcut was made: {e}");
            Ok(made)
        }
        None => Ok(made),
    }
}

fn folder_path(folder: &GUID) -> io::Result<PathBuf> {
    // SAFETY: the text belongs to us and is freed once it was copied.
    unsafe {
        let raw = SHGetKnownFolderPath(folder, KF_FLAG_DEFAULT, None::<HANDLE>)?;
        let path = raw.to_hstring();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(PathBuf::from(path.to_os_string()))
    }
}

fn write_shortcut(dir: &Path, name: &str, program: &Path, id: &str, icon: Option<&Path>) -> io::Result<PathBuf> {
    let file = unique_path(dir, &format!("{}.lnk", name.replace(['/', '\\'], "-")), Path::exists, &HashSet::new());
    let argument = format!("{}{id}", crate::webapps::ARGUMENT);
    let identity = app_id_value(&crate::webapps::app_user_model_id(id))?;
    // SAFETY: COM is initialized on the thread of the windows; every text lives until the call ends.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(program))?;
        link.SetArguments(&HSTRING::from(argument))?;
        link.SetDescription(&HSTRING::from(name))?;
        link.SetIconLocation(&HSTRING::from(icon.unwrap_or(program)), 0)?;
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_APP_USER_MODEL_ID, &identity)?;
        store.Commit()?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(file.as_path()), true)?;
    }
    Ok(file)
}

/// Names the window for the taskbar, which groups it with the shortcut of the same name: the
/// browser under its own, an installed site under that of the site.
pub fn set_app_identity(window: &tao::window::Window, identity: &str) {
    // The Store package gives its windows a name of their own; setting one would take that away.
    if crate::branding::FROM_STORE {
        return;
    }
    let hwnd = windows::Win32::Foundation::HWND(window.hwnd() as _);
    let Ok(value) = app_id_value(identity) else {
        tracing::warn!("could not name the window");
        return;
    };
    // SAFETY: the value lives until the call ends and the store belongs to the window of this thread.
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) else {
            tracing::warn!("could not name the window");
            return;
        };
        if let Err(e) = store.SetValue(&PKEY_APP_USER_MODEL_ID, &value).and_then(|()| store.Commit()) {
            tracing::warn!("the window has no name of its own: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, STGM_READ};

    use super::*;

    #[test]
    fn a_shortcut_starts_the_program_with_the_site() {
        // SAFETY: once for the thread of this test, which ends with it.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().unwrap();
        let dir = std::env::temp_dir().join(format!("shortcuts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = std::env::current_exe().unwrap();
        let make = || write_shortcut(&dir, "Correio: Ação/x", &program, "00000000000000ab", None).unwrap();
        let (first, second) = (make(), make());
        assert!(first != second && first.exists() && second.exists(), "no file is replaced");
        assert_eq!(first.parent(), Some(dir.as_path()));

        // SAFETY: the buffer is as long as the call is told.
        let argument = unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.cast::<IPersistFile>().unwrap().Load(&HSTRING::from(first.as_path()), STGM_READ).unwrap();
            let mut text = [0u16; 260];
            link.GetArguments(&mut text).unwrap();
            String::from_utf16_lossy(&text)
        };
        assert_eq!(argument.trim_end_matches('\0'), "--app=00000000000000ab");
        // SAFETY: the file is the one this test made and the store belongs to it.
        let identity = unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.cast::<IPersistFile>().unwrap().Load(&HSTRING::from(first.as_path()), STGM_READ).unwrap();
            link.cast::<IPropertyStore>().unwrap().GetValue(&PKEY_APP_USER_MODEL_ID).unwrap()
        };
        assert_eq!(identity.vt(), windows::Win32::System::Variant::VT_LPWSTR);
        assert_eq!(identity.to_string(), crate::webapps::app_user_model_id("00000000000000ab"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
