//! The effects' stream on Linux via PipeWire / PulseAudio (`pipewire-pulse`
//! or PulseAudio). Devices are discovered through `pactl` (JSON with plain-text
//! fallback for older versions) and audio runs through dynamically loaded
//! `libpulse.so.0` on a dedicated thread so building needs no audio
//! development headers. The stream is driven by a bounded event loop, so a
//! stalled server or microphone is noticed and reopened without hanging.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::ManuallyDrop;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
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
const STALL_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const PUMP_TIMEOUT: Duration = Duration::from_millis(20);
const DEFAULT_RATE: u32 = 48_000;
const LOOK: Duration = Duration::from_secs(1);
const RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

const PA_CONTEXT_NOFLAGS: c_int = 0;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
const PA_STREAM_READY: c_int = 2;
const PA_STREAM_FAILED: c_int = 3;
const PA_STREAM_TERMINATED: c_int = 4;
const PA_STREAM_INTERPOLATE_TIMING: c_int = 0x0002;
const PA_STREAM_AUTO_TIMING_UPDATE: c_int = 0x0008;
const PA_STREAM_DONT_MOVE: c_int = 0x0200;
const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;
const STREAM_FLAGS: c_int = PA_STREAM_INTERPOLATE_TIMING
    | PA_STREAM_AUTO_TIMING_UPDATE
    | PA_STREAM_DONT_MOVE
    | PA_STREAM_ADJUST_LATENCY;
const PA_SEEK_RELATIVE: c_int = 0;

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

type PaNotifyCb = unsafe extern "C" fn(*mut c_void, *mut c_void);
type PaIoNotifyCb = unsafe extern "C" fn(*mut c_void, usize, *mut c_void);

type MainloopNewFn = unsafe extern "C" fn() -> *mut c_void;
type MainloopFreeFn = unsafe extern "C" fn(*mut c_void);
type MainloopPrepareFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type MainloopPollFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type MainloopDispatchFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type MainloopGetApiFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

type ContextNewFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type ContextUnrefFn = unsafe extern "C" fn(*mut c_void);
type ContextSetStateCbFn = unsafe extern "C" fn(*mut c_void, Option<PaNotifyCb>, *mut c_void);
type ContextConnectFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
type ContextDisconnectFn = unsafe extern "C" fn(*mut c_void);
type ContextGetStateFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type ContextErrnoFn = unsafe extern "C" fn(*const c_void) -> c_int;

type StreamNewFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
) -> *mut c_void;
type StreamUnrefFn = unsafe extern "C" fn(*mut c_void);
type StreamSetStateCbFn = unsafe extern "C" fn(*mut c_void, Option<PaNotifyCb>, *mut c_void);
type StreamSetReadCbFn = unsafe extern "C" fn(*mut c_void, Option<PaIoNotifyCb>, *mut c_void);
type StreamSetWriteCbFn = unsafe extern "C" fn(*mut c_void, Option<PaIoNotifyCb>, *mut c_void);
type StreamConnectRecordFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const PaBufferAttr, c_int) -> c_int;
type StreamConnectPlaybackFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const PaBufferAttr,
    c_int,
    *const c_void,
    *mut c_void,
) -> c_int;
type StreamDisconnectFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamGetStateFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamPeekFn = unsafe extern "C" fn(*mut c_void, *mut *const c_void, *mut usize) -> c_int;
type StreamDropFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamWritableSizeFn = unsafe extern "C" fn(*const c_void) -> usize;
type StreamWriteFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_void,
    usize,
    Option<unsafe extern "C" fn(*mut c_void)>,
    i64,
    c_int,
) -> c_int;
type StreamGetLatencyFn = unsafe extern "C" fn(*mut c_void, *mut u64, *mut c_int) -> c_int;
type StreamGetDeviceNameFn = unsafe extern "C" fn(*const c_void) -> *const c_char;
type PaStrerrorFn = unsafe extern "C" fn(c_int) -> *const c_char;

