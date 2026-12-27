//! The effects' stream on Linux via native PipeWire (`libpipewire-0.3.so.0`).
//!
//! Devices are discovered through `pw-dump` and audio runs directly inside
//! PipeWire's real-time graph (`pw_filter` with `PW_FILTER_FLAG_RT_PROCESS`),
//! with no PulseAudio layer or extra intermediate buffers.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use super::{Output, Status};
use crate::device::pipewire::{
    self, PW_FILTER_FLAG_RT_PROCESS, PW_FILTER_PORT_FLAG_MAP_BUFFERS, PW_FILTER_STATE_ERROR,
    PW_FILTER_STATE_PAUSED, PW_FILTER_STATE_STREAMING, PW_ID_ANY, PipeWireApi, PortKind,
    PwFilterEvents, PwLink, SPA_DIRECTION_INPUT, SPA_DIRECTION_OUTPUT, SpaIoPosition,
};
use crate::fx::rack;
use crate::tr;

/// 5.3 ms at 48 kHz. A larger period gives the plug-in chain enough time to
/// survive normal desktop scheduling jitter without making the path sluggish.
const DEFAULT_BUFFER_FRAMES: usize = 256;

pub const BUFFER_SIZES: [usize; 6] = [32, 64, 128, 256, 512, 1024];

pub fn buffer_frames(saved: Option<usize>) -> usize {
    saved
        .filter(|size| BUFFER_SIZES.contains(size))
        .unwrap_or(DEFAULT_BUFFER_FRAMES)
}

const STALL_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const DEFAULT_RATE: u32 = 48_000;
const LOOK: Duration = Duration::from_secs(1);
const RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

struct PipeWireFxState {
    api: &'static PipeWireApi,
    thread_loop: *mut c_void,
    in_port: *mut c_void,
    out_l: *mut c_void,
    out_r: *mut c_void,
    default_rate: u32,
    actual_rate: Arc<AtomicU32>,
    filter_state: AtomicI32,
    alive: Arc<AtomicBool>,
    progress: Arc<Progress>,
    last_error: Arc<Mutex<Option<String>>>,
}

fn wake_supervisor() {
    WAKE.notify_all();
}

unsafe extern "C" fn on_fx_state_changed(
    data: *mut c_void,
    _old: c_int,
    new_state: c_int,
    error: *const c_char,
) {
    // SAFETY: `data` points to heap-allocated `PipeWireFxState` dropped only after
    // `pw_filter_destroy` and `pw_thread_loop_destroy`.
    let state = unsafe { &*data.cast::<PipeWireFxState>() };
    state.filter_state.store(new_state, Ordering::Release);
    if new_state == PW_FILTER_STATE_ERROR {
        if let Ok(mut slot) = state.last_error.try_lock() {
            let msg = if error.is_null() {
                tr!("PipeWire stream failed")
            } else {
                unsafe { CStr::from_ptr(error) }
                    .to_string_lossy()
                    .into_owned()
            };
            *slot = Some(msg);
        }
        state.alive.store(false, Ordering::Release);
        WAKE.notify_all();
    }
    unsafe { (state.api.thread_loop_signal)(state.thread_loop, false) };
}

