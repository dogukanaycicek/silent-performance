//! Frames per second and input latency, measured the way PresentMon does it. Nothing touches the
//! game: Windows reports every frame a DirectX 10/11/12 program hands to the screen (DXGI "Present"
//! events), and this counts them per process. It needs administrator rights and runs only while
//! something on screen shows the values. Games that draw with Vulkan, OpenGL or DirectX 9 do not
//! send these events, so no FPS is shown.
//!
//! Input latency ("PC Latency" in NVIDIA's overlay) needs a game with NVIDIA Reflex: such a game
//! reports when each frame's work started and marks the frames that picked up a test input ("ping")
//! its Reflex code sends itself while someone listens. Windows' graphics kernel (DxgKrnl) reports
//! when each frame reached the screen. Latency is the time from the input to the screen:
//! a smoothed input-to-frame-start delay plus that frame's start-to-screen time. Frames that
//! Windows composes with other windows (no independent flip) get no latency.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2,
    EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_ENABLE_PROPERTY_IGNORE_KEYWORD_0, EVENT_FILTER_DESCRIPTOR,
    EVENT_FILTER_TYPE_EVENT_ID, EVENT_HEADER_EXT_TYPE_EVENT_SCHEMA_TL, EVENT_HEADER_FLAG_32_BIT_HEADER,
    EVENT_PROPERTY_INFO, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace, PropertyParamCount, PropertyStruct, StartTraceW, TRACE_EVENT_INFO,
    TdhGetEventInformation, WNODE_FLAG_TRACED_GUID,
};
use windows::core::{GUID, HSTRING, PWSTR};

const SESSION_NAME: &str = "SilentPerformanceFps";
/// Microsoft-Windows-DXGI.
const DXGI_PROVIDER: GUID = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
/// DXGI event "Present_Start": one per frame handed to the screen.
const PRESENT_START: u16 = 42;
/// NVIDIA Reflex "PCLStatsTraceLoggingProvider".
const PCL_PROVIDER: GUID = GUID::from_u128(0x0D216F06_82A6_4D49_BC4F_8F38AE56EFAB);
/// Microsoft-Windows-DxgKrnl.
const DXGKRNL_PROVIDER: GUID = GUID::from_u128(0x802EC45A_1E99_4B83_9920_87C98277BA9D);
/// DxgKrnl events that follow a frame to the screen.
const QUEUE_PACKET_START: u16 = 178;
const MMIO_FLIP: u16 = 116;
const MMIO_FLIP_MULTIPLANE: u16 = 259;
const VSYNC_DPC: u16 = 17;
const VSYNC_DPC_MULTIPLANE: u16 = 273;
const HSYNC_DPC_MULTIPLANE: u16 = 382;
const DXGKRNL_EVENTS: [u16; 6] =
    [QUEUE_PACKET_START, MMIO_FLIP, MMIO_FLIP_MULTIPLANE, VSYNC_DPC, VSYNC_DPC_MULTIPLANE, HSYNC_DPC_MULTIPLANE];
/// Reflex frame stages (PCLStats markers) used here.
const SIMULATION_START: u32 = 0;
const MARKER_PRESENT_START: u32 = 4;
const PC_LATENCY_PING: u32 = 8;
const OUT_OF_BAND_PRESENT_START: u32 = 11;
/// TRACE_LEVEL_INFORMATION and TRACE_LEVEL_VERBOSE.
const LEVEL_INFORMATION: u8 = 4;
const LEVEL_VERBOSE: u8 = 5;
/// Event time stamps are in 100 ns units.
const TICKS_PER_MS: f64 = 10_000.0;

/// The process whose latency is measured (the game in front).
static TARGET: AtomicU32 = AtomicU32::new(0);
static STATE: Mutex<Option<State>> = Mutex::new(None);

#[derive(Default)]
struct State {
    /// Frames counted per process id since the last read.
    presents: HashMap<u32, u32>,
    /// Present only while latency is measured.
    latency: Option<Latency>,
}