struct PulseApi {
    _lib: ManuallyDrop<libloading::Library>,
    ml_new: MainloopNewFn,
    ml_free: MainloopFreeFn,
    ml_prepare: MainloopPrepareFn,
    ml_poll: MainloopPollFn,
    ml_dispatch: MainloopDispatchFn,
    ml_get_api: MainloopGetApiFn,
    ctx_new: ContextNewFn,
    ctx_unref: ContextUnrefFn,
    ctx_set_state_cb: ContextSetStateCbFn,
    ctx_connect: ContextConnectFn,
    ctx_disconnect: ContextDisconnectFn,
    ctx_get_state: ContextGetStateFn,
    ctx_errno: ContextErrnoFn,
    stream_new: StreamNewFn,
    stream_unref: StreamUnrefFn,
    stream_set_state_cb: StreamSetStateCbFn,
    stream_set_read_cb: StreamSetReadCbFn,
    stream_set_write_cb: StreamSetWriteCbFn,
    stream_connect_record: StreamConnectRecordFn,
    stream_connect_playback: StreamConnectPlaybackFn,
    stream_disconnect: StreamDisconnectFn,
    stream_get_state: StreamGetStateFn,
    stream_peek: StreamPeekFn,
    stream_drop: StreamDropFn,
    stream_writable_size: StreamWritableSizeFn,
    stream_write: StreamWriteFn,
    stream_get_latency: StreamGetLatencyFn,
    stream_get_device_name: StreamGetDeviceNameFn,
    strerror: PaStrerrorFn,
}

// SAFETY: loaded function pointers remain valid for the process lifetime.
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
            let lib = libloading::Library::new("libpulse.so.0")
                .map_err(|_| tr!("Could not load libpulse.so.0"))?;
            let load_sym = |name: &[u8]| {
                lib.get::<*const c_void>(name)
                    .map(|sym| *sym)
                    .map_err(|e| format!("libpulse symbol: {e}"))
            };
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(load_sym($name)?)
                };
            }
            Ok(Self {
                ml_new: sym!(b"pa_mainloop_new\0", MainloopNewFn),
                ml_free: sym!(b"pa_mainloop_free\0", MainloopFreeFn),
                ml_prepare: sym!(b"pa_mainloop_prepare\0", MainloopPrepareFn),
                ml_poll: sym!(b"pa_mainloop_poll\0", MainloopPollFn),
                ml_dispatch: sym!(b"pa_mainloop_dispatch\0", MainloopDispatchFn),
                ml_get_api: sym!(b"pa_mainloop_get_api\0", MainloopGetApiFn),
                ctx_new: sym!(b"pa_context_new\0", ContextNewFn),
                ctx_unref: sym!(b"pa_context_unref\0", ContextUnrefFn),
                ctx_set_state_cb: sym!(b"pa_context_set_state_callback\0", ContextSetStateCbFn),
                ctx_connect: sym!(b"pa_context_connect\0", ContextConnectFn),
                ctx_disconnect: sym!(b"pa_context_disconnect\0", ContextDisconnectFn),
                ctx_get_state: sym!(b"pa_context_get_state\0", ContextGetStateFn),
                ctx_errno: sym!(b"pa_context_errno\0", ContextErrnoFn),
                stream_new: sym!(b"pa_stream_new\0", StreamNewFn),
                stream_unref: sym!(b"pa_stream_unref\0", StreamUnrefFn),
                stream_set_state_cb: sym!(b"pa_stream_set_state_callback\0", StreamSetStateCbFn),
                stream_set_read_cb: sym!(b"pa_stream_set_read_callback\0", StreamSetReadCbFn),
                stream_set_write_cb: sym!(b"pa_stream_set_write_callback\0", StreamSetWriteCbFn),
                stream_connect_record: sym!(b"pa_stream_connect_record\0", StreamConnectRecordFn),
                stream_connect_playback: sym!(
                    b"pa_stream_connect_playback\0",
                    StreamConnectPlaybackFn
                ),
                stream_disconnect: sym!(b"pa_stream_disconnect\0", StreamDisconnectFn),
                stream_get_state: sym!(b"pa_stream_get_state\0", StreamGetStateFn),
                stream_peek: sym!(b"pa_stream_peek\0", StreamPeekFn),
                stream_drop: sym!(b"pa_stream_drop\0", StreamDropFn),
                stream_writable_size: sym!(b"pa_stream_writable_size\0", StreamWritableSizeFn),
                stream_write: sym!(b"pa_stream_write\0", StreamWriteFn),
                stream_get_latency: sym!(b"pa_stream_get_latency\0", StreamGetLatencyFn),
                stream_get_device_name: sym!(b"pa_stream_get_device_name\0", StreamGetDeviceNameFn),
                strerror: sym!(b"pa_strerror\0", PaStrerrorFn),
                _lib: ManuallyDrop::new(lib),
            })
        }
    }

    fn error_text(&self, code: c_int) -> String {
        // SAFETY: `pa_strerror` returns a static NUL-terminated string.
        let ptr = unsafe { (self.strerror)(code) };
        if !ptr.is_null() {
            // SAFETY: non-null static C string from libpulse.
            return unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned();
        }
        format!("PulseAudio error {code}")
    }
}

