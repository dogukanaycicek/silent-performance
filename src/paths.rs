//! Folder locations and the user name, asked from Windows directly. Environment variables such as
//! APPDATA are missing when the app is started by Task Scheduler, so they cannot be relied on.

use std::path::PathBuf;

use windows::Win32::Security::Authentication::Identity::{GetUserNameExW, NameSamCompatible};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_Programs, FOLDERID_RoamingAppData, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath,
};
use windows::core::{GUID, PWSTR};

const APP_FOLDER: &str = "SilentPerformance";

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let text = path.to_string().ok();
        CoTaskMemFree(Some(path.0 as *const _));
        text.map(PathBuf::from)
    }
}

/// `%APPDATA%\SilentPerformance` (settings).
pub fn settings_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_RoamingAppData).map(|p| p.join(APP_FOLDER))
}

/// `%LOCALAPPDATA%\SilentPerformance` (log, temporary files).
pub fn local_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_LocalAppData).map(|p| p.join(APP_FOLDER))
}

/// `C:\ProgramData` (where game launchers keep their install lists).
pub fn program_data() -> Option<PathBuf> {
    known_folder(&FOLDERID_ProgramData)
}

/// The current user's Start menu "Programs" folder.
pub fn start_menu_programs() -> Option<PathBuf> {
    known_folder(&FOLDERID_Programs)
}

/// `COMPUTER\user` (or `DOMAIN\user`) of the current user.
pub fn user_name() -> Option<String> {
    unsafe {
        let mut buffer = vec![0u16; 256];
        let mut size = buffer.len() as u32;
        if !GetUserNameExW(NameSamCompatible, Some(PWSTR(buffer.as_mut_ptr())), &mut size) {
            return None;
        }
        buffer.truncate(size as usize);
        String::from_utf16(&buffer).ok()
    }
}