unsafe extern "C" fn on_fx_process(data: *mut c_void, position: *mut SpaIoPosition) {
    if position.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `data` stays alive until after `pw_filter_destroy` returns, and
        // `position` is valid for this RT cycle. No allocations or blocking locks here.
        let state = unsafe { &*data.cast::<PipeWireFxState>() };
        let clock = unsafe { &(*position).clock };
        let frames = clock.duration as usize;
        if frames == 0 {
            return;
        }
        let graph_rate = clock.rate.denom;
        let rate = if graph_rate > 0 {
            state.actual_rate.store(graph_rate, Ordering::Relaxed);
            f64::from(graph_rate)
        } else {
            f64::from(state.default_rate)
        };
        let in_ptr = if state.in_port.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { (state.api.filter_get_dsp_buffer)(state.in_port, frames as u32) }
        };
        let out_l_ptr = if state.out_l.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { (state.api.filter_get_dsp_buffer)(state.out_l, frames as u32) }
        };
        let out_r_ptr = if state.out_r.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { (state.api.filter_get_dsp_buffer)(state.out_r, frames as u32) }
        };
        let mut out_l = (!out_l_ptr.is_null())
            .then(|| unsafe { std::slice::from_raw_parts_mut(out_l_ptr.cast::<f32>(), frames) });
        let mut out_r = (!out_r_ptr.is_null())
            .then(|| unsafe { std::slice::from_raw_parts_mut(out_r_ptr.cast::<f32>(), frames) });
        let has_output = out_l.is_some() || out_r.is_some();

        if in_ptr.is_null() {
            if let Some(buf) = out_l.as_mut() {
                buf.fill(0.0);
            }
            if let Some(buf) = out_r.as_mut() {
                buf.fill(0.0);
            }
            return;
        }

        // SAFETY: PipeWire guarantees `frames` readable floats on a non-null DSP buffer.
        let input = unsafe { std::slice::from_raw_parts(in_ptr.cast::<f32>(), frames) };
        let processed = rack::process_with(
            frames,
            rate,
            |i| input[i],
            |i, sample| {
                if let Some(buf) = out_l.as_mut() {
                    buf[i] = sample;
                }
                if let Some(buf) = out_r.as_mut() {
                    buf[i] = sample;
                }
            },
        );
        if !processed {
            if let Some(buf) = out_l.as_mut() {
                buf.copy_from_slice(input);
            }
            if let Some(buf) = out_r.as_mut() {
                buf.copy_from_slice(input);
            }
        }
        state.progress.touch_input();
        if has_output {
            state.progress.touch_output();
        }
    }));
}

static FX_FILTER_EVENTS: PwFilterEvents = PwFilterEvents {
    version: pipewire::PW_VERSION_FILTER_EVENTS,
    destroy: None,
    state_changed: Some(on_fx_state_changed),
    io_changed: None,
    param_changed: None,
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_fx_process),
    drained: None,
    command: None,
};

struct PipeWireFxSession {
    api: &'static PipeWireApi,
    thread_loop: *mut c_void,
    filter: *mut c_void,
    links: Vec<PwLink>,
    loop_started: bool,
    actual_rate: Arc<AtomicU32>,
    _state: Box<PipeWireFxState>,
}

// SAFETY: constructed synchronously, torn down under the PipeWire thread loop lock
// before releasing callback state.
unsafe impl Send for PipeWireFxSession {}

