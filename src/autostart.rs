//! Launching without a UAC prompt.
//!
//! The app needs administrator rights, which normally means a UAC prompt on every start. Task
//! Scheduler tasks marked "run with highest privileges" start elevated without asking, so:
//! - `LAUNCH_TASK` has no trigger; the Start menu shortcut runs it (`schtasks /run`).
//! - `STARTUP_TASK` runs at logon with `--tray` while "Start with Windows" is on.
//! - `QUIT_TASK` runs a second copy with `--quit`, which asks the running one to quit the normal
//!   way (for updates). A program without administrator rights cannot signal the app itself.
//! They are (re)created while the app runs elevated, so they always point at the current exe.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
use windows::core::{HSTRING, Interface, PCWSTR};

pub const LAUNCH_TASK: &str = "Silent Performance";
pub const STARTUP_TASK: &str = "Silent Performance (startup)";
pub const TRAY_ARG: &str = "--tray";
pub const QUIT_TASK: &str = "Silent Performance (quit)";
pub const QUIT_ARG: &str = "--quit";

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn current_user() -> Result<String, String> {
    crate::paths::user_name().ok_or_else(|| "could not read the user name".to_string())
}

/// Task definition. Settings that matter: no time limit (the default kills a task after 72 h),
/// keep running on battery, normal priority (the default 7 is below normal).
fn task_xml(exe: &Path, arguments: &str, at_logon: bool, user: &str) -> String {
    let user = xml_escape(user);
    let triggers = if at_logon {
        format!("<LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId><Delay>PT5S</Delay></LogonTrigger>")
    } else {
        String::new()
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Silent Performance by day</Description></RegistrationInfo>
  <Triggers>{triggers}</Triggers>
  <Principals>
    <Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{command}</Command><Arguments>{arguments}</Arguments></Exec></Actions>
</Task>
"#,
        command = xml_escape(&exe.to_string_lossy()),
        arguments = xml_escape(arguments),
    )
}

fn schtasks(args: &[&str]) -> std::io::Result<()> {
    let output = Command::new("schtasks.exe").args(args).creation_flags(CREATE_NO_WINDOW.0).output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(String::from_utf8_lossy(&output.stderr).trim().to_string()))
    }
}

fn create_task(name: &str, exe: &Path, arguments: &str, at_logon: bool) -> std::io::Result<()> {
    let user = current_user().map_err(std::io::Error::other)?;
    let dir = crate::paths::local_dir().ok_or_else(|| std::io::Error::other("no local app data folder"))?;
    std::fs::create_dir_all(&dir)?;
    // schtasks reads the XML file as UTF-16 with a byte order mark.
    let path = dir.join(format!("task-{}.xml", std::process::id()));
    let mut bytes = vec![0xFF, 0xFE];
    for unit in task_xml(exe, arguments, at_logon, &user).encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&path, bytes)?;
    let result = schtasks(&["/Create", "/TN", name, "/XML", &path.to_string_lossy(), "/F"]);
    let _ = std::fs::remove_file(&path);
    result
}

fn start_menu_shortcut() -> Option<PathBuf> {
    crate::paths::start_menu_programs().map(|dir| dir.join("Silent Performance.lnk"))
}

/// Start menu shortcut that runs `LAUNCH_TASK`, so opening the app asks for no UAC prompt.
fn create_shortcut(exe: &Path) -> windows::core::Result<()> {
    let Some(path) = start_menu_shortcut() else { return Ok(()) };
    let system = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let schtasks = HSTRING::from(format!("{system}\\System32\\schtasks.exe"));
    let arguments = HSTRING::from(format!("/run /tn \"{LAUNCH_TASK}\""));
    let icon = HSTRING::from(exe.as_os_str());
    let description = HSTRING::from("Quiet, cool and stable gaming laptop");
    let target = HSTRING::from(path.as_os_str());
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(schtasks.as_ptr()))?;
        link.SetArguments(PCWSTR(arguments.as_ptr()))?;
        link.SetIconLocation(PCWSTR(icon.as_ptr()), 0)?;
        link.SetDescription(PCWSTR(description.as_ptr()))?;
        // schtasks is a console program; start its window minimized so nothing flashes.
        link.SetShowCmd(SW_SHOWMINNOACTIVE)?;
        link.cast::<IPersistFile>()?.Save(PCWSTR(target.as_ptr()), true)
    }
}

/// Creates or refreshes the launch task and the Start menu shortcut. Needs administrator rights.
pub fn install_launcher() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    create_task(LAUNCH_TASK, &exe, "", false).map_err(|e| format!("launch task: {e}"))?;
    create_task(QUIT_TASK, &exe, QUIT_ARG, false).map_err(|e| format!("quit task: {e}"))?;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
    }
    let result = create_shortcut(&exe).map_err(|e| format!("Start menu shortcut: {e}"));
    unsafe { CoUninitialize() };
    result
}

/// Turns starting with Windows on or off. Needs administrator rights.
pub fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        create_task(STARTUP_TASK, &exe, TRAY_ARG, true).map_err(|e| format!("startup task: {e}"))
    } else {
        // Deleting a task that does not exist is fine.
        let _ = schtasks(&["/Delete", "/TN", STARTUP_TASK, "/F"]);
        Ok(())
    }
}