/// Reflex stages of one frame of the game, by its frame number.
#[derive(Clone, Copy, Default)]
struct ReflexFrame {
    simulation_start: Option<i64>,
    present_start: Option<i64>,
    ping: Option<i64>,
    used: bool,
}

/// A frame on its way to the screen.
#[derive(Clone, Copy)]
struct Frame {
    start: i64,
    simulation_start: Option<i64>,
    ping: Option<i64>,
}

#[derive(Default)]
struct Latency {
    target: u32,
    reflex_frames: HashMap<u64, ReflexFrame>,
    last_ping: Option<i64>,
    out_of_band: bool,
    /// Frames presented but not yet queued to the GPU, by the thread that presented them.
    presented: HashMap<u32, VecDeque<Frame>>,
    /// Frames queued to the GPU, by their submit number.
    queued: HashMap<u32, Frame>,
    last_simulation_start: Option<i64>,
    /// Smoothed time from a ping to the start of the frame that picked it up.
    input_to_start_ms: Option<f64>,
    sum_ms: f64,
    count: u32,
    layouts: HashMap<(u16, u8), Option<Layout>>,
    /// What arrived for this game, written to the log once if no latency comes of it.
    seen: Seen,
    /// Reads in a row with frames but no latency.
    empty_reads: u32,
    reported: bool,
}

/// Event counts for one game, to tell from the log which step is missing when no latency shows.
#[derive(Clone, Copy, Default)]
struct Seen {
    reflex: u32,
    /// Reflex stages marking the frame that picked up a ping...
    ping_stages: u32,
    /// ...and how many of them found the ping they belong to.
    pinged_frames: u32,
    pings: u32,
    presents: u32,
    /// Frames presented that were matched to a Reflex frame.
    matched: u32,
    queued: u32,
    on_screen: u32,
    /// Frames on screen that carry a ping.
    pinged_on_screen: u32,
    /// Ping-to-frame-start times below 0 or of a second or more, left out.
    out_of_range: u32,
}

impl Latency {
    fn reset_for(&mut self, target: u32) {
        let layouts = std::mem::take(&mut self.layouts);
        *self = Latency { target, layouts, ..Default::default() };
    }

    fn on_present(&mut self, thread: u32, time: i64) {
        // The Reflex frame whose present started last before this one.
        let marker = self
            .reflex_frames
            .iter_mut()
            .filter(|(_, f)| !f.used && f.present_start.is_some_and(|t| t <= time))
            .max_by_key(|(_, f)| f.present_start);
        let (simulation_start, ping) = match marker {
            Some((_, frame)) => {
                frame.used = true;
                self.seen.matched += 1;
                (frame.simulation_start, frame.ping)
            }
            None => (None, None),
        };
        self.seen.presents += 1;
        let queue = self.presented.entry(thread).or_default();
        queue.push_back(Frame { start: time, simulation_start, ping });
        if queue.len() > 8 {
            queue.pop_front();
        }
    }

    fn on_reflex(&mut self, name: &[u8], data: &[u8], time: i64) {
        // Games built with an older Reflex SDK (Valorant, for one) send the same events, with the
        // same fields, as "ReflexStats…" instead of "PCLStats…".
        let Some(name) = name.strip_prefix(b"PCLStats").or_else(|| name.strip_prefix(b"ReflexStats")) else { return };
        if name == b"Input" {
            self.seen.pings += 1;
            self.last_ping = Some(time);
            return;
        }
        if !name.starts_with(b"Event") || data.len() < 12 {
            return;
        }
        self.seen.reflex += 1;
        let marker = u32::from_le_bytes(data[0..4].try_into().unwrap_or_default());
        let frame_id = u64::from_le_bytes(data[4..12].try_into().unwrap_or_default());
        let entry = self.reflex_frames.entry(frame_id).or_default();
        match marker {
            SIMULATION_START => entry.simulation_start = Some(time),
            MARKER_PRESENT_START if !self.out_of_band => entry.present_start = Some(time),
            OUT_OF_BAND_PRESENT_START => {
                self.out_of_band = true;
                entry.present_start = Some(time);
            }
            PC_LATENCY_PING => {
                self.seen.ping_stages += 1;
                entry.ping = self.last_ping.take();
                if entry.ping.is_some() {
                    self.seen.pinged_frames += 1;
                }
            }
            _ => {}
        }
        if self.reflex_frames.len() > 64 {
            let newest = self.reflex_frames.keys().copied().max().unwrap_or(0);
            self.reflex_frames.retain(|&id, _| id + 32 >= newest);
        }
    }