unsafe extern "C" fn ignore_state(_: *mut c_void, _: *mut c_void) {}
unsafe extern "C" fn ignore_io(_: *mut c_void, _: usize, _: *mut c_void) {}

struct PulseSession {
    api: &'static PulseApi,
    mainloop: *mut c_void,
    context: *mut c_void,
    record: *mut c_void,
    playback: *mut c_void,
    record_device: Option<String>,
    playback_device: Option<String>,
}

fn latency_too_high(latency: u64, negative: c_int) -> bool {
    negative == 0 && latency > OUTPUT_LATENCY_LIMIT
}

fn record_buffer_attr(frames: usize, in_channels: usize) -> PaBufferAttr {
    let in_frag = (frames * in_channels * size_of::<f32>()) as u32;
    PaBufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: in_frag,
    }
}

fn playback_buffer_attr(frames: usize) -> PaBufferAttr {
    let out_block = (frames * 2 * size_of::<f32>()) as u32;
    PaBufferAttr {
        maxlength: u32::MAX,
        tlength: out_block * 2,
        prebuf: 0,
        minreq: out_block,
        fragsize: u32::MAX,
    }
}

impl PulseSession {
    fn open(
        api: &'static PulseApi,
        sink: &str,
        source: &str,
        rate: u32,
        in_channels: usize,
        frames: usize,
        stop: &AtomicBool,
    ) -> Result<Self, String> {
        let sink = CString::new(sink).map_err(|_| "invalid audio device name".to_owned())?;
        let source = CString::new(source).map_err(|_| "invalid audio device name".to_owned())?;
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
        let in_attr = record_buffer_attr(frames, in_channels);
        let out_attr = playback_buffer_attr(frames);
        // SAFETY: all handles are owned by this session and freed in `Drop`.
        unsafe {
            let mainloop = (api.ml_new)();
            if mainloop.is_null() {
                return Err(tr!("PulseAudio main loop failed"));
            }
            let mut session = Self {
                api,
                mainloop,
                context: std::ptr::null_mut(),
                record: std::ptr::null_mut(),
                playback: std::ptr::null_mut(),
                record_device: None,
                playback_device: None,
            };
            let loop_api = (api.ml_get_api)(mainloop);
            if loop_api.is_null() {
                return Err(session.error_text());
            }
            let context = (api.ctx_new)(loop_api, c"VibeFuse".as_ptr());
            if context.is_null() {
                return Err(session.error_text());
            }
            session.context = context;
            (api.ctx_set_state_cb)(context, Some(ignore_state), std::ptr::null_mut());
            if (api.ctx_connect)(
                context,
                std::ptr::null(),
                PA_CONTEXT_NOFLAGS,
                std::ptr::null(),
            ) < 0
            {
                return Err(session.error_text());
            }
            session.wait_context(stop, Instant::now() + CONNECT_TIMEOUT)?;

            let record = (api.stream_new)(
                context,
                c"VibeFuse Effects Input".as_ptr(),
                &in_spec,
                std::ptr::null(),
            );
            if record.is_null() {
                return Err(session.error_text());
            }
            session.record = record;
            (api.stream_set_state_cb)(record, Some(ignore_state), std::ptr::null_mut());
            (api.stream_set_read_cb)(record, Some(ignore_io), std::ptr::null_mut());
            if (api.stream_connect_record)(record, source.as_ptr(), &in_attr, STREAM_FLAGS) < 0 {
                return Err(session.error_text());
            }
            session.wait_stream(record, stop, Instant::now() + CONNECT_TIMEOUT)?;

            let playback = (api.stream_new)(
                context,
                c"VibeFuse Effects Output".as_ptr(),
                &out_spec,
                std::ptr::null(),
            );
            if playback.is_null() {
                return Err(session.error_text());
            }
            session.playback = playback;
            (api.stream_set_state_cb)(playback, Some(ignore_state), std::ptr::null_mut());
            (api.stream_set_write_cb)(playback, Some(ignore_io), std::ptr::null_mut());
            if (api.stream_connect_playback)(
                playback,
                sink.as_ptr(),
                &out_attr,
                STREAM_FLAGS,
                std::ptr::null(),
                std::ptr::null_mut(),
            ) < 0
            {
                return Err(session.error_text());
            }
            session.wait_stream(playback, stop, Instant::now() + CONNECT_TIMEOUT)?;
            session.record_device = session.stream_device_name(record);
            session.playback_device = session.stream_device_name(playback);
            Ok(session)
        }
    }

