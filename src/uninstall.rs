//! Removing other tuning software that fights over the same settings (OMEN Gaming Hub, UXTU,
//! MSI Afterburner, RivaTuner). The app first lists every step (the vendor's own uninstaller,
//! services, scheduled tasks, leftover folders); nothing runs until the user approves the list.
//! Services are only disabled, never deleted, so they can be turned back on.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess,
};
use windows::core::{HSTRING, PWSTR};

use crate::i18n::{tr, trf};

const OGH_PACKAGE_PREFIX: &str = "AD2F1837.OMENCommandCenter_";
const APP_REPOSITORY: &str =
    r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
const UNINSTALL_KEYS: [&str; 2] =
    [r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall", r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall"];
/// OMEN Gaming Hub's service ("HP Omen HSA Service"); the other HP services are left alone.
const OGH_SERVICE: &str = "HPOmenCap";
/// OMEN Gaming Hub's scheduled tasks start with these names (one set per user).
const OGH_TASKS: [&str; 2] = ["OmenInstallMonitor", "OmenOverlay"];
/// Folders OMEN Gaming Hub leaves in Program Files\HP.
const OGH_FOLDERS: [&str; 4] = ["OmenInstallMonitor", "Overlay", "SystemOptimizer", "IsSupportCoreAffinity"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Remove a Microsoft Store app by its full package name.
    RemoveApp { name: String, package: String },
    /// Run the vendor's uninstaller (its own window opens) and wait for it.
    RunUninstaller { name: String, command: String },
    /// Stop a service and set it to Disabled.
    DisableService { service: String },
    /// End and delete a scheduled task.
    DeleteTask { task: String },
    /// End the programs running from a folder, then delete it.
    DeleteFolder { path: PathBuf },
}

impl Step {
    pub fn describe(&self) -> String {
        match self {
            Step::RemoveApp { name, .. } => trf("Remove the {} app", &[name]),
            Step::RunUninstaller { name, .. } => trf("Run the {} uninstaller", &[name]),
            Step::DisableService { service } => trf("Stop and disable the {} service", &[service]),
            Step::DeleteTask { task } => trf("Delete the scheduled task {}", &[task]),
            Step::DeleteFolder { path } => trf("Delete the folder {}", &[&path.display()]),
        }
    }
}

/// Software that can be removed, with the steps to do it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removable {
    pub name: &'static str,
    pub steps: Vec<Step>,
}

/// The removable software installed on this PC, each with its steps.
pub fn installed() -> Vec<Removable> {
    let mut found = Vec::new();
    if let Some(package) = subkeys(HKEY_CURRENT_USER, APP_REPOSITORY).into_iter().find(|k| k.starts_with(OGH_PACKAGE_PREFIX)) {
        let mut steps = vec![Step::RemoveApp { name: "OMEN Gaming Hub".into(), package }];
        if service_exists(OGH_SERVICE) {
            steps.push(Step::DisableService { service: OGH_SERVICE.into() });
        }
        steps.extend(task_names().into_iter().filter(|t| OGH_TASKS.iter().any(|p| t.starts_with(p))).map(|task| Step::DeleteTask { task }));
        let hp = program_files().join("HP");
        steps.extend(OGH_FOLDERS.iter().map(|f| hp.join(f)).filter(|p| p.is_dir()).map(|path| Step::DeleteFolder { path }));
        found.push(Removable { name: "OMEN Gaming Hub", steps });
    }
    for (name, display_prefix, folder) in [
        ("Universal x86 Tuning Utility", "Universal x86 Tuning Utility", "Universal x86 Tuning Utility"),
        ("MSI Afterburner", "MSI Afterburner", "MSI Afterburner"),
        ("RivaTuner Statistics Server", "RivaTuner Statistics Server", "RivaTuner Statistics Server"),
    ] {
        let Some(command) = uninstall_command(display_prefix).map(|c| msi_remove(&c)) else { continue };
        let mut steps = vec![Step::RunUninstaller { name: name.into(), command }];
        steps.extend(leftover_folders(folder).into_iter().map(|path| Step::DeleteFolder { path }));
        found.push(Removable { name, steps });
    }
    found
}