    fn on_queued(&mut self, thread: u32, sequence: u32) {
        let frame = match self.presented.get_mut(&thread).and_then(VecDeque::pop_front) {
            Some(frame) => Some(frame),
            // DirectX 11 drivers (NVIDIA's, for one) may hand a present to a thread of their own and
            // queue it from there: then it is the game's oldest frame not queued yet, as PresentMon
            // assumes too.
            None => self
                .presented
                .values()
                .filter_map(|queue| queue.front().map(|f| f.start))
                .min()
                .and_then(|oldest| self.presented.values_mut().find(|q| q.front().is_some_and(|f| f.start == oldest)))
                .and_then(VecDeque::pop_front),
        };
        if let Some(frame) = frame {
            self.seen.queued += 1;
            self.queued.insert(sequence, frame);
            if self.queued.len() > 64 {
                let oldest_kept = frame.start - 10_000_000;
                self.queued.retain(|_, f| f.start >= oldest_kept);
            }
        }
    }

    /// The frame with this submit number reached the screen at `time`.
    fn on_screen(&mut self, sequence: u32, time: i64) {
        let Some(frame) = self.queued.remove(&sequence) else { return };
        self.seen.on_screen += 1;
        let start = frame.simulation_start.or(self.last_simulation_start);
        if frame.simulation_start.is_some() {
            self.last_simulation_start = frame.simulation_start;
        }
        if frame.ping.is_some() {
            self.seen.pinged_on_screen += 1;
        }
        if let (Some(simulation), Some(ping)) = (frame.simulation_start, frame.ping) {
            let sample = (simulation - ping) as f64 / TICKS_PER_MS;
            if (0.0..1000.0).contains(&sample) {
                self.input_to_start_ms = Some(match self.input_to_start_ms {
                    Some(smoothed) => smoothed + 0.1 * (sample - smoothed),
                    None => sample,
                });
            } else {
                self.seen.out_of_range += 1;
            }
        }
        if let (Some(input), Some(start)) = (self.input_to_start_ms, start) {
            let total = input + (time - start) as f64 / TICKS_PER_MS;
            if (0.0..1000.0).contains(&total) {
                self.sum_ms += total;
                self.count += 1;
            }
        }
    }

    fn on_kernel(&mut self, record: &EVENT_RECORD) {
        let header = &record.EventHeader;
        let id = header.EventDescriptor.Id;
        if id == QUEUE_PACKET_START && header.ProcessId != self.target {
            return;
        }
        let key = (id, header.EventDescriptor.Version);
        if !self.layouts.contains_key(&key) {
            self.layouts.insert(key, Layout::of(record));
        }
        let Some(Some(layout)) = self.layouts.get(&key) else { return };
        let Some(fields) = layout.read(record) else { return };
        let time = header.TimeStamp;
        // Submit numbers of frames now queued to the GPU, or now on screen.
        let mut queued = None;
        let mut on_screen = Vec::new();
        match id {
            QUEUE_PACKET_START => {
                let packet = fields.get("PacketType", 0).unwrap_or(0);
                let present = fields.get("bPresent", 0).unwrap_or(0);
                if packet == 3 || packet == 7 || present != 0 {
                    queued = fields.get("SubmitSequence", 0).map(|s| s as u32);
                }
            }
            MMIO_FLIP => {
                // Bit 2: an immediate flip, on screen now; otherwise at the next vertical sync.
                if fields.get("Flags", 0).unwrap_or(0) & 0x4 != 0 {
                    on_screen.extend(fields.get("FlipSubmitSequence", 0).map(|s| s as u32));
                }
            }
            MMIO_FLIP_MULTIPLANE => {
                // 5 and 15: waiting for a vertical or horizontal sync; anything else is on screen now.
                let waiting = fields.get("FlipEntryStatusAfterFlip", 0).is_none_or(|s| s == 5 || s == 15);
                if !waiting {
                    on_screen.extend(fields.get("FlipSubmitSequence", 0).map(|s| (s >> 32) as u32));
                }
            }
            VSYNC_DPC => on_screen.extend(fields.get("FlipFenceId", 0).map(|f| (f >> 32) as u32)),
            VSYNC_DPC_MULTIPLANE | HSYNC_DPC_MULTIPLANE => {
                for i in 0..fields.count("FlipSubmitSequence") {
                    on_screen.extend(fields.get("FlipSubmitSequence", i).map(|s| (s >> 32) as u32));
                }
            }
            _ => {}
        }
        if let Some(sequence) = queued {
            self.on_queued(header.ThreadId, sequence);
        }
        for sequence in on_screen {
            self.on_screen(sequence, time);
        }
    }

