//! Minimal append-only log at `%LOCALAPPDATA%\SilentPerformance\app.log` (trimmed at 512 KB).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_BYTES: u64 = 512 * 1024;

fn path() -> Option<PathBuf> {
    crate::paths::local_dir().map(|dir| dir.join("app.log"))
}

pub fn write(message: impl AsRef<str>) {
    let Some(path) = path() else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if fs::metadata(&path).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        let _ = fs::remove_file(&path);
    }
    let t = unsafe { GetLocalTime() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}\n",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond,
        message.as_ref()
    );
    let is_new = !path.exists();
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        if is_new {
            // UTF-8 byte order mark, so Windows tools show "°C" correctly.
            let _ = file.write_all(b"\xEF\xBB\xBF");
        }
        let _ = file.write_all(line.as_bytes());
    }
}