    fn stream_device_name(&self, stream: *const c_void) -> Option<String> {
        if stream.is_null() {
            return None;
        }
        // SAFETY: `pa_stream_get_device_name` returns a borrowed NUL-terminated string or null.
        let ptr = unsafe { (self.api.stream_get_device_name)(stream) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: non-null string valid while the stream stays connected on this thread.
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn error_text(&self) -> String {
        let code = if self.context.is_null() {
            0
        } else {
            // SAFETY: the context is live for the session.
            unsafe { (self.api.ctx_errno)(self.context) }
        };
        if code <= 0 {
            tr!("PulseAudio stream failed")
        } else {
            self.api.error_text(code)
        }
    }

    fn pump(&self, timeout: Duration) -> Result<(), String> {
        let micros = timeout.as_micros().min(i32::MAX as u128) as c_int;
        // SAFETY: the main loop is owned by this session and used on one thread.
        unsafe {
            if (self.api.ml_prepare)(self.mainloop, micros) < 0
                || (self.api.ml_poll)(self.mainloop) < 0
                || (self.api.ml_dispatch)(self.mainloop) < 0
            {
                return Err(self.error_text());
            }
        }
        Ok(())
    }

    fn wait_context(&self, stop: &AtomicBool, deadline: Instant) -> Result<(), String> {
        loop {
            // SAFETY: live context.
            let state = unsafe { (self.api.ctx_get_state)(self.context) };
            if state == PA_CONTEXT_READY {
                return Ok(());
            }
            if matches!(state, PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED) {
                return Err(self.error_text());
            }
            if stop.load(Ordering::Relaxed) {
                return Err("effects stream stopped".to_owned());
            }
            if Instant::now() >= deadline {
                return Err(tr!("PulseAudio did not respond"));
            }
            self.pump(PUMP_TIMEOUT)?;
        }
    }

    fn wait_stream(
        &self,
        stream: *mut c_void,
        stop: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), String> {
        loop {
            // SAFETY: live stream.
            let state = unsafe { (self.api.stream_get_state)(stream) };
            if state == PA_STREAM_READY {
                return Ok(());
            }
            if matches!(state, PA_STREAM_FAILED | PA_STREAM_TERMINATED) {
                return Err(self.error_text());
            }
            if stop.load(Ordering::Relaxed) {
                return Err("effects stream stopped".to_owned());
            }
            if Instant::now() >= deadline {
                return Err(tr!("PulseAudio did not respond"));
            }
            self.pump(PUMP_TIMEOUT)?;
        }
    }

    fn check_ready(&self) -> Result<(), String> {
        // SAFETY: live handles owned by this session.
        unsafe {
            if (self.api.ctx_get_state)(self.context) != PA_CONTEXT_READY
                || (self.api.stream_get_state)(self.record) != PA_STREAM_READY
                || (self.api.stream_get_state)(self.playback) != PA_STREAM_READY
            {
                return Err(self.error_text());
            }
        }
        Ok(())
    }

    fn run(
        self,
        rate: u32,
        in_channels: usize,
        frames: usize,
        stop: &AtomicBool,
        progress: &Progress,
    ) -> Result<(), String> {
        let rate_f64 = f64::from(rate);
        let out_frame_bytes = 2 * size_of::<f32>();
        let max_backlog_frames = rate as usize * 2;
        let mut in_data: Vec<f32> = Vec::with_capacity(frames * in_channels * 4);
        let mut in_pos = 0usize;
        let mut out_data: Vec<f32> = Vec::with_capacity(frames * 2 * 4);
        let mut out_pos = 0usize;
        let mut block_out = vec![0.0f32; frames * 2];
        let mut next_latency_check = Instant::now() + LATENCY_CHECK_PERIOD;

        while !stop.load(Ordering::Relaxed) {
            self.pump(PUMP_TIMEOUT)?;
            self.check_ready()?;

            let mut real_read_bytes = 0usize;
            loop {
                let mut data: *const c_void = std::ptr::null();
                let mut len = 0usize;
                // SAFETY: live record stream; `data` is valid until `drop`.
                let rc = unsafe { (self.api.stream_peek)(self.record, &mut data, &mut len) };
                if rc < 0 {
                    return Err(self.error_text());
                }
                if len == 0 {
                    break;
                }
                let count = len / size_of::<f32>();
                if data.is_null() {
                    in_data.resize(in_data.len() + count, 0.0);
                } else {
                    // SAFETY: `peek` promises `len` readable bytes.
                    let samples = unsafe { std::slice::from_raw_parts(data.cast::<f32>(), count) };
                    in_data.extend_from_slice(samples);
                    real_read_bytes = real_read_bytes.saturating_add(len);
                }
                // SAFETY: pairs with the successful `peek`.
                if unsafe { (self.api.stream_drop)(self.record) } < 0 {
                    return Err(self.error_text());
                }
            }
            if real_read_bytes > 0 {
                progress.touch_input();
            }
            if (in_data.len().saturating_sub(in_pos)) / in_channels > max_backlog_frames {
                return Err("effects input backlog too large".to_owned());
            }

            while in_data.len().saturating_sub(in_pos) >= frames * in_channels {
                let start = in_pos;
                let block = &in_data[start..start + frames * in_channels];
                let processed = rack::process_with(
                    frames,
                    rate_f64,
                    |i| block[i * in_channels],
                    |i, sample| {
                        block_out[i * 2] = sample;
                        block_out[i * 2 + 1] = sample;
                    },
                );
                if !processed {
                    for i in 0..frames {
                        let dry = block[i * in_channels];
                        block_out[i * 2] = dry;
                        block_out[i * 2 + 1] = dry;
                    }
                }
                out_data.extend_from_slice(&block_out);
                in_pos += frames * in_channels;
            }
            compact(&mut in_data, &mut in_pos);

            let mut written = 0usize;
            loop {
                // SAFETY: live playback stream.
                let writable = unsafe { (self.api.stream_writable_size)(self.playback) };
                if writable == usize::MAX {
                    return Err(self.error_text());
                }
                let pending = (out_data.len() - out_pos) * size_of::<f32>();
                let bytes = writable.min(pending) / out_frame_bytes * out_frame_bytes;
                if bytes == 0 {
                    break;
                }
                // SAFETY: the slice has `bytes` readable bytes, copied by libpulse.
                let rc = unsafe {
                    (self.api.stream_write)(
                        self.playback,
                        out_data[out_pos..].as_ptr().cast(),
                        bytes,
                        None,
                        0,
                        PA_SEEK_RELATIVE,
                    )
                };
                if rc < 0 {
                    return Err(self.error_text());
                }
                out_pos += bytes / size_of::<f32>();
                written = written.saturating_add(bytes);
            }
            if written > 0 {
                progress.touch_output();
            }
            compact(&mut out_data, &mut out_pos);
            if (out_data.len() - out_pos) / 2 > max_backlog_frames {
                return Err("effects output backlog too large".to_owned());
            }

            if Instant::now() >= next_latency_check {
                let mut latency = 0u64;
                let mut negative: c_int = 0;
                // SAFETY: live playback stream and output pointers.
                let rc = unsafe {
                    (self.api.stream_get_latency)(self.playback, &mut latency, &mut negative)
                };
                if rc >= 0 && latency_too_high(latency, negative) {
                    return Err(format!(
                        "effects playback latency is too high ({latency} us)"
                    ));
                }
                if let (Some(expected), Some(actual)) =
                    (&self.record_device, self.stream_device_name(self.record))
                    && &actual != expected
                {
                    return Err(format!(
                        "effects input stream moved from '{expected}' to '{actual}'"
                    ));
                }
                if let (Some(expected), Some(actual)) = (
                    &self.playback_device,
                    self.stream_device_name(self.playback),
                ) && &actual != expected
                {
                    return Err(format!(
                        "effects output stream moved from '{expected}' to '{actual}'"
                    ));
                }
                next_latency_check = Instant::now() + LATENCY_CHECK_PERIOD;
            }
        }
        Ok(())
    }
}

impl Drop for PulseSession {
    fn drop(&mut self) {
        // SAFETY: each live handle is disconnected and released once.
        unsafe {
            for stream in [self.record, self.playback] {
                if !stream.is_null() {
                    (self.api.stream_disconnect)(stream);
                    (self.api.stream_unref)(stream);
                }
            }
            if !self.context.is_null() {
                (self.api.ctx_disconnect)(self.context);
                (self.api.ctx_unref)(self.context);
            }
            if !self.mainloop.is_null() {
                (self.api.ml_free)(self.mainloop);
            }
        }
    }
}

fn compact(data: &mut Vec<f32>, pos: &mut usize) {
    if *pos == 0 {
        return;
    }
    if *pos >= data.len() {
        data.clear();
        *pos = 0;
    } else if *pos >= 1024 {
        let rest = data.len() - *pos;
        data.copy_within(*pos.., 0);
        data.truncate(rest);
        *pos = 0;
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
    progress: Arc<Progress>,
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
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let progress = Arc::new(Progress::new());
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let sink_name = sink.to_owned();
        let source_name = source.name.clone();
        let stop_flag = Arc::clone(&stop);
        let alive_flag = Arc::clone(&alive);
        let progress_flag = Arc::clone(&progress);
        let worker = thread::Builder::new()
            .name("vibefuse-effects-audio".into())
            .spawn(move || {
                let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    PulseSession::open(
                        api,
                        &sink_name,
                        &source_name,
                        rate,
                        in_channels,
                        frames,
                        &stop_flag,
                    )
                }));
                let session = match opened {
                    Ok(Ok(session)) => session,
                    Ok(Err(error)) => {
                        let _ = ready_tx.send(Err(error));
                        alive_flag.store(false, Ordering::Release);
                        WAKE.notify_all();
                        return;
                    }
                    Err(_) => {
                        let _ = ready_tx.send(Err(tr!("PulseAudio stream failed")));
                        alive_flag.store(false, Ordering::Release);
                        WAKE.notify_all();
                        return;
                    }
                };
                progress_flag.mark_ready();
                if ready_tx.send(Ok(())).is_ok() {
                    crate::device::linux_rt::promote_audio_thread();
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = session.run(rate, in_channels, frames, &stop_flag, &progress_flag);
                    }));
                }
                alive_flag.store(false, Ordering::Release);
                WAKE.notify_all();
            })
            .map_err(|e| format!("effects audio thread: {e}"))?;

        match ready_rx.recv_timeout(CONNECT_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                sink: sink.to_owned(),
                source,
                rate,
                stop,
                alive,
                progress,
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = worker.join();
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::Relaxed);
                let _ = worker.join();
                Err(tr!("PulseAudio did not respond"))
            }
            Err(RecvTimeoutError::Disconnected) => {
                stop.store(true, Ordering::Relaxed);
                let _ = worker.join();
                Err(tr!("PulseAudio stream failed"))
            }
        }
    }

    fn healthy(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) || !self.progress.fresh(STALL_TIMEOUT) {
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
    fn compact_keeps_pending_audio_in_order() {
        let mut data = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        let mut pos = 3;
        compact(&mut data, &mut pos);
        assert_eq!((data.as_slice(), pos), (&[1.0, 2.0, 3.0, 4.0, 5.0][..], 3));
        pos = 1024;
        let mut data: Vec<f32> = (0..1030).map(|i| i as f32).collect();
        compact(&mut data, &mut pos);
        assert_eq!(data, (1024..1030).map(|i| i as f32).collect::<Vec<_>>());
        assert_eq!(pos, 0);
        let mut data = vec![1.0, 2.0];
        let mut pos = 2;
        compact(&mut data, &mut pos);
        assert!(data.is_empty());
        assert_eq!(pos, 0);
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

    #[test]
    fn negative_latency_is_not_treated_as_overflow() {
        assert!(!latency_too_high(OUTPUT_LATENCY_LIMIT + 1, 1));
        assert!(!latency_too_high(OUTPUT_LATENCY_LIMIT, 0));
        assert!(latency_too_high(OUTPUT_LATENCY_LIMIT + 1, 0));
    }

    #[test]
    fn stream_flags_prevent_silent_rerouting() {
        assert_ne!(STREAM_FLAGS & PA_STREAM_DONT_MOVE, 0);
    }

    #[test]
    fn playback_buffer_uses_two_blocks() {
        let playback = playback_buffer_attr(64);
        assert_eq!(playback.maxlength, u32::MAX);
        assert_eq!(playback.prebuf, 0);
        assert_eq!(playback.tlength, playback.minreq * 2);
        assert_eq!(playback.minreq, (64 * 2 * size_of::<f32>()) as u32);

        let record = record_buffer_attr(64, 1);
        assert_eq!(record.maxlength, u32::MAX);
        assert_eq!(record.fragsize, (64 * size_of::<f32>()) as u32);
    }
}