    /// Average latency since the last call, in milliseconds.
    fn take(&mut self) -> Option<f32> {
        let average = (self.count > 0).then(|| (self.sum_ms / self.count as f64) as f32);
        self.sum_ms = 0.0;
        self.count = 0;
        if average.is_some() || self.seen.presents == 0 {
            self.empty_reads = 0;
        } else {
            self.empty_reads += 1;
        }
        average
    }

    /// After 15 reads in a row with frames but no latency, once per game: what arrived so far.
    fn missing_report(&mut self) -> Option<String> {
        if self.reported || self.empty_reads < 15 {
            return None;
        }
        self.reported = true;
        let s = self.seen;
        Some(format!(
            "No latency for process {}: {} Reflex stages ({} ping stages, {} with their ping), {} pings, \
             {} frames presented ({} matched to a Reflex frame), {} queued, {} on screen ({} with a ping, \
             {} ping times out of range)",
            self.target,
            s.reflex,
            s.ping_stages,
            s.pinged_frames,
            s.pings,
            s.presents,
            s.matched,
            s.queued,
            s.on_screen,
            s.pinged_on_screen,
            s.out_of_range
        ))
    }
}

/// Where each field of a manifest event sits in its data, read once per event id and version.
struct Layout {
    fields: Vec<FieldInfo>,
}

struct FieldInfo {
    name: String,
    size: usize,
    count: Count,
}

enum Count {
    Fixed(usize),
    /// The value of an earlier field.
    Field(usize),
}

impl Layout {
    fn of(record: &EVENT_RECORD) -> Option<Layout> {
        let mut size = 0u32;
        let status = unsafe { TdhGetEventInformation(record, None, None, &mut size) };
        if status != ERROR_INSUFFICIENT_BUFFER.0 {
            return None;
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let info = buffer.as_mut_ptr() as *mut TRACE_EVENT_INFO;
        if unsafe { TdhGetEventInformation(record, None, Some(info), &mut size) } != ERROR_SUCCESS.0 {
            return None;
        }
        let pointer_size = if record.EventHeader.Flags as u32 & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 { 4 } else { 8 };
        let base = info as *const u8;
        let info = unsafe { &*info };
        let properties = unsafe {
            std::slice::from_raw_parts(info.EventPropertyInfoArray.as_ptr(), info.TopLevelPropertyCount as usize)
        };
        let mut fields = Vec::new();
        for property in properties {
            let Some(size) = field_size(property, pointer_size) else { break };
            let name = unsafe { wide_at(base.add(property.NameOffset as usize)) };
            let count = if property.Flags.0 & PropertyParamCount.0 != 0 {
                Count::Field(unsafe { property.Anonymous2.countPropertyIndex } as usize)
            } else {
                Count::Fixed(unsafe { property.Anonymous2.count }.max(1) as usize)
            };
            fields.push(FieldInfo { name, size, count });
        }
        Some(Layout { fields })
    }

    /// The fields of one event: where each starts and how many values it has.
    fn read<'a>(&'a self, record: &'a EVENT_RECORD) -> Option<Fields<'a>> {
        let data = unsafe { std::slice::from_raw_parts(record.UserData as *const u8, record.UserDataLength as usize) };
        let mut placed = Vec::with_capacity(self.fields.len());
        let mut offset = 0usize;
        for field in &self.fields {
            let count = match field.count {
                Count::Fixed(n) => n,
                Count::Field(index) => {
                    let (at, _, size) = *placed.get(index)?;
                    read_uint(data, at, size)? as usize
                }
            };
            placed.push((offset, count, field.size));
            offset += field.size * count;
        }
        Some(Fields { layout: self, placed, data })
    }
}

struct Fields<'a> {
    layout: &'a Layout,
    /// Offset, count and value size of each field.
    placed: Vec<(usize, usize, usize)>,
    data: &'a [u8],
}

