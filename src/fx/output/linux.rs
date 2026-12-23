//! The effects' stream on Linux via PipeWire / PulseAudio (`pipewire-pulse`
//! or PulseAudio). Devices are discovered through `pactl` (JSON with plain-text
//! fallback for older versions) and audio runs through dynamically loaded
//! `libpulse-simple.so.0` on a dedicated thread so building needs no audio
//! development headers.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::ManuallyDrop;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{Output, Status};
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

const OUTPUT_LATENCY_LIMIT: u64 = 250_000;
const LATENCY_CHECK_PERIOD: Duration = Duration::from_secs(2);
const DEFAULT_RATE: u32 = 48_000;
const LOOK: Duration = Duration::from_secs(1);
const RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

const PA_STREAM_PLAYBACK: c_int = 1;
const PA_STREAM_RECORD: c_int = 2;
#[cfg(target_endian = "big")]
const PA_SAMPLE_FLOAT32NE: c_int = 6;
#[cfg(not(target_endian = "big"))]
const PA_SAMPLE_FLOAT32NE: c_int = 5;

#[repr(C)]
#[derive(Clone, Copy)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNewFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    c_int,
    *const c_char,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
    *const PaBufferAttr,
    *mut c_int,
) -> *mut c_void;
type PaSimpleFreeFn = unsafe extern "C" fn(*mut c_void);
type PaSimpleReadFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_int) -> c_int;
type PaSimpleWriteFn = unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int;
type PaSimpleGetLatencyFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> u64;
type PaStrerrorFn = unsafe extern "C" fn(c_int) -> *const c_char;

struct PulseApi {
    _simple_lib: ManuallyDrop<libloading::Library>,
    _pulse_lib: Option<ManuallyDrop<libloading::Library>>,
    new: PaSimpleNewFn,
    free: PaSimpleFreeFn,
    read: PaSimpleReadFn,
    write: PaSimpleWriteFn,
    get_latency: PaSimpleGetLatencyFn,
    strerror: Option<PaStrerrorFn>,
}

// SAFETY: loaded function pointers remain valid for the process lifetime;
// `pa_simple` handles themselves are confined to the single audio thread.
unsafe impl Send for PulseApi {}
unsafe impl Sync for PulseApi {}

impl PulseApi {
    fn get() -> Result<&'static Self, String> {
        static API: OnceLock<Result<PulseApi, String>> = OnceLock::new();
        match API.get_or_init(Self::load) {
            Ok(api) => Ok(api),
            Err(error) => Err(error.clone()),
        }
    }

    fn load() -> Result<Self, String> {
        // SAFETY: loading system PulseAudio client library (also provided by pipewire-pulse).
        unsafe {
            let simple_lib = libloading::Library::new("libpulse-simple.so.0")
                .map_err(|_| tr!("Could not load libpulse-simple.so.0"))?;
            let load_sym = |name: &[u8]| {
                simple_lib
                    .get::<*const c_void>(name)
                    .map(|sym| *sym)
                    .map_err(|e| format!("libpulse-simple symbol: {e}"))
            };
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(load_sym($name)?)
                };
            }
            let pulse_lib = libloading::Library::new("libpulse.so.0").ok();
            let strerror = pulse_lib.as_ref().and_then(|lib| {
                lib.get::<*const c_void>(b"pa_strerror\0")
                    .ok()
                    .map(|s| std::mem::transmute::<*const c_void, PaStrerrorFn>(*s))
            });
            Ok(Self {
                new: sym!(b"pa_simple_new\0", PaSimpleNewFn),
                free: sym!(b"pa_simple_free\0", PaSimpleFreeFn),
                read: sym!(b"pa_simple_read\0", PaSimpleReadFn),
                write: sym!(b"pa_simple_write\0", PaSimpleWriteFn),
                get_latency: sym!(b"pa_simple_get_latency\0", PaSimpleGetLatencyFn),
                strerror,
                _simple_lib: ManuallyDrop::new(simple_lib),
                _pulse_lib: pulse_lib.map(ManuallyDrop::new),
            })
        }
    }

    fn error_text(&self, code: c_int) -> String {
        if let Some(strerror) = self.strerror {
            // SAFETY: `pa_strerror` returns a static NUL-terminated string.
            let ptr = unsafe { strerror(code) };
            if !ptr.is_null() {
                // SAFETY: non-null static C string from libpulse.
                return unsafe { CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned();
            }
        }
        format!("PulseAudio error {code}")
    }
}