impl PipeWireFxSession {
    fn open(
        sink: &str,
        source: &str,
        rate: u32,
        frames: usize,
        alive: Arc<AtomicBool>,
        progress: Arc<Progress>,
    ) -> Result<Self, String> {
        let api = PipeWireApi::get().map_err(|_| tr!("Could not load libpipewire-0.3.so.0"))?;
        let graph = pipewire::wait_for_nodes(
            &[(source, PortKind::Source, 1), (sink, PortKind::Sink, 1)],
            Duration::from_millis(500),
        )?;
        let (source_node_id, source_ports) = pipewire::resolve_source_ports(&graph, source)
            .ok_or_else(|| tr!("Connect your MiniFuse 1"))?;
        let source_port = source_ports[0].link_target();
        let (sink_node_id, sink_ports) = pipewire::resolve_sink_ports(&graph, sink)
            .ok_or_else(|| tr!("The output is not connected"))?;
        let sink_port_l = sink_ports[0].link_target();
        let sink_port_r = sink_ports.get(1).map(pipewire::PwPort::link_target);

        let actual_rate = Arc::new(AtomicU32::new(0));
        let last_error = Arc::new(Mutex::new(None));
        // SAFETY: handles are owned by `session` and released in strict order in `Drop`.
        unsafe {
            let thread_loop = (api.thread_loop_new)(c"vibefuse-fx-pw".as_ptr(), std::ptr::null());
            if thread_loop.is_null() {
                return Err(tr!("PipeWire stream failed"));
            }
            let state = Box::new(PipeWireFxState {
                api,
                thread_loop,
                in_port: std::ptr::null_mut(),
                out_l: std::ptr::null_mut(),
                out_r: std::ptr::null_mut(),
                default_rate: rate,
                actual_rate: Arc::clone(&actual_rate),
                filter_state: AtomicI32::new(0),
                alive: Arc::clone(&alive),
                progress,
                last_error: Arc::clone(&last_error),
            });
            let mut session = Self {
                api,
                thread_loop,
                filter: std::ptr::null_mut(),
                links: Vec::new(),
                loop_started: false,
                actual_rate,
                _state: state,
            };

            let latency = format!("{frames}/{rate}");
            let filter_props = api.make_props(&[
                ("media.type", "Audio"),
                ("media.category", "Filter"),
                ("media.role", "DSP"),
                ("application.name", "VibeFuse"),
                ("node.name", "vibefuse_effects"),
                ("node.description", "VibeFuse Effects"),
                ("node.latency", &latency),
                ("node.autoconnect", "false"),
            ])?;

            (api.thread_loop_lock)(thread_loop);
            let pw_loop = (api.thread_loop_get_loop)(thread_loop);
            let state_ptr = (&raw mut *session._state).cast::<c_void>();
            // `pw_filter_new_simple` takes ownership of `filter_props`.
            let filter = (api.filter_new_simple)(
                pw_loop,
                c"VibeFuse Effects".as_ptr(),
                filter_props,
                &FX_FILTER_EVENTS,
                state_ptr,
            );
            if filter.is_null() {
                (api.thread_loop_unlock)(thread_loop);
                return Err(tr!("PipeWire stream failed"));
            }
            session.filter = filter;

            let add_port = |direction: c_int, port_name: &str, channel: &str| {
                let props = api.make_props(&[
                    ("format.dsp", "32 bit float mono audio"),
                    ("port.name", port_name),
                    ("audio.channel", channel),
                ])?;
                // `pw_filter_add_port` takes ownership of `props`.
                let port = (api.filter_add_port)(
                    filter,
                    direction,
                    PW_FILTER_PORT_FLAG_MAP_BUFFERS,
                    size_of::<usize>(),
                    props,
                    std::ptr::null(),
                    0,
                );
                if port.is_null() {
                    return Err(tr!("PipeWire stream failed"));
                }
                Ok(port)
            };

            session._state.in_port = match add_port(SPA_DIRECTION_INPUT, "input", "MONO") {
                Ok(p) => p,
                Err(err) => {
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(err);
                }
            };
            session._state.out_l = match add_port(SPA_DIRECTION_OUTPUT, "output_FL", "FL") {
                Ok(p) => p,
                Err(err) => {
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(err);
                }
            };
            session._state.out_r = match add_port(SPA_DIRECTION_OUTPUT, "output_FR", "FR") {
                Ok(p) => p,
                Err(err) => {
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(err);
                }
            };

            if (api.filter_connect)(filter, PW_FILTER_FLAG_RT_PROCESS, std::ptr::null(), 0) < 0 {
                (api.thread_loop_unlock)(thread_loop);
                return Err(tr!("PipeWire stream failed"));
            }
            if (api.thread_loop_start)(thread_loop) < 0 {
                (api.thread_loop_unlock)(thread_loop);
                return Err(tr!("PipeWire stream failed"));
            }
            session.loop_started = true;

            let deadline = Instant::now() + CONNECT_TIMEOUT;
            let my_node_id = loop {
                if !alive.load(Ordering::Acquire) {
                    let msg = last_error
                        .try_lock()
                        .ok()
                        .and_then(|e| e.clone())
                        .unwrap_or_else(|| tr!("PipeWire stream failed"));
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(msg);
                }
                let nid = (api.filter_get_node_id)(filter);
                if session._state.filter_state.load(Ordering::Acquire) >= PW_FILTER_STATE_PAUSED
                    && nid != PW_ID_ANY
                {
                    break nid;
                }
                if Instant::now() >= deadline {
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(tr!("PipeWire did not respond"));
                }
                (api.thread_loop_timed_wait)(thread_loop, 1);
            };

            let core = (api.filter_get_core)(filter);
            if core.is_null() {
                (api.thread_loop_unlock)(thread_loop);
                return Err(tr!("PipeWire stream failed"));
            }
            let my_node = my_node_id.to_string();
            let src_node = source_node_id.to_string();
            let dst_node = sink_node_id.to_string();
            let bound_count = Arc::new(AtomicUsize::new(0));
            let mut desired = vec![
                (
                    src_node.as_str(),
                    source_port.as_str(),
                    my_node.as_str(),
                    "input",
                ),
                (
                    my_node.as_str(),
                    "output_FL",
                    dst_node.as_str(),
                    sink_port_l.as_str(),
                ),
            ];
            if let Some(ref right) = sink_port_r {
                desired.push((
                    my_node.as_str(),
                    "output_FR",
                    dst_node.as_str(),
                    right.as_str(),
                ));
            }
            let expected_links = desired.len();
            for (on, op, in_n, ip) in desired {
                match PwLink::create(
                    api,
                    thread_loop,
                    core,
                    on,
                    op,
                    in_n,
                    ip,
                    Arc::clone(&alive),
                    Arc::clone(&bound_count),
                    Arc::clone(&last_error),
                    Some(wake_supervisor),
                ) {
                    Ok(link) => session.links.push(link),
                    Err(err) => {
                        (api.thread_loop_unlock)(thread_loop);
                        return Err(err);
                    }
                }
            }

            while bound_count.load(Ordering::Acquire) < expected_links
                || session._state.filter_state.load(Ordering::Acquire) < PW_FILTER_STATE_STREAMING
            {
                if !alive.load(Ordering::Acquire) {
                    let msg = last_error
                        .try_lock()
                        .ok()
                        .and_then(|e| e.clone())
                        .unwrap_or_else(|| tr!("PipeWire stream failed"));
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(msg);
                }
                if Instant::now() >= deadline {
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(tr!("PipeWire did not respond"));
                }
                (api.thread_loop_timed_wait)(thread_loop, 1);
            }
            (api.thread_loop_unlock)(thread_loop);
            Ok(session)
        }
    }

