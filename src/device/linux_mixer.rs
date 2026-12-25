//! PipeWire software mixer for Linux, giving the same 3 mixes and virtual
//! devices as Arturia's Windows driver (`sls.rs`):
//!
//! - Playback sinks: `VibeFuse Main 1/2`, `VibeFuse Virtual 3/4`,
//!   `VibeFuse Virtual 5/6`, `VibeFuse Virtual 7/8`.
//! - Capture sources: `VibeFuse Mix 3/4`, `VibeFuse Mix 5/6`,
//!   `VibeFuse Loopback Main 7/8` (mirror of Monitor & Phones).
//!
//! Virtual nodes are managed via `pactl` (PipeWire's PulseAudio layer) and
//! mixed in real time via dynamically loaded `libpulse.so.0` async streams and
//! lock-free `rtrb` ring buffers — no extra build headers or crates required.

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_int, c_void};
use std::mem::{ManuallyDrop, size_of};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use rtrb::{Consumer, Producer, RingBuffer};
use serde::Deserialize;

use super::{Error, Result};

const MAGIC: u32 = 0x4D;
const PROPERTY_GAINS: u32 = 200;
const PROPERTY_OUTPUTS: u32 = 201;
const PROPERTY_METERS_ON: u32 = 300;
const PROPERTY_METERS: u32 = 301;

const IN_CHANNELS: usize = 9;
const OUT_CHANNELS: usize = 6;
const INPUT_STREAMS: usize = 5;
const OUTPUT_BUSES: usize = 3;
const UNITY: f32 = 16_777_216.0;
const DEFAULT_BUFFER_FRAMES: usize = 256;
const DEFAULT_RATE: u32 = 48_000;
const MAX_RING_FRAMES: usize = 8192;
const METER_FLOOR_CENTI_DB: i16 = -12_000;

static TARGET_BUFFER_FRAMES: AtomicUsize = AtomicUsize::new(DEFAULT_BUFFER_FRAMES);

pub fn set_buffer_frames(frames: usize) {
    TARGET_BUFFER_FRAMES.store(frames.clamp(32, 1024), Ordering::Relaxed);
}

fn target_buffer_frames() -> usize {
    TARGET_BUFFER_FRAMES.load(Ordering::Relaxed)
}

fn backlog_drop_frames(
    avail_samples: usize,
    total_frames: usize,
    channels: usize,
    buffer_frames: usize,
) -> usize {
    let max_frames = (total_frames * 2).max(buffer_frames * 2);
    let avail_frames = avail_samples / channels;
    if avail_frames > max_frames {
        avail_frames - total_frames
    } else {
        0
    }
}

const PA_CONTEXT_NOFLAGS: c_int = 0;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
const PA_STREAM_READY: c_int = 2;
const PA_STREAM_FAILED: c_int = 3;
const PA_STREAM_TERMINATED: c_int = 4;
const PA_STREAM_DONT_MOVE: c_int = 0x0200;
const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;
const PA_SEEK_RELATIVE: c_int = 0;
#[cfg(target_endian = "big")]
const PA_SAMPLE_FLOAT32NE: c_int = 6;
#[cfg(not(target_endian = "big"))]
const PA_SAMPLE_FLOAT32NE: c_int = 5;

pub(crate) const INTERNAL_BUS_SINKS: [&str; 3] = [
    "vibefuse_mix34_bus",
    "vibefuse_mix56_bus",
    "vibefuse_loopback78_bus",
];

const VIRTUAL_SINKS: [(&str, &str); 4] = [
    ("vibefuse_main", "VibeFuse Main 1/2"),
    ("vibefuse_virt34", "VibeFuse Virtual 3/4"),
    ("vibefuse_virt56", "VibeFuse Virtual 5/6"),
    ("vibefuse_virt78", "VibeFuse Virtual 7/8"),
];

const VIRTUAL_SOURCES: [(&str, &str, &str); 3] = [
    ("vibefuse_mix34_bus", "vibefuse_mix34", "VibeFuse Mix 3/4"),
    ("vibefuse_mix56_bus", "vibefuse_mix56", "VibeFuse Mix 5/6"),
    (
        "vibefuse_loopback78_bus",
        "vibefuse_loopback78",
        "VibeFuse Loopback Main 7/8",
    ),
];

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

type PaContextNotifyCb = unsafe extern "C" fn(*mut c_void, *mut c_void);
type PaStreamNotifyCb = unsafe extern "C" fn(*mut c_void, *mut c_void);
type PaStreamRequestCb = unsafe extern "C" fn(*mut c_void, usize, *mut c_void);

type MainloopNewFn = unsafe extern "C" fn() -> *mut c_void;
type MainloopStartFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type MainloopStopFn = unsafe extern "C" fn(*mut c_void);
type MainloopFreeFn = unsafe extern "C" fn(*mut c_void);
type MainloopLockFn = unsafe extern "C" fn(*mut c_void);
type MainloopUnlockFn = unsafe extern "C" fn(*mut c_void);
type MainloopWaitFn = unsafe extern "C" fn(*mut c_void);
type MainloopSignalFn = unsafe extern "C" fn(*mut c_void, c_int);
type MainloopGetApiFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

type ContextNewFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type ContextUnrefFn = unsafe extern "C" fn(*mut c_void);
type ContextSetStateCbFn =
    unsafe extern "C" fn(*mut c_void, Option<PaContextNotifyCb>, *mut c_void);
type ContextConnectFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
type ContextDisconnectFn = unsafe extern "C" fn(*mut c_void);
type ContextGetStateFn = unsafe extern "C" fn(*mut c_void) -> c_int;

type StreamNewFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
) -> *mut c_void;
type StreamUnrefFn = unsafe extern "C" fn(*mut c_void);
type StreamSetStateCbFn = unsafe extern "C" fn(*mut c_void, Option<PaStreamNotifyCb>, *mut c_void);
type StreamSetReadCbFn = unsafe extern "C" fn(*mut c_void, Option<PaStreamRequestCb>, *mut c_void);
type StreamSetWriteCbFn = unsafe extern "C" fn(*mut c_void, Option<PaStreamRequestCb>, *mut c_void);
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
type StreamWriteFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_void,
    usize,
    Option<unsafe extern "C" fn(*mut c_void)>,
    i64,
    c_int,
) -> c_int;