struct PaSimple {
    api: &'static PulseApi,
    ptr: *mut c_void,
}

// SAFETY: only one thread reads or writes a given handle at a time, and the
// handle is only freed after the audio thread exits.
unsafe impl Send for PaSimple {}

impl PaSimple {
    fn open(
        api: &'static PulseApi,
        dir: c_int,
        device: &str,
        stream_name: &str,
        spec: &PaSampleSpec,
        attr: &PaBufferAttr,
    ) -> Result<Self, String> {
        let app_name = c"VibeFuse";
        let dev = CString::new(device).map_err(|_| "invalid audio device name".to_owned())?;
        let stream =
            CString::new(stream_name).map_err(|_| "invalid audio stream name".to_owned())?;
        let mut error: c_int = 0;
        // SAFETY: all pointers are valid and NUL-terminated for the duration of the call.
        let ptr = unsafe {
            (api.new)(
                std::ptr::null(),
                app_name.as_ptr(),
                dir,
                dev.as_ptr(),
                stream.as_ptr(),
                spec,
                std::ptr::null(),
                attr,
                &mut error,
            )
        };
        if ptr.is_null() {
            return Err(api.error_text(error));
        }
        Ok(Self { api, ptr })
    }
}

impl Drop for PaSimple {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was returned by `pa_simple_new` and freed once.
            unsafe { (self.api.free)(self.ptr) };
        }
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
pub(crate) struct SourceInfo {
    pub name: String,
    pub rate: u32,
    pub channels: usize,
}

#[derive(Deserialize)]
struct PactlDevice {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    sample_specification: String,
    #[serde(default)]
    properties: HashMap<String, String>,
}

fn run_pactl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("pactl")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|_| tr!("PipeWire / PulseAudio is not available"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            tr!("PipeWire / PulseAudio is not available")
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn list_sinks() -> Result<Vec<Output>, String> {
    if let Ok(json) = run_pactl(&["-f", "json", "list", "sinks"])
        && let Ok(mut outputs) = parse_pactl_sinks_json(&json)
    {
        outputs
            .retain(|o| !crate::device::linux_mixer::INTERNAL_BUS_SINKS.contains(&o.id.as_str()));
        outputs.sort_by_key(|o| o.name.to_lowercase());
        return Ok(outputs);
    }
    let text = run_pactl(&["list", "sinks"])?;
    let mut outputs = parse_pactl_sinks_text(&text);
    outputs.retain(|o| !crate::device::linux_mixer::INTERNAL_BUS_SINKS.contains(&o.id.as_str()));
    outputs.sort_by_key(|o| o.name.to_lowercase());
    Ok(outputs)
}

fn find_minifuse_source() -> Result<Option<SourceInfo>, String> {
    if let Ok(json) = run_pactl(&["-f", "json", "list", "sources"])
        && let Ok(sources) = parse_pactl_sources_json(&json)
    {
        return Ok(sources);
    }
    let text = run_pactl(&["list", "sources"])?;
    Ok(parse_pactl_sources_text(&text))
}

pub(crate) fn parse_pactl_sinks_json(json: &str) -> Result<Vec<Output>, serde_json::Error> {
    let devices: Vec<PactlDevice> = serde_json::from_str(json)?;
    Ok(devices
        .into_iter()
        .filter(|d| !d.name.is_empty())
        .map(|d| Output {
            name: if d.description.is_empty() {
                d.name.clone()
            } else {
                d.description
            },
            id: d.name,
        })
        .collect())
}

pub(crate) fn parse_pactl_sources_json(
    json: &str,
) -> Result<Option<SourceInfo>, serde_json::Error> {
    let devices: Vec<PactlDevice> = serde_json::from_str(json)?;
    Ok(find_minifuse_in_devices(&devices))
}

fn find_minifuse_in_devices(devices: &[PactlDevice]) -> Option<SourceInfo> {
    devices
        .iter()
        .filter(|d| {
            if d.name.is_empty()
                || d.name.ends_with(".monitor")
                || d.properties
                    .get("device.class")
                    .is_some_and(|c| c.eq_ignore_ascii_case("monitor"))
            {
                return false;
            }
            let vendor = d
                .properties
                .get("device.vendor.id")
                .map(|v| v.trim_start_matches("0x"));
            let product = d
                .properties
                .get("device.product.id")
                .map(|v| v.trim_start_matches("0x"));
            let id_match = vendor.is_some_and(|v| v.eq_ignore_ascii_case("1c75"))
                && product.is_some_and(|p| p.eq_ignore_ascii_case("af80"));
            let prop_match = |key: &str| {
                d.properties
                    .get(key)
                    .is_some_and(|v| v.to_ascii_lowercase().contains("minifuse"))
            };
            let name_match = d.name.to_ascii_lowercase().contains("minifuse")
                || d.description.to_ascii_lowercase().contains("minifuse")
                || prop_match("device.product.name")
                || prop_match("alsa.card_name");
            id_match || name_match
        })
        .max_by_key(|d| {
            let low = d.name.to_ascii_lowercase();
            let desc = d.description.to_ascii_lowercase();
            (
                low.contains("__mic__") || desc.contains("mic/line/inst"),
                !low.contains("line2") && !desc.contains("loopback"),
            )
        })
        .map(|d| {
            let (spec_rate, spec_channels) = parse_sample_spec(&d.sample_specification);
            let rate = d
                .properties
                .get("audio.rate")
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&r| r > 0)
                .or(spec_rate)
                .unwrap_or(DEFAULT_RATE);
            let channels = d
                .properties
                .get("audio.channels")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&c| c > 0)
                .or(spec_channels)
                .unwrap_or(2)
                .clamp(1, 2);
            SourceInfo {
                name: d.name.clone(),
                rate,
                channels,
            }
        })
}