impl Fields<'_> {
    fn find(&self, name: &str) -> Option<(usize, usize, usize)> {
        let index = self.layout.fields.iter().position(|f| f.name == name)?;
        self.placed.get(index).copied()
    }

    fn get(&self, name: &str, index: usize) -> Option<u64> {
        let (offset, count, size) = self.find(name)?;
        if index >= count {
            return None;
        }
        read_uint(self.data, offset + index * size, size)
    }

    fn count(&self, name: &str) -> usize {
        self.find(name).map_or(0, |(_, count, _)| count)
    }
}

/// Size of one value of a plain field; `None` for strings, structures and other variable fields.
fn field_size(property: &EVENT_PROPERTY_INFO, pointer_size: usize) -> Option<usize> {
    if property.Flags.0 & PropertyStruct.0 != 0 {
        return None;
    }
    // TDH_INTYPE_* values.
    match unsafe { property.Anonymous1.nonStructType.InType } {
        3 | 4 => Some(1),
        5 | 6 => Some(2),
        7 | 8 | 11 | 13 | 20 => Some(4),
        9 | 10 | 12 | 17 | 21 => Some(8),
        15 | 18 => Some(16),
        16 => Some(pointer_size),
        _ => None,
    }
}

fn read_uint(data: &[u8], offset: usize, size: usize) -> Option<u64> {
    let bytes = data.get(offset..offset + size)?;
    Some(match size {
        1 => bytes[0] as u64,
        2 => u16::from_le_bytes(bytes.try_into().ok()?) as u64,
        4 => u32::from_le_bytes(bytes.try_into().ok()?) as u64,
        8 => u64::from_le_bytes(bytes.try_into().ok()?),
        _ => return None,
    })
}

unsafe fn wide_at(at: *const u8) -> String {
    let at = at as *const u16;
    let mut len = 0;
    unsafe {
        while *at.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(at, len))
    }
}

