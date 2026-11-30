//! Minimal client for the PawnIO driver (https://pawnio.eu). PawnIO runs small signed modules in
//! the kernel; we use it to talk to the AMD power controller (SMU). `PawnIOLib.dll` comes with the
//! PawnIO setup and is loaded at runtime, so the app still starts when PawnIO is not installed.
//! Needs administrator rights.

use std::ffi::CString;
use std::sync::OnceLock;

use windows::Win32::Foundation::{HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::{HSTRING, PCSTR, PCWSTR, w};

type OpenFn = unsafe extern "system" fn(*mut HANDLE) -> i32;
type LoadFn = unsafe extern "system" fn(HANDLE, *const u8, usize) -> i32;
type ExecuteFn = unsafe extern "system" fn(HANDLE, *const i8, *const u64, usize, *mut u64, usize, *mut usize) -> i32;
type CloseFn = unsafe extern "system" fn(HANDLE) -> i32;

struct Library {
    open: OpenFn,
    load: LoadFn,
    execute: ExecuteFn,
    close: CloseFn,
}

fn library() -> Result<&'static Library, String> {
    static LIBRARY: OnceLock<Result<Library, String>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| unsafe {
            let dir = std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".into());
            let path = HSTRING::from(format!("{dir}\\PawnIO\\PawnIOLib.dll"));
            let module = LoadLibraryW(PCWSTR(path.as_ptr())).map_err(|e| format!("PawnIO is not installed ({e})"))?;
            let symbol = |name: &[u8]| GetProcAddress(module, PCSTR(name.as_ptr())).ok_or_else(|| "PawnIOLib.dll is incomplete".to_string());
            Ok(Library {
                open: std::mem::transmute::<_, OpenFn>(symbol(b"pawnio_open\0")?),
                load: std::mem::transmute::<_, LoadFn>(symbol(b"pawnio_load\0")?),
                execute: std::mem::transmute::<_, ExecuteFn>(symbol(b"pawnio_execute\0")?),
                close: std::mem::transmute::<_, CloseFn>(symbol(b"pawnio_close\0")?),
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// The machine-wide mutex other hardware tools (LibreHardwareMonitor, UXTU, ...) take before
/// touching PCI configuration space, so two programs never talk to the SMU at the same time.
struct PciLock(HANDLE);

// The handle is a kernel object; it is only used through Win32 calls that are thread-safe.
unsafe impl Send for PciLock {}
unsafe impl Sync for PciLock {}

fn pci_lock() -> Option<&'static PciLock> {
    static LOCK: OnceLock<Option<PciLock>> = OnceLock::new();
    LOCK.get_or_init(|| unsafe { CreateMutexW(None, false, w!("Global\\Access_PCI")).ok().map(PciLock) })
        .as_ref()
}

/// Holds `Global\Access_PCI` until dropped. The mutex is re-entrant for the owning thread.
pub struct PciGuard(Option<HANDLE>);

impl PciGuard {
    pub fn acquire() -> Result<Self, String> {
        let Some(lock) = pci_lock() else { return Ok(Self(None)) };
        let result = unsafe { WaitForSingleObject(lock.0, 5000) };
        if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
            Ok(Self(Some(lock.0)))
        } else {
            Err("another program holds the PCI lock".into())
        }
    }
}

impl Drop for PciGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            unsafe {
                let _ = ReleaseMutex(handle);
            }
        }
    }
}

/// A PawnIO module loaded into the driver.
pub struct Module {
    handle: HANDLE,
    lib: &'static Library,
}

impl Module {
    pub fn load(blob: &[u8]) -> Result<Self, String> {
        let lib = library()?;
        let mut handle = HANDLE::default();
        unsafe {
            let hr = (lib.open)(&mut handle);
            if hr != 0 {
                return Err(format!("pawnio_open failed (0x{hr:08X})"));
            }
            let hr = (lib.load)(handle, blob.as_ptr(), blob.len());
            if hr != 0 {
                (lib.close)(handle);
                return Err(format!("pawnio_load failed (0x{hr:08X})"));
            }
        }
        Ok(Self { handle, lib })
    }

    /// Calls a module function. Input and output are counted in 64-bit values.
    pub fn execute(&self, name: &str, input: &[u64], output_len: usize) -> Result<Vec<u64>, String> {
        let _guard = PciGuard::acquire()?;
        let name_c = CString::new(name).map_err(|e| e.to_string())?;
        let mut output = vec![0u64; output_len.max(1)];
        let mut returned = 0usize;
        let hr = unsafe {
            (self.lib.execute)(
                self.handle,
                name_c.as_ptr(),
                input.as_ptr(),
                input.len(),
                output.as_mut_ptr(),
                output_len,
                &mut returned,
            )
        };
        if hr != 0 {
            return Err(format!("{name} failed (0x{hr:08X})"));
        }
        output.truncate(output_len);
        Ok(output)
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        unsafe {
            (self.lib.close)(self.handle);
        }
    }
}