    fn actual_rate(&self) -> u32 {
        self.actual_rate.load(Ordering::Relaxed)
    }
}

impl Drop for PipeWireFxSession {
    fn drop(&mut self) {
        // SAFETY: strict teardown order prevents RT callbacks or proxy events from
        // touching freed Rust allocations.
        unsafe {
            if !self.thread_loop.is_null() {
                (self.api.thread_loop_lock)(self.thread_loop);
                for link in &mut self.links {
                    link.destroy(self.api);
                }
                self.links.clear();
                if !self.filter.is_null() {
                    (self.api.filter_destroy)(self.filter);
                    self.filter = std::ptr::null_mut();
                }
                (self.api.thread_loop_unlock)(self.thread_loop);
                if self.loop_started {
                    (self.api.thread_loop_stop)(self.thread_loop);
                    self.loop_started = false;
                }
                (self.api.thread_loop_destroy)(self.thread_loop);
                self.thread_loop = std::ptr::null_mut();
            }
        }
    }
}

struct Progress {
    base: Instant,
    input_ms: AtomicU64,
    output_ms: AtomicU64,
}

impl Progress {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            input_ms: AtomicU64::new(0),
            output_ms: AtomicU64::new(0),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.base.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn mark_ready(&self) {
        let now = self.elapsed_ms();
        self.input_ms.store(now, Ordering::Relaxed);
        self.output_ms.store(now, Ordering::Relaxed);
    }