/// The name of a TraceLogging event, from its schema: a 2-byte size, extension bytes (the last
/// without the high bit), then the name in UTF-8 ending with a zero.
fn tracelogging_name(record: &EVENT_RECORD) -> Option<&[u8]> {
    let items = unsafe { std::slice::from_raw_parts(record.ExtendedData, record.ExtendedDataCount as usize) };
    let item = items.iter().find(|i| i.ExtType as u32 == EVENT_HEADER_EXT_TYPE_EVENT_SCHEMA_TL)?;
    let schema = unsafe { std::slice::from_raw_parts(item.DataPtr as *const u8, item.DataSize as usize) };
    let mut at = 2;
    while *schema.get(at)? & 0x80 != 0 {
        at += 1;
    }
    at += 1;
    let length = schema.get(at..)?.iter().position(|&b| b == 0)?;
    schema.get(at..at + length)
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let Some(record) = (unsafe { record.as_ref() }) else { return };
    let header = &record.EventHeader;
    let Ok(mut state) = STATE.lock() else { return };
    let Some(state) = state.as_mut() else { return };
    let target = TARGET.load(Ordering::Relaxed);
    if let Some(latency) = state.latency.as_mut()
        && latency.target != target
    {
        latency.reset_for(target);
    }
    if header.ProviderId == DXGI_PROVIDER {
        if header.EventDescriptor.Id == PRESENT_START {
            *state.presents.entry(header.ProcessId).or_insert(0) += 1;
            if header.ProcessId == target
                && let Some(latency) = state.latency.as_mut()
            {
                latency.on_present(header.ThreadId, header.TimeStamp);
            }
        }
    } else if let Some(latency) = state.latency.as_mut() {
        if header.ProviderId == PCL_PROVIDER {
            if header.ProcessId == target
                && let Some(name) = tracelogging_name(record)
            {
                let data =
                    unsafe { std::slice::from_raw_parts(record.UserData as *const u8, record.UserDataLength as usize) };
                latency.on_reflex(name, data, header.TimeStamp);
            }
        } else if header.ProviderId == DXGKRNL_PROVIDER {
            latency.on_kernel(record);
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
        // 64 KB buffers, enough of them for the graphics kernel's events.
        (*properties).BufferSize = 64;
        (*properties).MinimumBuffers = 32;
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

/// What was measured for one process since the last read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameStats {
    pub fps: Option<f32>,
    /// Input latency in milliseconds (games with NVIDIA Reflex only).
    pub latency_ms: Option<f32>,
}

pub struct FpsCounter {
    reader: Option<JoinHandle<()>>,
    last_read: Instant,
    latency: bool,
}

impl FpsCounter {
    /// Starts counting frames; with `latency` it also measures input latency.
    pub fn start(latency: bool) -> Result<Self, String> {
        let _ = stop_session();
        if let Ok(mut state) = STATE.lock() {
            *state = Some(State { presents: HashMap::new(), latency: latency.then(Latency::default) });
        }
        let mut buffer = properties();
        let mut session = CONTROLTRACE_HANDLE::default();
        unsafe {
            let status = StartTraceW(&mut session, &HSTRING::from(SESSION_NAME), buffer.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES);
            if status != ERROR_SUCCESS {
                return Err(format!("could not start the frame counter session ({})", status.0));
            }
            let status =
                EnableTraceEx2(session, &DXGI_PROVIDER, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, LEVEL_INFORMATION, u64::MAX, 0, 0, None);
            if status != ERROR_SUCCESS {
                let _ = stop_session();
                return Err(format!("could not listen to DirectX frames ({})", status.0));
            }
            if latency {
                // Reflex games start sending their stages (and pings) once someone listens.
                let _ = EnableTraceEx2(session, &PCL_PROVIDER, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, LEVEL_VERBOSE, 0, 0, 0, None);
                // Only the graphics kernel events needed here: it sends many others.
                let mut filter = vec![1u8, 0];
                filter.extend_from_slice(&(DXGKRNL_EVENTS.len() as u16).to_le_bytes());
                for id in DXGKRNL_EVENTS {
                    filter.extend_from_slice(&id.to_le_bytes());
                }
                let mut descriptor = EVENT_FILTER_DESCRIPTOR {
                    Ptr: filter.as_ptr() as u64,
                    Size: filter.len() as u32,
                    Type: EVENT_FILTER_TYPE_EVENT_ID,
                };
                let parameters = ENABLE_TRACE_PARAMETERS {
                    Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
                    EnableProperty: EVENT_ENABLE_PROPERTY_IGNORE_KEYWORD_0,
                    EnableFilterDesc: &mut descriptor,
                    FilterDescCount: 1,
                    ..Default::default()
                };
                let status = EnableTraceEx2(
                    session,
                    &DXGKRNL_PROVIDER,
                    EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                    LEVEL_INFORMATION,
                    0x800_0001,
                    0x1,
                    0,
                    Some(&parameters),
                );
                if status != ERROR_SUCCESS {
                    let _ = stop_session();
                    return Err(format!("could not listen to the graphics kernel ({})", status.0));
                }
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
        Ok(Self { reader: Some(reader), last_read: Instant::now(), latency })
    }

    /// Whether this counter also measures input latency.
    pub fn measures_latency(&self) -> bool {
        self.latency
    }

    /// Frames per second and latency of process `pid` since the last call.
    pub fn read(&mut self, pid: u32) -> FrameStats {
        let elapsed = self.last_read.elapsed().as_secs_f32();
        self.last_read = Instant::now();
        TARGET.store(pid, Ordering::Relaxed);
        let (fps, latency_ms, report) = {
            let Ok(mut state) = STATE.lock() else { return FrameStats::default() };
            let Some(state) = state.as_mut() else { return FrameStats::default() };
            let presents = std::mem::take(&mut state.presents);
            let fps = presents.get(&pid).filter(|_| elapsed > 0.2).map(|&frames| frames as f32 / elapsed);
            match state.latency.as_mut().filter(|l| l.target == pid) {
                Some(latency) => (fps, latency.take(), latency.missing_report()),
                None => (fps, None, None),
            }
        };
        // Written outside the lock: the event thread waits on it.
        if let Some(report) = report {
            crate::log::write(report);
        }
        FrameStats { fps, latency_ms }
    }
}

impl Drop for FpsCounter {
    fn drop(&mut self) {
        let _ = stop_session();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Ok(mut state) = STATE.lock() {
            *state = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: f64) -> i64 {
        (value * TICKS_PER_MS) as i64
    }

    #[test]
    fn latency_is_ping_to_start_plus_start_to_screen() {
        let mut latency = Latency::default();
        // Frame 7: ping at 0 ms, simulation starts at 4 ms, present at 10 ms, on screen at 20 ms.
        latency.on_reflex(b"PCLStatsInput", &[0; 4], ms(0.0));
        let event = |marker: u32, frame: u64| [marker.to_le_bytes().as_slice(), frame.to_le_bytes().as_slice()].concat();
        latency.on_reflex(b"PCLStatsEvent", &event(SIMULATION_START, 7), ms(4.0));
        latency.on_reflex(b"PCLStatsEvent", &event(PC_LATENCY_PING, 7), ms(5.0));
        latency.on_reflex(b"PCLStatsEvent", &event(MARKER_PRESENT_START, 7), ms(9.0));
        latency.on_present(1, ms(10.0));
        latency.on_queued(1, 42);
        latency.on_screen(42, ms(20.0));
        assert_eq!(latency.take(), Some(20.0));
        assert_eq!(latency.take(), None);

        // Frame 8 has no ping: the smoothed 4 ms is used with its own start (25 ms → 35 ms).
        latency.on_reflex(b"PCLStatsEvent", &event(SIMULATION_START, 8), ms(25.0));
        latency.on_reflex(b"PCLStatsEvent", &event(MARKER_PRESENT_START, 8), ms(30.0));
        latency.on_present(1, ms(31.0));
        latency.on_queued(1, 43);
        latency.on_screen(43, ms(35.0));
        assert_eq!(latency.take(), Some(14.0));
    }

    #[test]
    fn older_reflex_names_and_driver_threads_count_too() {
        let mut latency = Latency::default();
        let event = |marker: u32, frame: u64| [marker.to_le_bytes().as_slice(), frame.to_le_bytes().as_slice()].concat();
        latency.on_reflex(b"ReflexStatsInput", &[], ms(0.0));
        latency.on_reflex(b"ReflexStatsEvent", &event(SIMULATION_START, 3), ms(2.0));
        latency.on_reflex(b"ReflexStatsEvent", &event(PC_LATENCY_PING, 3), ms(3.0));
        latency.on_reflex(b"ReflexStatsEvent", &event(MARKER_PRESENT_START, 3), ms(6.0));
        // The game presents on thread 1, the driver queues the frame from thread 9.
        latency.on_present(1, ms(7.0));
        latency.on_queued(9, 50);
        latency.on_screen(50, ms(12.0));
        assert_eq!(latency.take(), Some(12.0));
    }

    #[test]
    fn frames_never_queued_or_shown_give_no_latency() {
        let mut latency = Latency::default();
        latency.on_present(1, ms(10.0));
        latency.on_screen(99, ms(20.0));
        assert_eq!(latency.take(), None);
    }
}