struct PulseAsyncApi {
    _lib: ManuallyDrop<libloading::Library>,
    ml_new: MainloopNewFn,
    ml_start: MainloopStartFn,
    ml_stop: MainloopStopFn,
    ml_free: MainloopFreeFn,
    ml_lock: MainloopLockFn,
    ml_unlock: MainloopUnlockFn,
    ml_wait: MainloopWaitFn,
    ml_signal: MainloopSignalFn,
    ml_get_api: MainloopGetApiFn,
    ctx_new: ContextNewFn,
    ctx_unref: ContextUnrefFn,
    ctx_set_state_cb: ContextSetStateCbFn,
    ctx_connect: ContextConnectFn,
    ctx_disconnect: ContextDisconnectFn,
    ctx_get_state: ContextGetStateFn,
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
    stream_write: StreamWriteFn,
}

// SAFETY: loaded function pointers remain valid for the process lifetime.
unsafe impl Send for PulseAsyncApi {}
unsafe impl Sync for PulseAsyncApi {}

impl PulseAsyncApi {
    fn get() -> std::result::Result<&'static Self, String> {
        static API: OnceLock<std::result::Result<PulseAsyncApi, String>> = OnceLock::new();
        match API.get_or_init(Self::load) {
            Ok(api) => Ok(api),
            Err(err) => Err(err.clone()),
        }
    }

    fn load() -> std::result::Result<Self, String> {
        // SAFETY: loading system libpulse.so.0 (provided by pipewire-pulse / PulseAudio).
        unsafe {
            let lib = libloading::Library::new("libpulse.so.0")
                .map_err(|e| format!("libpulse.so.0: {e}"))?;
            let sym_ptr = |name: &[u8]| {
                lib.get::<*const c_void>(name)
                    .map(|s| *s)
                    .map_err(|e| format!("libpulse symbol: {e}"))
            };
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(sym_ptr($name)?)
                };
            }
            Ok(Self {
                ml_new: sym!(b"pa_threaded_mainloop_new\0", MainloopNewFn),
                ml_start: sym!(b"pa_threaded_mainloop_start\0", MainloopStartFn),
                ml_stop: sym!(b"pa_threaded_mainloop_stop\0", MainloopStopFn),
                ml_free: sym!(b"pa_threaded_mainloop_free\0", MainloopFreeFn),
                ml_lock: sym!(b"pa_threaded_mainloop_lock\0", MainloopLockFn),
                ml_unlock: sym!(b"pa_threaded_mainloop_unlock\0", MainloopUnlockFn),
                ml_wait: sym!(b"pa_threaded_mainloop_wait\0", MainloopWaitFn),
                ml_signal: sym!(b"pa_threaded_mainloop_signal\0", MainloopSignalFn),
                ml_get_api: sym!(b"pa_threaded_mainloop_get_api\0", MainloopGetApiFn),
                ctx_new: sym!(b"pa_context_new\0", ContextNewFn),
                ctx_unref: sym!(b"pa_context_unref\0", ContextUnrefFn),
                ctx_set_state_cb: sym!(b"pa_context_set_state_callback\0", ContextSetStateCbFn),
                ctx_connect: sym!(b"pa_context_connect\0", ContextConnectFn),
                ctx_disconnect: sym!(b"pa_context_disconnect\0", ContextDisconnectFn),
                ctx_get_state: sym!(b"pa_context_get_state\0", ContextGetStateFn),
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
                stream_write: sym!(b"pa_stream_write\0", StreamWriteFn),
                _lib: ManuallyDrop::new(lib),
            })
        }
    }
}

fn map_input_channel(kind: u8, index: u8) -> Option<usize> {
    match (kind, index) {
        (1, 0) => Some(0), // Input 1 (device 0)
        (0, 0) => Some(1), // Main 1/2 L
        (0, 1) => Some(2), // Main 1/2 R
        (1, 2) => Some(3), // Virtual 3/4 L
        (1, 3) => Some(4), // Virtual 3/4 R
        (2, 0) => Some(5), // Virtual 5/6 L
        (2, 1) => Some(6), // Virtual 5/6 R
        (2, 2) => Some(7), // Virtual 7/8 L
        (2, 3) => Some(8), // Virtual 7/8 R
        _ => None,
    }
}

fn map_output_channel(kind: u8, index: u8) -> Option<usize> {
    match (kind, index) {
        (1, 0) => Some(0), // Monitor & Phones L
        (1, 1) => Some(1), // Monitor & Phones R
        (0, 2) => Some(2), // Mix 3/4 L
        (0, 3) => Some(3), // Mix 3/4 R
        (2, 0) => Some(4), // Mix 5/6 L
        (2, 1) => Some(5), // Mix 5/6 R
        _ => None,
    }
}

fn peak_to_centi_db(peak: f32) -> i16 {
    if peak <= 1e-6 {
        return METER_FLOOR_CENTI_DB;
    }
    let db = 20.0 * peak.log10();
    (db * 100.0)
        .round()
        .clamp(f32::from(METER_FLOOR_CENTI_DB), 0.0) as i16
}

