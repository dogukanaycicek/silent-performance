//! Frames per second, the way PresentMon measures it: Windows reports every frame a DirectX 10/11/12
//! program hands to the screen (DXGI "Present" events), and this counts them per process. Nothing
//! touches the game. It needs administrator rights and runs only while the overlay is shown.
//! Games that draw with Vulkan, OpenGL or DirectX 9 do not send these events, so no FPS is shown.

use std::collections::HashMap;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Instant;

use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_RECORD,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE,
    EnableTraceEx2, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace,
    StartTraceW, WNODE_FLAG_TRACED_GUID,
};
use windows::core::{GUID, HSTRING, PWSTR};

const SESSION_NAME: &str = "SilentPerformanceFps";
/// Microsoft-Windows-DXGI.
const DXGI_PROVIDER: GUID = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
/// DXGI event "Present_Start": one per frame handed to the screen.
const PRESENT_START: u16 = 42;
/// TRACE_LEVEL_INFORMATION.
const LEVEL_INFORMATION: u8 = 4;

/// Frames counted per process id since the last read.
static PRESENTS: Mutex<Option<HashMap<u32, u32>>> = Mutex::new(None);

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let Some(record) = (unsafe { record.as_ref() }) else { return };
    let header = &record.EventHeader;
    if header.ProviderId == DXGI_PROVIDER && header.EventDescriptor.Id == PRESENT_START {
        if let Ok(mut presents) = PRESENTS.lock() {
            *presents.get_or_insert_with(HashMap::new).entry(header.ProcessId).or_insert(0) += 1;
        }
    }
}

/// `EVENT_TRACE_PROPERTIES` followed by room for the session name, as the API wants it.
fn properties() -> Vec<u64> {
    let name_bytes = (SESSION_NAME.len() + 1) * 2;
    let size = size_of::<EVENT_TRACE_PROPERTIES>() + name_bytes;
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let properties = buffer.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe {
        (*properties).Wnode.BufferSize = size as u32;
        (*properties).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        // Query performance counter time stamps.
        (*properties).Wnode.ClientContext = 1;
        (*properties).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        // Deliver events at least once a second.
        (*properties).FlushTimer = 1;
        (*properties).LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    }
    buffer
}

/// Stops the session (also one left over after a crash: sessions outlive their process).
fn stop_session() -> WIN32_ERROR {
    let mut buffer = properties();
    unsafe {
        ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            &HSTRING::from(SESSION_NAME),
            buffer.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
            EVENT_TRACE_CONTROL_STOP,
        )
    }
}

pub struct FpsCounter {
    reader: Option<JoinHandle<()>>,
    last_read: Instant,
}

impl FpsCounter {
    pub fn start() -> Result<Self, String> {
        let _ = stop_session();
        if let Ok(mut presents) = PRESENTS.lock() {
            *presents = Some(HashMap::new());
        }
        let mut buffer = properties();
        let mut session = CONTROLTRACE_HANDLE::default();
        unsafe {
            let status = StartTraceW(&mut session, &HSTRING::from(SESSION_NAME), buffer.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES);
            if status != ERROR_SUCCESS {
                return Err(format!("could not start the frame counter session ({})", status.0));
            }
            let status = EnableTraceEx2(
                session,
                &DXGI_PROVIDER,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                LEVEL_INFORMATION,
                u64::MAX,
                0,
                0,
                None,
            );
            if status != ERROR_SUCCESS {
                let _ = stop_session();
                return Err(format!("could not listen to DirectX frames ({})", status.0));
            }
        }
        // Reading blocks until the session stops, so it runs on its own thread.
        let reader = std::thread::Builder::new()
            .name("fps".into())
            .spawn(|| unsafe {
                let mut name: Vec<u16> = SESSION_NAME.encode_utf16().chain([0]).collect();
                let mut logfile = EVENT_TRACE_LOGFILEW { LoggerName: PWSTR(name.as_mut_ptr()), ..Default::default() };
                logfile.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
                logfile.Anonymous2.EventRecordCallback = Some(on_event);
                let trace = OpenTraceW(&mut logfile);
                if trace.Value == u64::MAX {
                    return;
                }
                let _ = ProcessTrace(&[trace], None, None);
                let _ = CloseTrace(trace);
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { reader: Some(reader), last_read: Instant::now() })
    }

    /// Frames per second of process `pid` since the last call; `None` when it sent no frames.
    pub fn read(&mut self, pid: u32) -> Option<f32> {
        let elapsed = self.last_read.elapsed().as_secs_f32();
        self.last_read = Instant::now();
        let presents = PRESENTS.lock().ok()?.as_mut().map(std::mem::take)?;
        let frames = *presents.get(&pid)?;
        (elapsed > 0.2).then(|| frames as f32 / elapsed)
    }
}

impl Drop for FpsCounter {
    fn drop(&mut self) {
        let _ = stop_session();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