    fn touch_input(&self) {
        self.input_ms.store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn touch_output(&self) {
        self.output_ms.store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn fresh(&self, timeout: Duration) -> bool {
        self.fresh_at(Instant::now(), timeout)
    }

    fn fresh_at(&self, now: Instant, timeout: Duration) -> bool {
        let elapsed = now
            .saturating_duration_since(self.base)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let timeout = timeout.as_millis().min(u128::from(u64::MAX)) as u64;
        let input_age = elapsed.saturating_sub(self.input_ms.load(Ordering::Relaxed));
        let output_age = elapsed.saturating_sub(self.output_ms.load(Ordering::Relaxed));
        input_age <= timeout && output_age <= timeout
    }
}

struct Shared {
    wanted: Option<String>,
    frames: usize,
    refresh: bool,
    restart: bool,
    outputs: Vec<Output>,
    status: Status,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    wanted: None,
    frames: DEFAULT_BUFFER_FRAMES,
    refresh: false,
    restart: false,
    outputs: Vec::new(),
    status: Status {
        rate: None,
        problem: None,
    },
});
static WAKE: Condvar = Condvar::new();
static THREAD: Once = Once::new();

fn shared() -> std::sync::MutexGuard<'static, Shared> {
    SHARED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn start_thread() {
    THREAD.call_once(|| {
        let _ = thread::Builder::new()
            .name("vibefuse-effects".into())
            .spawn(run);
    });
}

/// The sink name to play on, or `None` to stop.
pub fn set(output: Option<&str>, frames: usize) {
    let mut shared = shared();
    let changed = shared.wanted.as_deref() != output || shared.frames != frames;
    if changed {
        shared.wanted = output.map(str::to_owned);
        shared.frames = frames;
        shared.restart = true;
        WAKE.notify_all();
    }
    drop(shared);
    if output.is_some() {
        start_thread();
    }
}

pub fn tick() {}

/// Reopens the selected output, including when the same one is picked again.
pub fn restart() {
    let mut state = shared();
    state.restart = true;
    WAKE.notify_all();
    drop(state);
    start_thread();
}

/// Asks for the list of outputs; it arrives in [`outputs`] shortly.
pub fn refresh() {
    shared().refresh = true;
    WAKE.notify_all();
    start_thread();
}

pub fn outputs() -> Vec<Output> {
    shared().outputs.clone()
}

pub fn status() -> Status {
    shared().status.clone()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceInfo {
    name: String,
    rate: u32,
}

fn list_sinks() -> Result<Vec<Output>, String> {
    let graph = pipewire::query_graph().map_err(|_| tr!("PipeWire is not available"))?;
    Ok(pipewire::list_audio_sinks(&graph)
        .into_iter()
        .map(|(id, name)| Output { id, name })
        .collect())
}

fn find_minifuse_source() -> Result<Option<SourceInfo>, String> {
    let graph = pipewire::query_graph().map_err(|_| tr!("PipeWire is not available"))?;
    Ok(
        pipewire::find_minifuse_source(&graph, "").map(|node| SourceInfo {
            name: node.node_name.clone(),
            rate: node.rate.unwrap_or(DEFAULT_RATE),
        }),
    )
}

fn run() {
    let mut running: Option<Running> = None;
    let mut retry: Option<Instant> = None;
    let mut failures = 0usize;
    let mut seen: Option<String> = None;
    let mut listed = false;
    loop {
        let (wanted, frames, refresh, restart) = {
            let mut shared = shared();
            if listed && !shared.refresh && !shared.restart && shared.wanted == seen {
                shared = WAKE
                    .wait_timeout(shared, LOOK)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
            (
                shared.wanted.clone(),
                shared.frames,
                std::mem::take(&mut shared.refresh),
                std::mem::take(&mut shared.restart),
            )
        };
        seen = wanted.clone();
        let mut list_error = None;
        if refresh || !listed {
            match list_sinks() {
                Ok(outputs) => {
                    shared().outputs = outputs;
                }
                Err(error) => {
                    shared().outputs.clear();
                    list_error = Some(error);
                }
            }
            listed = true;
        }
        if restart
            || running
                .as_ref()
                .is_some_and(|r| Some(&r.sink) != wanted.as_ref() || !r.healthy())
        {
            running = None;
            retry = None;
            failures = 0;
        }
        let Some(sink) = wanted else {
            retry = None;
            failures = 0;
            if let Some(problem) = list_error {
                shared().status = Status {
                    rate: None,
                    problem: Some(problem),
                };
            } else if refresh {
                shared().status = Status::default();
            }
            continue;
        };
        if running.is_some() || retry.is_some_and(|at| Instant::now() < at) {
            continue;
        }
        let status = match Running::start(&sink, frames) {
            Ok(started) => {
                let rate = f64::from(started.rate);
                running = Some(started);
                retry = None;
                failures = 0;
                Status {
                    rate: Some(rate),
                    problem: None,
                }
            }
            Err(problem) => {
                let delay = RETRIES[failures.min(RETRIES.len() - 1)];
                failures = failures.saturating_add(1);
                retry = Some(Instant::now() + delay);
                Status {
                    rate: None,
                    problem: Some(problem),
                }
            }
        };
        shared().status = status;
    }
}

struct Running {
    sink: String,
    source: SourceInfo,
    rate: u32,
    alive: Arc<AtomicBool>,
    progress: Arc<Progress>,
    session: PipeWireFxSession,
}

impl Running {
    fn start(sink: &str, frames: usize) -> Result<Self, String> {
        let _ = PipeWireApi::get().map_err(|_| tr!("Could not load libpipewire-0.3.so.0"))?;
        let sinks = list_sinks()?;
        if !sinks.iter().any(|s| s.id == sink) {
            return Err(tr!("The output is not connected"));
        }
        let source = find_minifuse_source()?.ok_or_else(|| tr!("Connect your MiniFuse 1"))?;
        let rate = source.rate;
        let alive = Arc::new(AtomicBool::new(true));
        let progress = Arc::new(Progress::new());
        let session = PipeWireFxSession::open(
            sink,
            &source.name,
            rate,
            frames,
            Arc::clone(&alive),
            Arc::clone(&progress),
        )?;
        progress.mark_ready();
        let observed = session.actual_rate();
        let active_rate = if observed > 0 { observed } else { rate };
        Ok(Self {
            sink: sink.to_owned(),
            source,
            rate: active_rate,
            alive,
            progress,
            session,
        })
    }

    fn healthy(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) || !self.progress.fresh(STALL_TIMEOUT) {
            return false;
        }
        let observed = self.session.actual_rate();
        if observed > 0 && observed != self.rate {
            return false;
        }
        let Ok(graph) = pipewire::query_graph() else {
            return false;
        };
        if !graph
            .get(&self.sink)
            .is_some_and(|n| matches!(n.media_class.as_str(), "Audio/Sink" | "Audio/Duplex"))
        {
            return false;
        }
        pipewire::find_minifuse_source(&graph, "")
            .is_some_and(|src| src.node_name == self.source.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_frames_validates_supported_sizes() {
        assert_eq!(buffer_frames(None), DEFAULT_BUFFER_FRAMES);
        assert_eq!(buffer_frames(Some(999)), DEFAULT_BUFFER_FRAMES);
        for size in BUFFER_SIZES {
            assert_eq!(buffer_frames(Some(size)), size);
        }
    }

    #[test]
    fn progress_detects_a_stalled_input_or_output() {
        let start = Instant::now();
        let progress = Progress {
            base: start,
            input_ms: AtomicU64::new(100),
            output_ms: AtomicU64::new(100),
        };
        let timeout = Duration::from_secs(3);
        assert!(progress.fresh_at(start + Duration::from_secs(3), timeout));
        assert!(!progress.fresh_at(start + Duration::from_millis(3_101), timeout));
        progress.input_ms.store(3_200, Ordering::Relaxed);
        assert!(!progress.fresh_at(start + Duration::from_secs(4), timeout));
        progress.output_ms.store(3_200, Ordering::Relaxed);
        assert!(progress.fresh_at(start + Duration::from_secs(4), timeout));
        assert!(!progress.fresh_at(start + Duration::from_millis(6_201), timeout));
        progress.output_ms.store(6_300, Ordering::Relaxed);
        assert!(!progress.fresh_at(start + Duration::from_millis(6_300), timeout));
        progress.input_ms.store(6_300, Ordering::Relaxed);
        assert!(progress.fresh_at(start + Duration::from_millis(6_300), timeout));
    }

    #[test]
    #[ignore = "needs a local PipeWire server"]
    fn live_pipewire_fx_passes_audio_and_recovers_after_stall() {
        use crate::device::pipewire::PwNodeProxy;
        use crate::fx::graph::{AudioBuffers, AudioProcessor};
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};

        struct StallOnceGain {
            gain: f32,
            stall: Arc<AtomicBool>,
        }

        impl AudioProcessor for StallOnceGain {
            fn activate(&mut self, _: f64, _: usize, _: usize) -> Result<(), String> {
                Ok(())
            }

            fn process(&mut self, buffers: &mut AudioBuffers<'_>) {
                if self.stall.swap(false, Ordering::AcqRel) {
                    thread::sleep(Duration::from_millis(50));
                }
                for ch in 0..buffers.channel_count() {
                    for sample in buffers.channel(ch) {
                        *sample *= self.gain;
                    }
                }
            }
        }

        struct RackGuard;
        impl Drop for RackGuard {
            fn drop(&mut self) {
                rack::set_enabled(false);
                rack::lock().inserts.clear();
            }
        }

        let frames =
            std::env::var("VIBEFUSE_TEST_FRAMES").map_or(128, |value| value.parse().unwrap());
        let pfx = format!("vf_fx_test_{}_{}", std::process::id(), frames);
        let in_sink = format!("{pfx}_in");
        let out_sink = format!("{pfx}_out");
        let api = PipeWireApi::get().unwrap();
        let node_alive = Arc::new(AtomicBool::new(true));
        let last_error = Arc::new(Mutex::new(None));
        let bound = Arc::new(AtomicUsize::new(0));

        let (tl, ctx, core, nodes) = unsafe {
            let tl = (api.thread_loop_new)(c"vf-fx-test-nodes".as_ptr(), std::ptr::null());
            assert!(!tl.is_null());
            let ctx = (api.context_new)((api.thread_loop_get_loop)(tl), std::ptr::null_mut(), 0);
            assert!(!ctx.is_null());
            (api.thread_loop_lock)(tl);
            let core = (api.context_connect)(ctx, std::ptr::null_mut(), 0);
            assert!(!core.is_null());
            let nodes = vec![
                PwNodeProxy::create_adapter(
                    api,
                    tl,
                    core,
                    &[
                        ("factory.name", "support.null-audio-sink"),
                        ("node.name", in_sink.as_str()),
                        ("node.description", "FX Test Input"),
                        ("media.class", "Audio/Sink"),
                        ("audio.channels", "2"),
                        ("audio.position", "FL,FR"),
                    ],
                    Arc::clone(&node_alive),
                    Arc::clone(&bound),
                    Arc::clone(&last_error),
                )
                .unwrap(),
                PwNodeProxy::create_adapter(
                    api,
                    tl,
                    core,
                    &[
                        ("factory.name", "support.null-audio-sink"),
                        ("node.name", out_sink.as_str()),
                        ("node.description", "FX Test Output"),
                        ("media.class", "Audio/Sink"),
                        ("audio.channels", "2"),
                        ("audio.position", "FL,FR"),
                    ],
                    Arc::clone(&node_alive),
                    Arc::clone(&bound),
                    Arc::clone(&last_error),
                )
                .unwrap(),
            ];
            assert_eq!((api.thread_loop_start)(tl), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while bound.load(Ordering::Acquire) < 2 {
                assert!(node_alive.load(Ordering::Acquire), "test sink failed");
                assert!(Instant::now() < deadline, "test sink bind timed out");
                (api.thread_loop_timed_wait)(tl, 1);
            }
            (api.thread_loop_unlock)(tl);
            (tl, ctx, core, nodes)
        };

        let _turn = rack::tests::TURN.lock().unwrap_or_else(|p| p.into_inner());
        let stall = Arc::new(AtomicBool::new(false));
        let _guard = RackGuard;
        {
            let mut r = rack::lock();
            r.inserts = vec![rack::Insert::new(
                1,
                Box::new(StallOnceGain {
                    gain: 2.0,
                    stall: Arc::clone(&stall),
                }),
                false,
                false,
            )];
            assert!(r.activate(48_000.0).is_empty());
        }
        rack::set_enabled(true);

        let stop_feed = Arc::new(AtomicBool::new(false));
        let stop_feed_flag = Arc::clone(&stop_feed);
        let in_target = in_sink.clone();
        let feeder = thread::spawn(move || {
            let mut child = Command::new("pw-cat")
                .args([
                    "--playback",
                    "--target",
                    &in_target,
                    "--rate=48000",
                    "--channels=2",
                    "--format=f32",
                    "--raw",
                    "-",
                ])
                .stdin(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut chunk = Vec::with_capacity(4800 * 8);
            for _ in 0..4800 {
                chunk.extend_from_slice(&0.125f32.to_le_bytes());
                chunk.extend_from_slice(&0.125f32.to_le_bytes());
            }
            while !stop_feed_flag.load(Ordering::Relaxed) {
                if stdin.write_all(&chunk).is_err() {
                    break;
                }
            }
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
        });

        let alive = Arc::new(AtomicBool::new(true));
        let progress = Arc::new(Progress::new());
        let addr = format!("{in_sink}.monitor");
        let session = PipeWireFxSession::open(
            &out_sink,
            &addr,
            48_000,
            frames,
            Arc::clone(&alive),
            Arc::clone(&progress),
        )
        .unwrap();

        let mut capture = Command::new("pw-cat")
            .args([
                "--record",
                "--target",
                &out_sink,
                "--rate=48000",
                "--channels=2",
                "--format=f32",
                "--raw",
                "-P",
                "{ stream.capture.sink=true }",
                "-",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdout = capture.stdout.take().unwrap();
        let reader = thread::spawn(move || {
            let mut audio = Vec::new();
            let _ = stdout.read_to_end(&mut audio);
            audio
        });

        thread::sleep(Duration::from_millis(600));
        stall.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(1_600));

        stop_feed.store(true, Ordering::Relaxed);
        let _ = capture.kill();
        let _ = capture.wait();
        feeder.join().unwrap();
        let audio = reader.join().unwrap();
        assert!(alive.load(Ordering::Acquire), "PipeWire filter died");
        assert!(
            progress.fresh(STALL_TIMEOUT),
            "PipeWire filter stopped progressing"
        );
        assert_eq!(session.actual_rate(), 48_000);
        drop(session);

        unsafe {
            (api.thread_loop_lock)(tl);
            for mut node in nodes {
                node.destroy(api);
            }
            (api.core_disconnect)(core);
            (api.context_destroy)(ctx);
            (api.thread_loop_unlock)(tl);
            (api.thread_loop_stop)(tl);
            (api.thread_loop_destroy)(tl);
        }

        let samples = audio.as_chunks::<4>().0;
        assert!(samples.len() >= 96_000, "not enough audio captured");
        let audible = samples[samples.len() - 96_000..]
            .iter()
            .filter(|sample| (f32::from_le_bytes(**sample) - 0.25).abs() < 0.03)
            .count();
        assert!(
            audible >= 81_600,
            "only {audible}/96000 processed samples near 0.25 on output"
        );
    }
}