fn update_peak(slot: &AtomicU32, sample: f32) {
    let abs = sample.abs();
    let mut current = slot.load(Ordering::Relaxed);
    while abs > f32::from_bits(current) {
        match slot.compare_exchange_weak(
            current,
            abs.to_bits(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

struct MixerMatrix {
    crosspoints: [[AtomicI32; OUT_CHANNELS]; IN_CHANNELS],
    outputs: [AtomicI32; OUT_CHANNELS],
    in_peaks: [AtomicU32; IN_CHANNELS],
    out_peaks: [AtomicU32; OUT_CHANNELS],
}

impl Default for MixerMatrix {
    fn default() -> Self {
        Self {
            crosspoints: std::array::from_fn(|_| std::array::from_fn(|_| AtomicI32::new(0))),
            outputs: std::array::from_fn(|_| AtomicI32::new(0)),
            in_peaks: std::array::from_fn(|_| AtomicU32::new(0)),
            out_peaks: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }
}

impl MixerMatrix {
    fn word(bytes: &[u8], offset: usize) -> Option<u32> {
        let slice = bytes.get(offset..offset + 4)?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn apply_property(&self, property: &[u8]) -> Result<()> {
        if Self::word(property, 0) != Some(MAGIC) {
            return Err(Error::new("invalid mixer property header"));
        }
        match Self::word(property, 4) {
            Some(PROPERTY_GAINS) => {
                for entry in property.get(8..).unwrap_or_default().as_chunks::<8>().0 {
                    let gain = i32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
                    if let (Some(in_ch), Some(out_ch)) = (
                        map_input_channel(entry[0], entry[1]),
                        map_output_channel(entry[2], entry[3]),
                    ) {
                        self.crosspoints[in_ch][out_ch].store(gain, Ordering::Relaxed);
                    }
                }
                Ok(())
            }
            Some(PROPERTY_OUTPUTS) => {
                for entry in property.get(8..).unwrap_or_default().as_chunks::<6>().0 {
                    let gain = i32::from_le_bytes([entry[2], entry[3], entry[4], entry[5]]);
                    if let Some(out_ch) = map_output_channel(entry[0], entry[1]) {
                        self.outputs[out_ch].store(gain, Ordering::Relaxed);
                    }
                }
                Ok(())
            }
            Some(PROPERTY_METERS_ON) => Ok(()),
            _ => Err(Error::new("unsupported mixer property")),
        }
    }

    fn fill_meters(&self, property: &mut [u8]) -> Result<()> {
        if Self::word(property, 0) != Some(MAGIC)
            || Self::word(property, 4) != Some(PROPERTY_METERS)
        {
            return Err(Error::new("invalid mixer meter query"));
        }
        let mut in_snapshot = [0.0f32; IN_CHANNELS];
        for (dst, slot) in in_snapshot.iter_mut().zip(&self.in_peaks) {
            *dst = f32::from_bits(slot.swap(0, Ordering::Relaxed));
        }
        let mut out_snapshot = [0.0f32; OUT_CHANNELS];
        for (dst, slot) in out_snapshot.iter_mut().zip(&self.out_peaks) {
            *dst = f32::from_bits(slot.swap(0, Ordering::Relaxed));
        }
        for entry in property[8..].as_chunks_mut::<8>().0 {
            let dir = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
            let peak = match dir {
                0 => map_input_channel(entry[4], entry[5]).map_or(0.0, |i| in_snapshot[i]),
                1 => map_output_channel(entry[4], entry[5]).map_or(0.0, |o| out_snapshot[o]),
                _ => 0.0,
            };
            entry[6..8].copy_from_slice(&peak_to_centi_db(peak).to_le_bytes());
        }
        Ok(())
    }

    fn mix_frame(&self, inputs: &[f32; IN_CHANNELS], outputs: &mut [f32; OUT_CHANNELS]) {
        for (i, &sample) in inputs.iter().enumerate() {
            update_peak(&self.in_peaks[i], sample);
        }
        for (o, out) in outputs.iter_mut().enumerate() {
            let mut sum = 0.0f32;
            for (i, &sample) in inputs.iter().enumerate() {
                let g = self.crosspoints[i][o].load(Ordering::Relaxed);
                if g != 0 {
                    sum += sample * (g as f32 / UNITY);
                }
            }
            let out_g = self.outputs[o].load(Ordering::Relaxed);
            let final_sample = if out_g != 0 {
                sum * (out_g as f32 / UNITY)
            } else {
                0.0
            };
            *out = final_sample;
            update_peak(&self.out_peaks[o], final_sample);
        }
    }
}

struct InputCtx {
    api: &'static PulseAsyncApi,
    producer: Producer<f32>,
}

struct BusOutCtx {
    api: &'static PulseAsyncApi,
    consumer: Consumer<f32>,
    scratch: Vec<f32>,
    buffer_frames: usize,
}

struct OutputCtx {
    api: &'static PulseAsyncApi,
    matrix: Arc<MixerMatrix>,
    consumers: [Consumer<f32>; INPUT_STREAMS],
    input_channels: [usize; INPUT_STREAMS],
    bus_producers: [Producer<f32>; OUTPUT_BUSES],
    scratch_in: [[f32; 2]; INPUT_STREAMS],
    master_buf: Vec<f32>,
    buffer_frames: usize,
}

struct NotifyCtx {
    api: &'static PulseAsyncApi,
    mainloop: *mut c_void,
    alive: Arc<AtomicBool>,
    rt_promoted: AtomicBool,
}

unsafe extern "C" fn on_context_state(ctx: *mut c_void, userdata: *mut c_void) {
    // SAFETY: `userdata` points to live `NotifyCtx` until mainloop stops.
    let notify = unsafe { &*userdata.cast::<NotifyCtx>() };
    let state = unsafe { (notify.api.ctx_get_state)(ctx) };
    if state == PA_CONTEXT_READY && !notify.rt_promoted.swap(true, Ordering::Relaxed) {
        super::linux_rt::promote_audio_thread();
    } else if matches!(state, PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED) {
        notify.alive.store(false, Ordering::Relaxed);
    }
    unsafe { (notify.api.ml_signal)(notify.mainloop, 0) };
}

unsafe extern "C" fn on_stream_state(stream: *mut c_void, userdata: *mut c_void) {
    // SAFETY: `userdata` points to live `NotifyCtx` until mainloop stops.
    let notify = unsafe { &*userdata.cast::<NotifyCtx>() };
    let state = unsafe { (notify.api.stream_get_state)(stream) };
    if matches!(state, PA_STREAM_FAILED | PA_STREAM_TERMINATED) {
        notify.alive.store(false, Ordering::Relaxed);
    }
    unsafe { (notify.api.ml_signal)(notify.mainloop, 0) };
}

unsafe extern "C" fn on_input_read(stream: *mut c_void, _nbytes: usize, userdata: *mut c_void) {
    // SAFETY: `userdata` is exclusively accessed by PulseAudio's single mainloop thread.
    let ctx = unsafe { &mut *userdata.cast::<InputCtx>() };
    loop {
        let mut data: *const c_void = std::ptr::null();
        let mut len: usize = 0;
        // SAFETY: `stream` is ready on the mainloop thread.
        if unsafe { (ctx.api.stream_peek)(stream, &mut data, &mut len) } < 0 || len == 0 {
            break;
        }
        if !data.is_null() {
            let count = len / size_of::<f32>();
            // SAFETY: `pa_stream_peek` guarantees `len` readable bytes at `data`.
            let samples = unsafe { std::slice::from_raw_parts(data.cast::<f32>(), count) };
            for &sample in samples {
                let _ = ctx.producer.push(sample);
            }
        }
        // SAFETY: pairs with a successful `pa_stream_peek`.
        unsafe { (ctx.api.stream_drop)(stream) };
    }
}

unsafe extern "C" fn on_master_write(stream: *mut c_void, nbytes: usize, userdata: *mut c_void) {
    // SAFETY: `userdata` is exclusively accessed by PulseAudio's single mainloop thread.
    let ctx = unsafe { &mut *userdata.cast::<OutputCtx>() };
    let total_frames = nbytes / (2 * size_of::<f32>());
    let mut remaining = total_frames;

    // Keep queued input latency bounded if a source ran ahead of the clock.
    for (i, consumer) in ctx.consumers.iter_mut().enumerate() {
        let ch = ctx.input_channels[i];
        let drop_frames =
            backlog_drop_frames(consumer.slots(), total_frames, ch, ctx.buffer_frames);
        for _ in 0..drop_frames * ch {
            let _ = consumer.pop();
        }
    }

    while remaining > 0 {
        let chunk = remaining.min(ctx.buffer_frames);

        ctx.master_buf.clear();

        for _ in 0..chunk {
            for (s_idx, consumer) in ctx.consumers.iter_mut().enumerate() {
                let ch = ctx.input_channels[s_idx];
                if ch == 1 {
                    let sample = consumer.pop().unwrap_or(0.0);
                    ctx.scratch_in[s_idx] = [sample, sample];
                } else {
                    let left = consumer.pop().unwrap_or(0.0);
                    let right = consumer.pop().unwrap_or(0.0);
                    ctx.scratch_in[s_idx] = [left, right];
                }
            }
            let inputs = [
                ctx.scratch_in[0][0], // Input 1 (mono)
                ctx.scratch_in[1][0], // Main 1/2 L
                ctx.scratch_in[1][1], // Main 1/2 R
                ctx.scratch_in[2][0], // Virtual 3/4 L
                ctx.scratch_in[2][1], // Virtual 3/4 R
                ctx.scratch_in[3][0], // Virtual 5/6 L
                ctx.scratch_in[3][1], // Virtual 5/6 R
                ctx.scratch_in[4][0], // Virtual 7/8 L
                ctx.scratch_in[4][1], // Virtual 7/8 R
            ];
            let mut outputs = [0.0f32; OUT_CHANNELS];
            ctx.matrix.mix_frame(&inputs, &mut outputs);
            ctx.master_buf.extend_from_slice(&[outputs[0], outputs[1]]);
            let push_stereo = |p: &mut Producer<f32>, l: f32, r: f32| {
                if p.slots() >= 2 {
                    let _ = p.push(l);
                    let _ = p.push(r);
                }
            };
            push_stereo(&mut ctx.bus_producers[0], outputs[2], outputs[3]);
            push_stereo(&mut ctx.bus_producers[1], outputs[4], outputs[5]);
            push_stereo(&mut ctx.bus_producers[2], outputs[0], outputs[1]);
        }

        let bytes = chunk * 2 * size_of::<f32>();
        // SAFETY: `master_buf` has `bytes` valid bytes, copied immediately by libpulse (free_cb = None).
        if unsafe {
            (ctx.api.stream_write)(
                stream,
                ctx.master_buf.as_ptr().cast(),
                bytes,
                None,
                0,
                PA_SEEK_RELATIVE,
            )
        } < 0
        {
            break;
        }
        remaining -= chunk;
    }
}

unsafe extern "C" fn on_bus_write(stream: *mut c_void, nbytes: usize, userdata: *mut c_void) {
    // SAFETY: `userdata` is exclusively accessed by PulseAudio's single mainloop thread.
    let ctx = unsafe { &mut *userdata.cast::<BusOutCtx>() };
    let total_frames = nbytes / (2 * size_of::<f32>());
    let mut remaining = total_frames;

    // Keep queued bus latency bounded if a virtual bus lags behind master.
    let drop_frames = backlog_drop_frames(ctx.consumer.slots(), total_frames, 2, ctx.buffer_frames);
    for _ in 0..drop_frames * 2 {
        let _ = ctx.consumer.pop();
    }

    while remaining > 0 {
        let chunk = remaining.min(ctx.buffer_frames);
        ctx.scratch.clear();
        for _ in 0..chunk {
            let left = ctx.consumer.pop().unwrap_or(0.0);
            let right = ctx.consumer.pop().unwrap_or(0.0);
            ctx.scratch.extend_from_slice(&[left, right]);
        }
        let bytes = chunk * 2 * size_of::<f32>();
        // SAFETY: `scratch` has `bytes` valid bytes, copied immediately by libpulse (free_cb = None).
        if unsafe {
            (ctx.api.stream_write)(
                stream,
                ctx.scratch.as_ptr().cast(),
                bytes,
                None,
                0,
                PA_SEEK_RELATIVE,
            )
        } < 0
        {
            break;
        }
        remaining -= chunk;
    }
}

struct PulseEngine {
    api: &'static PulseAsyncApi,
    mainloop: *mut c_void,
    context: *mut c_void,
    rec_streams: Vec<*mut c_void>,
    bus_streams: [*mut c_void; OUTPUT_BUSES],
    master_stream: *mut c_void,
    alive: Arc<AtomicBool>,
    _notify: Box<NotifyCtx>,
    #[allow(clippy::vec_box)]
    // Each InputCtx's address is handed to libpulse as callback userdata.
    _inputs: Vec<Box<InputCtx>>,
    #[allow(clippy::vec_box)]
    // Each BusOutCtx's address is handed to libpulse as callback userdata and dropped only after Drop stops the mainloop.
    _buses: Vec<Box<BusOutCtx>>,
    _output: Box<OutputCtx>,
}

// SAFETY: `PulseEngine` is only constructed on discovery and dropped cleanly
// (stopping PulseAudio's threaded mainloop before freeing owned contexts).
unsafe impl Send for PulseEngine {}

impl PulseEngine {
    fn start(
        hw_sink: &str,
        hw_source: &str,
        hw_channels: usize,
        rate: u32,
        buffer_frames: usize,
        matrix: Arc<MixerMatrix>,
    ) -> std::result::Result<Self, String> {
        let api = PulseAsyncApi::get()?;
        // SAFETY: mainloop owns the background thread; locked around setup/teardown.
        unsafe {
            let mainloop = (api.ml_new)();
            if mainloop.is_null() {
                return Err("pa_threaded_mainloop_new failed".into());
            }
            let alive = Arc::new(AtomicBool::new(true));
            let notify = Box::new(NotifyCtx {
                api,
                mainloop,
                alive: Arc::clone(&alive),
                rt_promoted: AtomicBool::new(false),
            });
            let notify_ptr = (&raw const *notify).cast_mut().cast::<c_void>();
            let ml_api = (api.ml_get_api)(mainloop);
            let app_name = c"VibeFuse Mixer";
            let context = (api.ctx_new)(ml_api, app_name.as_ptr());
            if context.is_null() {
                (api.ml_free)(mainloop);
                return Err("pa_context_new failed".into());
            }
            (api.ctx_set_state_cb)(context, Some(on_context_state), notify_ptr);

            if (api.ml_start)(mainloop) < 0 {
                (api.ctx_unref)(context);
                (api.ml_free)(mainloop);
                return Err("pa_threaded_mainloop_start failed".into());
            }

            (api.ml_lock)(mainloop);
            if (api.ctx_connect)(
                context,
                std::ptr::null(),
                PA_CONTEXT_NOFLAGS,
                std::ptr::null(),
            ) < 0
            {
                (api.ml_unlock)(mainloop);
                (api.ml_stop)(mainloop);
                (api.ctx_unref)(context);
                (api.ml_free)(mainloop);
                return Err("pa_context_connect failed".into());
            }
            loop {
                let state = (api.ctx_get_state)(context);
                if state == PA_CONTEXT_READY {
                    break;
                }
                if state == PA_CONTEXT_FAILED || state == PA_CONTEXT_TERMINATED {
                    (api.ctx_disconnect)(context);
                    (api.ctx_unref)(context);
                    (api.ml_unlock)(mainloop);
                    (api.ml_stop)(mainloop);
                    (api.ml_free)(mainloop);
                    return Err("PulseAudio context failed to connect".into());
                }
                (api.ml_wait)(mainloop);
            }

            let mut inputs = Vec::with_capacity(INPUT_STREAMS);
            let mut consumers = Vec::with_capacity(INPUT_STREAMS);
            let input_channels = [hw_channels, 2, 2, 2, 2];
            let input_specs = [
                (hw_source.to_owned(), hw_channels),
                ("vibefuse_main.monitor".to_owned(), 2),
                ("vibefuse_virt34.monitor".to_owned(), 2),
                ("vibefuse_virt56.monitor".to_owned(), 2),
                ("vibefuse_virt78.monitor".to_owned(), 2),
            ];
            for (_, ch) in &input_specs {
                let (producer, consumer) = RingBuffer::<f32>::new(MAX_RING_FRAMES * *ch);
                inputs.push(Box::new(InputCtx { api, producer }));
                consumers.push(consumer);
            }
            let consumers: [Consumer<f32>; INPUT_STREAMS] =
                consumers.try_into().expect("5 input consumers");

            let mut bus_producers = Vec::with_capacity(OUTPUT_BUSES);
            let mut buses = Vec::with_capacity(OUTPUT_BUSES);
            for _ in 0..OUTPUT_BUSES {
                let (producer, consumer) = RingBuffer::<f32>::new(MAX_RING_FRAMES * 2);
                bus_producers.push(producer);
                buses.push(Box::new(BusOutCtx {
                    api,
                    consumer,
                    scratch: Vec::with_capacity(buffer_frames * 2),
                    buffer_frames,
                }));
            }
            let bus_producers: [Producer<f32>; OUTPUT_BUSES] =
                bus_producers.try_into().expect("3 bus producers");

            let output = Box::new(OutputCtx {
                api,
                matrix,
                consumers,
                input_channels,
                bus_producers,
                scratch_in: [[0.0; 2]; INPUT_STREAMS],
                master_buf: Vec::with_capacity(buffer_frames * 2),
                buffer_frames,
            });

            let mut rec_streams = Vec::with_capacity(INPUT_STREAMS);
            let mut engine = Self {
                api,
                mainloop,
                context,
                rec_streams: Vec::new(),
                bus_streams: [std::ptr::null_mut(); OUTPUT_BUSES],
                master_stream: std::ptr::null_mut(),
                alive,
                _notify: notify,
                _inputs: inputs,
                _buses: buses,
                _output: output,
            };
            let output_ptr = (&raw mut *engine._output).cast::<c_void>();

            // Connect the 3 virtual capture bus playback streams with their own ring-buffered write callbacks.
            for (bus_idx, &bus_name) in INTERNAL_BUS_SINKS.iter().enumerate() {
                let bus_ptr = (&raw mut *engine._buses[bus_idx]).cast::<c_void>();
                let stream = connect_playback(
                    api,
                    mainloop,
                    context,
                    notify_ptr,
                    bus_name,
                    &format!("VibeFuse Bus {}", bus_idx + 1),
                    rate,
                    buffer_frames,
                    Some(on_bus_write),
                    bus_ptr,
                );
                match stream {
                    Ok(s) => {
                        engine.bus_streams[bus_idx] = s;
                    }
                    Err(err) => {
                        (api.ml_unlock)(mainloop);
                        drop(engine);
                        return Err(err);
                    }
                }
            }

            // Connect the 5 record streams.
            for (i, (dev, ch)) in input_specs.iter().enumerate() {
                let input_ptr = (&raw mut *engine._inputs[i]).cast::<c_void>();
                match connect_record(
                    api,
                    mainloop,
                    context,
                    notify_ptr,
                    dev,
                    &format!("VibeFuse Input {}", i + 1),
                    rate,
                    buffer_frames,
                    *ch,
                    input_ptr,
                ) {
                    Ok(s) => rec_streams.push(s),
                    Err(err) => {
                        engine.rec_streams = rec_streams;
                        (api.ml_unlock)(mainloop);
                        drop(engine);
                        return Err(err);
                    }
                }
            }
            engine.rec_streams = rec_streams;

            // Connect the master playback stream on MiniFuse 1 Line1.
            match connect_playback(
                api,
                mainloop,
                context,
                notify_ptr,
                hw_sink,
                "VibeFuse Monitor & Phones",
                rate,
                buffer_frames,
                Some(on_master_write),
                output_ptr,
            ) {
                Ok(s) => engine.master_stream = s,
                Err(err) => {
                    (api.ml_unlock)(mainloop);
                    drop(engine);
                    return Err(err);
                }
            }

            (api.ml_unlock)(mainloop);
            Ok(engine)
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn connect_record(
    api: &'static PulseAsyncApi,
    mainloop: *mut c_void,
    context: *mut c_void,
    notify_ptr: *mut c_void,
    device: &str,
    name: &str,
    rate: u32,
    buffer_frames: usize,
    channels: usize,
    input_ptr: *mut c_void,
) -> std::result::Result<*mut c_void, String> {
    let spec = PaSampleSpec {
        format: PA_SAMPLE_FLOAT32NE,
        rate,
        channels: channels as u8,
    };
    let frag = (buffer_frames * channels * size_of::<f32>()) as u32;
    let attr = PaBufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: frag,
    };
    let name_c = CString::new(name).unwrap_or_default();
    let dev_c = CString::new(device).unwrap_or_default();
    // SAFETY: called with `mainloop` locked.
    unsafe {
        let stream = (api.stream_new)(context, name_c.as_ptr(), &spec, std::ptr::null());
        if stream.is_null() {
            return Err(format!("failed to create record stream for {device}"));
        }
        (api.stream_set_state_cb)(stream, Some(on_stream_state), notify_ptr);
        (api.stream_set_read_cb)(stream, Some(on_input_read), input_ptr);
        let flags = PA_STREAM_ADJUST_LATENCY | PA_STREAM_DONT_MOVE;
        if (api.stream_connect_record)(stream, dev_c.as_ptr(), &attr, flags) < 0 {
            (api.stream_unref)(stream);
            return Err(format!("failed to connect record stream to {device}"));
        }
        wait_stream_ready(api, mainloop, stream, device)?;
        Ok(stream)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn connect_playback(
    api: &'static PulseAsyncApi,
    mainloop: *mut c_void,
    context: *mut c_void,
    notify_ptr: *mut c_void,
    device: &str,
    name: &str,
    rate: u32,
    buffer_frames: usize,
    write_cb: Option<PaStreamRequestCb>,
    write_ptr: *mut c_void,
) -> std::result::Result<*mut c_void, String> {
    let spec = PaSampleSpec {
        format: PA_SAMPLE_FLOAT32NE,
        rate,
        channels: 2,
    };
    let block = (buffer_frames * 2 * size_of::<f32>()) as u32;
    let attr = PaBufferAttr {
        maxlength: u32::MAX,
        tlength: block * 2,
        prebuf: 0,
        minreq: block,
        fragsize: u32::MAX,
    };
    let name_c = CString::new(name).unwrap_or_default();
    let dev_c = CString::new(device).unwrap_or_default();
    // SAFETY: called with `mainloop` locked.
    unsafe {
        let stream = (api.stream_new)(context, name_c.as_ptr(), &spec, std::ptr::null());
        if stream.is_null() {
            return Err(format!("failed to create playback stream for {device}"));
        }
        (api.stream_set_state_cb)(stream, Some(on_stream_state), notify_ptr);
        if write_cb.is_some() {
            (api.stream_set_write_cb)(stream, write_cb, write_ptr);
        }
        let flags = PA_STREAM_ADJUST_LATENCY | PA_STREAM_DONT_MOVE;
        if (api.stream_connect_playback)(
            stream,
            dev_c.as_ptr(),
            &attr,
            flags,
            std::ptr::null(),
            std::ptr::null_mut(),
        ) < 0
        {
            (api.stream_unref)(stream);
            return Err(format!("failed to connect playback stream to {device}"));
        }
        wait_stream_ready(api, mainloop, stream, device)?;
        Ok(stream)
    }
}

unsafe fn wait_stream_ready(
    api: &'static PulseAsyncApi,
    mainloop: *mut c_void,
    stream: *mut c_void,
    device: &str,
) -> std::result::Result<(), String> {
    // SAFETY: called with `mainloop` locked.
    unsafe {
        loop {
            let state = (api.stream_get_state)(stream);
            if state == PA_STREAM_READY {
                return Ok(());
            }
            if state == PA_STREAM_FAILED || state == PA_STREAM_TERMINATED {
                (api.stream_unref)(stream);
                return Err(format!("stream failed for {device}"));
            }
            (api.ml_wait)(mainloop);
        }
    }
}

impl Drop for PulseEngine {
    fn drop(&mut self) {
        // SAFETY: stops the PulseAudio thread before owned contexts/buffers drop.
        unsafe {
            (self.api.ml_lock)(self.mainloop);
            if !self.master_stream.is_null() {
                (self.api.stream_disconnect)(self.master_stream);
                (self.api.stream_unref)(self.master_stream);
                self.master_stream = std::ptr::null_mut();
            }
            for stream in self.rec_streams.drain(..) {
                if !stream.is_null() {
                    (self.api.stream_disconnect)(stream);
                    (self.api.stream_unref)(stream);
                }
            }
            for bus in &mut self.bus_streams {
                if !bus.is_null() {
                    (self.api.stream_disconnect)(*bus);
                    (self.api.stream_unref)(*bus);
                    *bus = std::ptr::null_mut();
                }
            }
            if !self.context.is_null() {
                (self.api.ctx_disconnect)(self.context);
                (self.api.ctx_unref)(self.context);
                self.context = std::ptr::null_mut();
            }
            (self.api.ml_unlock)(self.mainloop);
            (self.api.ml_stop)(self.mainloop);
            (self.api.ml_free)(self.mainloop);
        }
    }
}

fn run_pactl(args: &[&str]) -> std::result::Result<String, String> {
    let output = Command::new("pactl")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("pactl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("pactl exited with {}", output.status)
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn unload_stale_modules() {
    let Ok(text) = run_pactl(&["list", "short", "modules"]) else {
        return;
    };
    let mut ids = Vec::new();
    for line in text.lines() {
        if line.contains("vibefuse_")
            && let Some(id) = line.split_whitespace().next()
        {
            ids.push(id.to_owned());
        }
    }
    for id in ids.into_iter().rev() {
        let _ = run_pactl(&["unload-module", &id]);
    }
}

fn load_module(args: &[String]) -> std::result::Result<String, String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_pactl(&refs)?;
    let id = out.trim().to_owned();
    if id.is_empty() {
        return Err("pactl returned empty module id".into());
    }
    Ok(id)
}

#[derive(Deserialize)]
struct PactlEndpoint {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    sample_specification: String,
    #[serde(default)]
    properties: HashMap<String, String>,
}

fn is_minifuse(dev: &PactlEndpoint, serial: &str) -> bool {
    let vendor = dev
        .properties
        .get("device.vendor.id")
        .map(|v| v.trim_start_matches("0x"));
    let product = dev
        .properties
        .get("device.product.id")
        .map(|v| v.trim_start_matches("0x"));
    let id_match = vendor.is_some_and(|v| v.eq_ignore_ascii_case("1c75"))
        && product.is_some_and(|p| p.eq_ignore_ascii_case("af80"));
    let name_match = dev.name.to_ascii_lowercase().contains("minifuse")
        || dev.description.to_ascii_lowercase().contains("minifuse");
    if !id_match && !name_match {
        return false;
    }
    serial.is_empty() || dev.name.contains(serial) || !dev.name.contains("usb-")
}

fn find_hardware_endpoints(
    serial: &str,
) -> std::result::Result<(String, String, usize, u32), String> {
    let sinks_json = run_pactl(&["-f", "json", "list", "sinks"])?;
    let sources_json = run_pactl(&["-f", "json", "list", "sources"])?;
    let sinks: Vec<PactlEndpoint> =
        serde_json::from_str(&sinks_json).map_err(|e| format!("pactl sinks json: {e}"))?;
    let sources: Vec<PactlEndpoint> =
        serde_json::from_str(&sources_json).map_err(|e| format!("pactl sources json: {e}"))?;

    let sink = sinks
        .iter()
        .filter(|s| is_minifuse(s, serial))
        .max_by_key(|s| {
            let low = s.name.to_ascii_lowercase();
            let desc = s.description.to_ascii_lowercase();
            (
                low.contains("line1") || desc.contains("direct"),
                !low.contains("line2") && !desc.contains("loopback"),
            )
        })
        .ok_or_else(|| "MiniFuse 1 PipeWire output not found".to_owned())?;

    let source = sources
        .iter()
        .filter(|s| {
            !s.name.ends_with(".monitor")
                && !s
                    .properties
                    .get("device.class")
                    .is_some_and(|c| c.eq_ignore_ascii_case("monitor"))
                && is_minifuse(s, serial)
        })
        .max_by_key(|s| {
            let low = s.name.to_ascii_lowercase();
            let desc = s.description.to_ascii_lowercase();
            (
                low.contains("__mic__") || desc.contains("mic/line/inst"),
                !low.contains("line2") && !desc.contains("loopback"),
            )
        })
        .ok_or_else(|| "MiniFuse 1 PipeWire microphone not found".to_owned())?;

    let rate = source
        .properties
        .get("audio.rate")
        .or_else(|| sink.properties.get("audio.rate"))
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&r| r > 0)
        .or_else(|| {
            sink.sample_specification
                .split_whitespace()
                .find_map(|tok| tok.strip_suffix("Hz").and_then(|n| n.parse::<u32>().ok()))
        })
        .unwrap_or(DEFAULT_RATE);
    let channels = source
        .properties
        .get("audio.channels")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&c| c > 0)
        .or_else(|| {
            source
                .sample_specification
                .split_whitespace()
                .find_map(|tok| tok.strip_suffix("ch").and_then(|n| n.parse::<usize>().ok()))
        })
        .unwrap_or(1)
        .clamp(1, 2);

    Ok((sink.name.clone(), source.name.clone(), channels, rate))
}

fn create_virtual_devices() -> std::result::Result<Vec<String>, String> {
    unload_stale_modules();
    let mut modules = Vec::new();
    let cleanup = |loaded: Vec<String>| {
        for id in loaded.into_iter().rev() {
            let _ = run_pactl(&["unload-module", &id]);
        }
    };

    for (name, desc) in VIRTUAL_SINKS {
        let desc_prop = format!("sink_properties=\"device.description='{desc}'\"");
        let args = vec![
            "load-module".to_owned(),
            "module-null-sink".to_owned(),
            format!("sink_name={name}"),
            "channels=2".to_owned(),
            "channel_map=front-left,front-right".to_owned(),
            desc_prop,
        ];
        match load_module(&args) {
            Ok(id) => modules.push(id),
            Err(err) => {
                cleanup(modules);
                return Err(err);
            }
        }
    }

    for (bus, src, desc) in VIRTUAL_SOURCES {
        let bus_desc = format!("sink_properties=\"device.description='{desc} Bus'\"");
        let bus_args = vec![
            "load-module".to_owned(),
            "module-null-sink".to_owned(),
            format!("sink_name={bus}"),
            "channels=2".to_owned(),
            "channel_map=front-left,front-right".to_owned(),
            bus_desc,
        ];
        match load_module(&bus_args) {
            Ok(id) => modules.push(id),
            Err(err) => {
                cleanup(modules);
                return Err(err);
            }
        }
        let src_desc = format!("source_properties=\"device.description='{desc}'\"");
        let src_args = vec![
            "load-module".to_owned(),
            "module-remap-source".to_owned(),
            format!("master={bus}.monitor"),
            format!("source_name={src}"),
            "channels=2".to_owned(),
            "channel_map=front-left,front-right".to_owned(),
            "remix=no".to_owned(),
            src_desc,
        ];
        match load_module(&src_args) {
            Ok(id) => modules.push(id),
            Err(err) => {
                cleanup(modules);
                return Err(err);
            }
        }
    }

    Ok(modules)
}

pub fn hardware_endpoints_ready(serial: &str) -> bool {
    find_hardware_endpoints(serial).is_ok()
}

pub struct PipeWireMixer {
    hw_sink: String,
    hw_source: String,
    hw_channels: usize,
    rate: u32,
    frames: usize,
    matrix: Arc<MixerMatrix>,
    engine: Option<PulseEngine>,
    modules: Vec<String>,
}

impl PulseEngine {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl PipeWireMixer {
    pub fn is_healthy(&self) -> bool {
        self.engine.as_ref().is_some_and(PulseEngine::is_alive)
    }

    pub fn start(serial: &str) -> std::result::Result<Self, String> {
        let (hw_sink, hw_source, hw_channels, rate) = find_hardware_endpoints(serial)?;
        let frames = target_buffer_frames();
        let modules = create_virtual_devices()?;
        let matrix = Arc::new(MixerMatrix::default());
        match PulseEngine::start(
            &hw_sink,
            &hw_source,
            hw_channels,
            rate,
            frames,
            Arc::clone(&matrix),
        ) {
            Ok(engine) => Ok(Self {
                hw_sink,
                hw_source,
                hw_channels,
                rate,
                frames,
                matrix,
                engine: Some(engine),
                modules,
            }),
            Err(err) => {
                for id in modules.into_iter().rev() {
                    let _ = run_pactl(&["unload-module", &id]);
                }
                Err(err)
            }
        }
    }

    pub fn sync_buffer_frames(&mut self) {
        let wanted = target_buffer_frames();
        if wanted == self.frames {
            return;
        }
        self.engine.take();
        match PulseEngine::start(
            &self.hw_sink,
            &self.hw_source,
            self.hw_channels,
            self.rate,
            wanted,
            Arc::clone(&self.matrix),
        ) {
            Ok(engine) => {
                self.engine = Some(engine);
                self.frames = wanted;
            }
            Err(_) => {
                self.engine = None;
            }
        }
    }

    pub fn set(&mut self, property: &[u8]) -> Result<()> {
        self.matrix.apply_property(property)
    }

    pub fn get(&mut self, property: &mut [u8]) -> Result<()> {
        self.matrix.fill_meters(property)
    }
}

impl Drop for PipeWireMixer {
    fn drop(&mut self) {
        self.engine.take();
        for id in self.modules.drain(..).rev() {
            let _ = run_pactl(&["unload-module", &id]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::sls::{self, Sls};

    #[test]
    fn sls_gains_and_meters_round_trip_through_pipewire_matrix() {
        let matrix = MixerMatrix::default();
        let mut sls = Sls::default();
        // Unmute Main 1/2 in Monitor & Phones and set output to 0 dB.
        sls.apply(sls::SlsControl::Mute {
            mix: 0,
            source: 1,
            muted: false,
        });
        let gains = sls.all_gains();
        for prop in gains.properties() {
            matrix.apply_property(&prop).unwrap();
        }

        let mut inputs = [0.0f32; IN_CHANNELS];
        inputs[1] = 0.5; // Main 1/2 L
        inputs[2] = 0.25; // Main 1/2 R
        let mut outputs = [0.0f32; OUT_CHANNELS];
        matrix.mix_frame(&inputs, &mut outputs);
        assert!((outputs[0] - 0.5).abs() < 1e-4, "left={}", outputs[0]);
        assert!((outputs[1] - 0.25).abs() < 1e-4, "right={}", outputs[1]);

        let mut query = sls::meters_query();
        matrix.fill_meters(&mut query).unwrap();
        let meters = sls::parse_meters(&query).unwrap();
        assert!((meters.sources[1][0] - (-6.02)).abs() < 0.05);
        assert!((meters.mixes[0][0] - (-6.02)).abs() < 0.05);
        assert!((meters.mixes[0][1] - (-12.04)).abs() < 0.05);

        // Peaks reset after being read.
        let mut query2 = sls::meters_query();
        matrix.fill_meters(&mut query2).unwrap();
        assert!(sls::parse_meters(&query2).unwrap().is_silent());
    }

    #[test]
    fn backlog_trim_preserves_full_pipewire_quantum() {
        assert_eq!(backlog_drop_frames(1024 * 2, 1024, 2, 256), 0);
        assert_eq!(backlog_drop_frames(4096 * 2, 1024, 2, 256), 3072);
        assert_eq!(backlog_drop_frames(128 * 2, 64, 2, 64), 0);
        assert_eq!(backlog_drop_frames(129 * 2, 64, 2, 64), 65);
    }
}