/// Runs one step. Errors are short texts for the user.
pub fn run(step: &Step) -> Result<(), String> {
    match step {
        Step::RemoveApp { package, .. } => {
            hidden("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &format!("Remove-AppxPackage -Package '{package}'")])
        }
        Step::RunUninstaller { command, .. } => {
            let status = Command::new("cmd.exe").raw_arg(format!("/C \"{command}\"")).status().map_err(|e| e.to_string())?;
            if status.success() { Ok(()) } else { Err(trf("the uninstaller ended with code {}", &[&status.code().unwrap_or(-1)])) }
        }
        Step::DisableService { service } => {
            // Stopping fails when it is already stopped, which is fine.
            let _ = hidden("sc.exe", &["stop", service]);
            hidden("sc.exe", &["config", service, "start=", "disabled"])
        }
        Step::DeleteTask { task } => {
            let _ = hidden("schtasks.exe", &["/End", "/TN", task]);
            hidden("schtasks.exe", &["/Delete", "/TN", task, "/F"])
        }
        Step::DeleteFolder { path } => {
            if !path.exists() {
                return Ok(());
            }
            end_programs_in(path);
            std::fs::remove_dir_all(path).map_err(|e| e.to_string())
        }
    }
}

/// Runs a console program without a window; an error carries its output.
fn hidden(program: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new(program).args(args).creation_flags(CREATE_NO_WINDOW.0).output().map_err(|e| e.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let text = if text.is_empty() { String::from_utf8_lossy(&output.stdout).trim().to_string() } else { text };
    Err(if text.is_empty() { tr("failed") } else { text.lines().next().unwrap_or_default().to_string() })
}

fn program_files() -> PathBuf {
    std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
}

/// Folders a removed program commonly leaves behind, among those that exist.
fn leftover_folders(folder: &str) -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)", "ProgramData", "APPDATA", "LOCALAPPDATA"]
        .iter()
        .filter_map(|var| std::env::var_os(var))
        .map(|base| PathBuf::from(base).join(folder))
        .filter(|path| path.is_dir())
        .collect()
}

/// Ends the programs whose file is inside `folder`, so the folder can be deleted.
fn end_programs_in(folder: &Path) {
    let folder = folder.to_string_lossy().to_lowercase();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, false, entry.th32ProcessID) {
                let mut buffer = [0u16; 1024];
                let mut len = buffer.len() as u32;
                if QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len).is_ok() {
                    let path = String::from_utf16_lossy(&buffer[..len as usize]).to_lowercase();
                    if path.starts_with(&folder) {
                        let _ = TerminateProcess(process, 1);
                    }
                }
                let _ = CloseHandle(process);
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
}

fn service_exists(service: &str) -> bool {
    open_key(HKEY_LOCAL_MACHINE, &format!(r"SYSTEM\CurrentControlSet\Services\{service}")).map(close_key).is_some()
}

/// Names of all scheduled tasks in the root folder.
fn task_names() -> Vec<String> {
    let Ok(output) = Command::new("schtasks.exe").args(["/Query", "/FO", "CSV", "/NH"]).creation_flags(CREATE_NO_WINDOW.0).output() else {
        return Vec::new();
    };
    let mut names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("\"\\"))
        .filter_map(|rest| rest.split('"').next())
        .filter(|name| !name.contains('\\'))
        .map(str::to_string)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Windows Installer entries often say `MsiExec.exe /I{...}`, which opens the repair dialog;
/// `/X{...}` removes the program.
fn msi_remove(command: &str) -> String {
    if command.to_lowercase().starts_with("msiexec") { command.replacen("/I{", "/X{", 1).replacen("/i{", "/X{", 1) } else { command.to_string() }
}

/// The uninstall command of the installed program whose name starts with `display_prefix`.
fn uninstall_command(display_prefix: &str) -> Option<String> {
    for (root, path) in [(HKEY_LOCAL_MACHINE, UNINSTALL_KEYS[0]), (HKEY_LOCAL_MACHINE, UNINSTALL_KEYS[1]), (HKEY_CURRENT_USER, UNINSTALL_KEYS[0])] {
        for key in subkeys(root, path) {
            let entry = format!(r"{path}\{key}");
            let named = string_value(root, &entry, "DisplayName").is_some_and(|n| n.starts_with(display_prefix));
            if named && let Some(command) = string_value(root, &entry, "UninstallString") {
                return Some(command);
            }
        }
    }
    None
}

fn open_key(root: HKEY, path: &str) -> Option<HKEY> {
    let mut key = HKEY::default();
    let result = unsafe { RegOpenKeyExW(root, &HSTRING::from(path), Some(0), KEY_READ, &mut key) };
    (result == ERROR_SUCCESS).then_some(key)
}

fn close_key(key: HKEY) {
    unsafe {
        let _ = RegCloseKey(key);
    }
}

fn subkeys(root: HKEY, path: &str) -> Vec<String> {
    let Some(key) = open_key(root, path) else { return Vec::new() };
    let mut names = Vec::new();
    for index in 0.. {
        let mut buffer = [0u16; 256];
        let mut len = buffer.len() as u32;
        let result = unsafe { RegEnumKeyExW(key, index, Some(PWSTR(buffer.as_mut_ptr())), &mut len, None, None, None, None) };
        if result != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&buffer[..len as usize]));
    }
    close_key(key);
    names
}

fn string_value(root: HKEY, path: &str, name: &str) -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    let result = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(path),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if result != ERROR_SUCCESS {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_installer_entries_remove_instead_of_repair() {
        assert_eq!(msi_remove("MsiExec.exe /I{E7726554-373E}"), "MsiExec.exe /X{E7726554-373E}");
        assert_eq!(msi_remove(r#""C:\Program Files (x86)\Tool\uninstall.exe""#), r#""C:\Program Files (x86)\Tool\uninstall.exe""#);
    }
}