fn parse_sample_spec(spec: &str) -> (Option<u32>, Option<usize>) {
    let mut rate = None;
    let mut channels = None;
    for token in spec.split_whitespace() {
        if let Some(ch) = token
            .strip_suffix("ch")
            .and_then(|n| n.parse::<usize>().ok())
            && ch > 0
        {
            channels = Some(ch);
        } else if let Some(hz) = token.strip_suffix("Hz").and_then(|n| n.parse::<u32>().ok())
            && hz > 0
        {
            rate = Some(hz);
        }
    }
    (rate, channels)
}

pub(crate) fn parse_pactl_sinks_text(text: &str) -> Vec<Output> {
    parse_pactl_devices_text(text, "Sink #")
        .into_iter()
        .filter(|d| !d.name.is_empty())
        .map(|d| Output {
            name: if d.description.is_empty() {
                d.name.clone()
            } else {
                d.description
            },
            id: d.name,
        })
        .collect()
}

pub(crate) fn parse_pactl_sources_text(text: &str) -> Option<SourceInfo> {
    let devices = parse_pactl_devices_text(text, "Source #");
    find_minifuse_in_devices(&devices)
}

fn parse_pactl_devices_text(text: &str, header: &str) -> Vec<PactlDevice> {
    let mut devices = Vec::new();
    let mut current: Option<PactlDevice> = None;
    let mut in_props = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(header) {
            if let Some(dev) = current.take() {
                devices.push(dev);
            }
            current = Some(PactlDevice {
                name: String::new(),
                description: String::new(),
                sample_specification: String::new(),
                properties: HashMap::new(),
            });
            in_props = false;
            continue;
        }
        let Some(dev) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = trimmed.strip_prefix("Name:") {
            dev.name = rest.trim().to_owned();
            in_props = false;
        } else if let Some(rest) = trimmed.strip_prefix("Description:") {
            dev.description = rest.trim().to_owned();
            in_props = false;
        } else if let Some(rest) = trimmed.strip_prefix("Sample Specification:") {
            dev.sample_specification = rest.trim().to_owned();
            in_props = false;
        } else if trimmed == "Properties:" {
            in_props = true;
        } else if in_props && let Some((key, value)) = trimmed.split_once('=') {
            let value = value.trim().trim_matches('"');
            dev.properties
                .insert(key.trim().to_owned(), value.to_owned());
        } else if !trimmed.is_empty() && !line.starts_with("\t\t") {
            in_props = false;
        }
    }
    if let Some(dev) = current {
        devices.push(dev);
    }
    devices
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
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Running {
    fn start(sink: &str, frames: usize) -> Result<Self, String> {
        let api = PulseApi::get()?;
        let sinks = list_sinks()?;
        if !sinks.iter().any(|s| s.id == sink) {
            return Err(tr!("The output is not connected"));
        }
        let source = find_minifuse_source()?.ok_or_else(|| tr!("Connect your MiniFuse 1"))?;
        let rate = source.rate;
        let in_channels = source.channels;
        let in_spec = PaSampleSpec {
            format: PA_SAMPLE_FLOAT32NE,
            rate,
            channels: in_channels as u8,
        };
        let out_spec = PaSampleSpec {
            format: PA_SAMPLE_FLOAT32NE,
            rate,
            channels: 2,
        };
        let in_frag = (frames * in_channels * size_of::<f32>()) as u32;
        let in_attr = PaBufferAttr {
            maxlength: in_frag * 4,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: in_frag,
        };
        let out_block = (frames * 2 * size_of::<f32>()) as u32;
        let out_attr = PaBufferAttr {
            maxlength: out_block * 8,
            tlength: out_block * 4,
            prebuf: 0,
            minreq: out_block,
            fragsize: u32::MAX,
        };
        let record = PaSimple::open(
            api,
            PA_STREAM_RECORD,
            &source.name,
            "VibeFuse Effects Input",
            &in_spec,
            &in_attr,
        )?;
        let playback = PaSimple::open(
            api,
            PA_STREAM_PLAYBACK,
            sink,
            "VibeFuse Effects Output",
            &out_spec,
            &out_attr,
        )?;

        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::clone(&stop);
        let alive_flag = Arc::clone(&alive);
        let worker = thread::Builder::new()
            .name("vibefuse-effects-audio".into())
            .spawn(move || {
                audio_loop(record, playback, rate, in_channels, frames, &stop_flag);
                alive_flag.store(false, Ordering::Relaxed);
            })
            .map_err(|e| format!("effects audio thread: {e}"))?;

        Ok(Self {
            sink: sink.to_owned(),
            source,
            rate,
            stop,
            alive,
            worker: Some(worker),
        })
    }

    fn healthy(&self) -> bool {
        if !self.alive.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(sinks) = list_sinks() else {
            return false;
        };
        if !sinks.iter().any(|s| s.id == self.sink) {
            return false;
        }
        matches!(find_minifuse_source(), Ok(Some(src)) if src == self.source)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn audio_loop(
    record: PaSimple,
    playback: PaSimple,
    rate: u32,
    in_channels: usize,
    frames: usize,
    stop: &AtomicBool,
) {
    let mut in_buf = vec![0.0f32; frames * in_channels];
    let mut out_buf = vec![0.0f32; frames * 2];
    let in_bytes = in_buf.len() * size_of::<f32>();
    let out_bytes = out_buf.len() * size_of::<f32>();
    let mut error: c_int = 0;
    let rate_f64 = f64::from(rate);
    let mut next_latency_check = Instant::now() + LATENCY_CHECK_PERIOD;

    while !stop.load(Ordering::Relaxed) {
        // SAFETY: `record.ptr` is live on this thread and `in_buf` has `in_bytes` bytes.
        let read_rc = unsafe {
            (record.api.read)(record.ptr, in_buf.as_mut_ptr().cast(), in_bytes, &mut error)
        };
        if read_rc < 0 {
            break;
        }
        let processed = rack::process_with(
            frames,
            rate_f64,
            |i| in_buf[i * in_channels],
            |i, sample| {
                out_buf[i * 2] = sample;
                out_buf[i * 2 + 1] = sample;
            },
        );
        if !processed {
            for i in 0..frames {
                let dry = in_buf[i * in_channels];
                out_buf[i * 2] = dry;
                out_buf[i * 2 + 1] = dry;
            }
        }
        // SAFETY: `playback.ptr` is live on this thread and `out_buf` has `out_bytes` bytes.
        let write_rc = unsafe {
            (playback.api.write)(playback.ptr, out_buf.as_ptr().cast(), out_bytes, &mut error)
        };
        if write_rc < 0 {
            break;
        }
        if Instant::now() >= next_latency_check {
            let latency = unsafe { (playback.api.get_latency)(playback.ptr, &mut error) };
            if error < 0 || latency == u64::MAX || latency > OUTPUT_LATENCY_LIMIT {
                break;
            }
            next_latency_check = Instant::now() + LATENCY_CHECK_PERIOD;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn pulse_abi_layouts_match_headers() {
        assert_eq!(size_of::<PaSampleSpec>(), 12);
        assert_eq!(offset_of!(PaSampleSpec, format), 0);
        assert_eq!(offset_of!(PaSampleSpec, rate), 4);
        assert_eq!(offset_of!(PaSampleSpec, channels), 8);
        assert_eq!(size_of::<PaBufferAttr>(), 20);
        assert_eq!(offset_of!(PaBufferAttr, maxlength), 0);
        assert_eq!(offset_of!(PaBufferAttr, tlength), 4);
        assert_eq!(offset_of!(PaBufferAttr, prebuf), 8);
        assert_eq!(offset_of!(PaBufferAttr, minreq), 12);
        assert_eq!(offset_of!(PaBufferAttr, fragsize), 16);
    }

    #[test]
    fn parses_pactl_sinks_json() {
        let json = r#"[
            { "name": "auto_null", "description": "Dummy Output" },
            { "name": "alsa_output.mf1", "description": "" }
        ]"#;
        let parsed = parse_pactl_sinks_json(json).unwrap();
        assert_eq!(
            parsed,
            vec![
                Output {
                    id: "auto_null".into(),
                    name: "Dummy Output".into(),
                },
                Output {
                    id: "alsa_output.mf1".into(),
                    name: "alsa_output.mf1".into(),
                },
            ]
        );
    }

    #[test]
    fn finds_minifuse_source_skipping_monitors() {
        let json = r#"[
            {
                "name": "alsa_output.usb-Arturia_MiniFuse_1-00.analog-stereo.monitor",
                "description": "Monitor of MiniFuse 1",
                "sample_specification": "float32le 2ch 48000Hz",
                "properties": {
                    "device.class": "monitor",
                    "device.vendor.id": "1c75",
                    "device.product.id": "af80"
                }
            },
            {
                "name": "alsa_input.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line2__source",
                "description": "MiniFuse 1 Loopback L/R",
                "sample_specification": "float32le 2ch 48000Hz",
                "properties": {
                    "device.vendor.id": "0x1c75",
                    "device.product.id": "0xaf80",
                    "audio.rate": "48000",
                    "audio.channels": "2"
                }
            },
            {
                "name": "alsa_input.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Mic__source",
                "description": "MiniFuse 1 Mic/Line/Inst 1 (L)",
                "sample_specification": "float32le 1ch 48000Hz",
                "properties": {
                    "device.vendor.id": "0x1c75",
                    "device.product.id": "0xaf80",
                    "audio.rate": "48000",
                    "audio.channels": "1"
                }
            }
        ]"#;
        assert_eq!(
            parse_pactl_sources_json(json).unwrap(),
            Some(SourceInfo {
                name: "alsa_input.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Mic__source"
                    .into(),
                rate: 48_000,
                channels: 1,
            })
        );
    }

    #[test]
    fn parses_pactl_text_fallback() {
        let sinks = "\
Sink #42
\tState: SUSPENDED
\tName: alsa_output.test
\tDescription: Test Sink
\tSample Specification: float32le 2ch 48000Hz
\tProperties:
\t\tnode.name = \"alsa_output.test\"
";
        assert_eq!(
            parse_pactl_sinks_text(sinks),
            vec![Output {
                id: "alsa_output.test".into(),
                name: "Test Sink".into(),
            }]
        );

        let sources = "\
Source #10
\tName: minifuse.monitor
\tDescription: Monitor of MiniFuse 1
\tSample Specification: s32le 2ch 48000Hz
\tProperties:
\t\tdevice.class = \"monitor\"
Source #11
\tName: alsa_input.usb-Arturia_MiniFuse_1-00
\tDescription: MiniFuse 1
\tSample Specification: s32le 2ch 44100Hz
\tProperties:
\t\tdevice.product.name = \"MiniFuse 1\"
";
        assert_eq!(
            parse_pactl_sources_text(sources),
            Some(SourceInfo {
                name: "alsa_input.usb-Arturia_MiniFuse_1-00".into(),
                rate: 44_100,
                channels: 2,
            })
        );
    }
}
