//! Native PipeWire software mixer for Linux, giving the same 3 mixes and
//! virtual devices as Arturia's Windows driver (`sls.rs`):
//!
//! - Playback sinks (`Audio/Sink`): `VibeFuse Main 1/2`,
//!   `VibeFuse Virtual 3/4`, `VibeFuse Virtual 5/6`, `VibeFuse Virtual 7/8`.
//! - Capture sources (`Audio/Source/Virtual`): `VibeFuse Mix 3/4`,
//!   `VibeFuse Mix 5/6`, `VibeFuse Loopback Main 7/8` (mirror of Monitor & Phones).
//!
//! All virtual nodes are created directly via `libpipewire-0.3.so.0` with
//! `object.linger = "false"` and mixed in-graph inside a single real-time
//! `pw_filter` callback — no PulseAudio layer, no ringbuffers, no extra build
//! headers or crates required.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::pipewire::{
    self, PW_FILTER_FLAG_RT_PROCESS, PW_FILTER_PORT_FLAG_MAP_BUFFERS, PW_FILTER_STATE_ERROR,
    PW_FILTER_STATE_PAUSED, PW_ID_ANY, PipeWireApi, PortKind, PwFilterEvents, PwLink, PwNodeProxy,
    SPA_DIRECTION_INPUT, SPA_DIRECTION_OUTPUT, SpaHook, SpaIoPosition,
};
use super::{Error, Result};

const MAGIC: u32 = 0x4D;
const PROPERTY_GAINS: u32 = 200;
const PROPERTY_OUTPUTS: u32 = 201;
const PROPERTY_METERS_ON: u32 = 300;
const PROPERTY_METERS: u32 = 301;

const IN_CHANNELS: usize = 9;
const OUT_CHANNELS: usize = 6;
const MIXER_PW_OUT_PORTS: usize = 8;
const UNITY: f32 = 16_777_216.0;
const DEFAULT_BUFFER_FRAMES: usize = 256;
const DEFAULT_RATE: u32 = 48_000;
const METER_FLOOR_CENTI_DB: i16 = -12_000;
const MIXER_PW_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const MIXER_WAIT_NODES_TIMEOUT: Duration = Duration::from_millis(1_000);

static TARGET_BUFFER_FRAMES: AtomicUsize = AtomicUsize::new(DEFAULT_BUFFER_FRAMES);

pub fn set_buffer_frames(frames: usize) {
    TARGET_BUFFER_FRAMES.store(frames.clamp(32, 1024), Ordering::Relaxed);
}

fn target_buffer_frames() -> usize {
    TARGET_BUFFER_FRAMES.load(Ordering::Relaxed)
}

const VIRTUAL_SINKS: [(&str, &str); 4] = [
    ("vibefuse_main", "VibeFuse Main 1/2"),
    ("vibefuse_virt34", "VibeFuse Virtual 3/4"),
    ("vibefuse_virt56", "VibeFuse Virtual 5/6"),
    ("vibefuse_virt78", "VibeFuse Virtual 7/8"),
];

const VIRTUAL_SOURCES: [(&str, &str); 3] = [
    ("vibefuse_mix34", "VibeFuse Mix 3/4"),
    ("vibefuse_mix56", "VibeFuse Mix 5/6"),
    ("vibefuse_loopback78", "VibeFuse Loopback Main 7/8"),
];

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

struct MixerEndpoints<'a> {
    hw_sink: &'a str,
    hw_source: &'a str,
    virtual_sinks: [&'a str; 4],
    virtual_sources: [&'a str; 3],
}

struct PipeWireMixerState {
    api: &'static PipeWireApi,
    thread_loop: *mut c_void,
    matrix: Arc<MixerMatrix>,
    in_ports: [*mut c_void; IN_CHANNELS],
    out_ports: [*mut c_void; MIXER_PW_OUT_PORTS],
    filter_state: AtomicI32,
    alive: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

unsafe extern "C" fn on_mixer_state_changed(
    data: *mut c_void,
    _old: c_int,
    new_state: c_int,
    error: *const c_char,
) {
    // SAFETY: `data` stays alive until after `pw_filter_destroy` completes.
    let state = unsafe { &*data.cast::<PipeWireMixerState>() };
    state.filter_state.store(new_state, Ordering::Release);
    if new_state == PW_FILTER_STATE_ERROR {
        if let Ok(mut slot) = state.last_error.try_lock() {
            let msg = if error.is_null() {
                "PipeWire mixer filter error".to_owned()
            } else {
                unsafe { CStr::from_ptr(error) }
                    .to_string_lossy()
                    .into_owned()
            };
            *slot = Some(msg);
        }
        state.alive.store(false, Ordering::Release);
    }
    unsafe { (state.api.thread_loop_signal)(state.thread_loop, false) };
}

unsafe extern "C" fn on_mixer_process(data: *mut c_void, position: *mut SpaIoPosition) {
    if position.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `data` stays alive until after `pw_filter_destroy` returns, and
        // `position` is valid for this RT cycle. Zero allocations, zero blocking locks.
        let state = unsafe { &*data.cast::<PipeWireMixerState>() };
        let frames = unsafe { (*position).clock.duration as usize };
        if frames == 0 {
            return;
        }
        let mut in_ptrs = [std::ptr::null::<f32>(); IN_CHANNELS];
        for (dst, &port) in in_ptrs.iter_mut().zip(&state.in_ports) {
            if !port.is_null() {
                *dst = unsafe { (state.api.filter_get_dsp_buffer)(port, frames as u32) }.cast();
            }
        }
        let mut out_ptrs = [std::ptr::null_mut::<f32>(); MIXER_PW_OUT_PORTS];
        for (dst, &port) in out_ptrs.iter_mut().zip(&state.out_ports) {
            if !port.is_null() {
                *dst = unsafe { (state.api.filter_get_dsp_buffer)(port, frames as u32) }.cast();
            }
        }
        for i in 0..frames {
            let mut inputs = [0.0f32; IN_CHANNELS];
            for (dst, &ptr) in inputs.iter_mut().zip(&in_ptrs) {
                if !ptr.is_null() {
                    // SAFETY: PipeWire guarantees `frames` readable floats per non-null DSP buffer.
                    *dst = unsafe { *ptr.add(i) };
                }
            }
            let mut outputs = [0.0f32; OUT_CHANNELS];
            state.matrix.mix_frame(&inputs, &mut outputs);
            let mapped = [
                outputs[0], // master FL
                outputs[1], // master FR
                outputs[2], // mix34 FL
                outputs[3], // mix34 FR
                outputs[4], // mix56 FL
                outputs[5], // mix56 FR
                outputs[0], // loopback78 FL (mirror of Monitor & Phones)
                outputs[1], // loopback78 FR
            ];
            for (&ptr, value) in out_ptrs.iter().zip(mapped) {
                if !ptr.is_null() {
                    // SAFETY: PipeWire guarantees `frames` writable floats per non-null DSP buffer.
                    unsafe { *ptr.add(i) = value };
                }
            }
        }
    }));
}

static MIXER_FILTER_EVENTS: PwFilterEvents = PwFilterEvents {
    version: pipewire::PW_VERSION_FILTER_EVENTS,
    destroy: None,
    state_changed: Some(on_mixer_state_changed),
    io_changed: None,
    param_changed: None,
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_mixer_process),
    drained: None,
    command: None,
};

struct MixerFilter {
    filter: *mut c_void,
    links: Vec<PwLink>,
    _hook: Box<SpaHook>,
    _state: Box<PipeWireMixerState>,
}

// SAFETY: created and destroyed only under the PipeWire thread loop lock.
unsafe impl Send for MixerFilter {}

impl MixerFilter {
    /// Creates, connects, and links the mixer filter on an existing PipeWire core.
    ///
    /// # Safety
    /// Caller must NOT hold `thread_loop`'s lock on entry (this function unlocks
    /// while polling `pw-dump`), and `core` must outlive this filter.
    #[allow(clippy::too_many_arguments)]
    unsafe fn start(
        api: &'static PipeWireApi,
        thread_loop: *mut c_void,
        core: *mut c_void,
        endpoints: &MixerEndpoints<'_>,
        rate: u32,
        buffer_frames: usize,
        matrix: Arc<MixerMatrix>,
        alive: Arc<AtomicBool>,
        last_error: Arc<Mutex<Option<String>>>,
        deadline: Instant,
    ) -> std::result::Result<Self, String> {
        let mon_names = endpoints
            .virtual_sinks
            .map(|name| format!("{name}.monitor"));
        let requirements = [
            (endpoints.hw_source, PortKind::Source, 1),
            (endpoints.hw_sink, PortKind::Sink, 1),
            (mon_names[0].as_str(), PortKind::Source, 2),
            (mon_names[1].as_str(), PortKind::Source, 2),
            (mon_names[2].as_str(), PortKind::Source, 2),
            (mon_names[3].as_str(), PortKind::Source, 2),
            (endpoints.virtual_sources[0], PortKind::Sink, 2),
            (endpoints.virtual_sources[1], PortKind::Sink, 2),
            (endpoints.virtual_sources[2], PortKind::Sink, 2),
        ];
        let wait_timeout =
            MIXER_WAIT_NODES_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
        let graph = pipewire::wait_for_nodes(&requirements, wait_timeout)?;

        let (hw_src_node, hw_src_ports) =
            pipewire::resolve_source_ports(&graph, endpoints.hw_source)
                .ok_or_else(|| format!("source '{}' not found", endpoints.hw_source))?;
        let (hw_dst_node, hw_dst_ports) =
            pipewire::resolve_sink_ports(&graph, endpoints.hw_sink)
                .ok_or_else(|| format!("sink '{}' not found", endpoints.hw_sink))?;
        let mut mon_resolved = Vec::with_capacity(4);
        for mon in &mon_names {
            let (nid, ports) = pipewire::resolve_source_ports(&graph, mon)
                .ok_or_else(|| format!("monitor '{mon}' not found"))?;
            mon_resolved.push((nid, ports[0].link_target(), ports[1].link_target()));
        }
        let mut src_resolved = Vec::with_capacity(3);
        for virt_src in &endpoints.virtual_sources {
            let (nid, ports) = pipewire::resolve_sink_ports(&graph, virt_src)
                .ok_or_else(|| format!("virtual source '{virt_src}' not found"))?;
            src_resolved.push((nid, ports[0].link_target(), ports[1].link_target()));
        }

        let latency = format!("{buffer_frames}/{rate}");
        let filter_props = api.make_props(&[
            ("media.type", "Audio"),
            ("media.category", "Filter"),
            ("media.role", "DSP"),
            ("application.name", "VibeFuse Mixer"),
            ("node.name", "vibefuse_mixer"),
            ("node.description", "VibeFuse Mixer"),
            ("node.latency", &latency),
            ("node.autoconnect", "false"),
        ])?;

        unsafe {
            (api.thread_loop_lock)(thread_loop);
            // `pw_filter_new` takes ownership of `filter_props`.
            let filter = (api.filter_new)(core, c"VibeFuse Mixer".as_ptr(), filter_props);
            if filter.is_null() {
                (api.thread_loop_unlock)(thread_loop);
                return Err("pw_filter_new failed".to_owned());
            }
            let hook = Box::new(SpaHook::zeroed());
            let state = Box::new(PipeWireMixerState {
                api,
                thread_loop,
                matrix,
                in_ports: [std::ptr::null_mut(); IN_CHANNELS],
                out_ports: [std::ptr::null_mut(); MIXER_PW_OUT_PORTS],
                filter_state: AtomicI32::new(0),
                alive: Arc::clone(&alive),
                last_error: Arc::clone(&last_error),
            });
            let mut mf = Self {
                filter,
                links: Vec::new(),
                _hook: hook,
                _state: state,
            };
            let state_ptr = (&raw mut *mf._state).cast::<c_void>();
            (api.filter_add_listener)(filter, &mut *mf._hook, &MIXER_FILTER_EVENTS, state_ptr);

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
                    return Err(format!("pw_filter_add_port failed for {port_name}"));
                }
                Ok(port)
            };

            const IN_PORT_SPECS: [(&str, &str); IN_CHANNELS] = [
                ("in_mic", "MONO"),
                ("in_main_FL", "FL"),
                ("in_main_FR", "FR"),
                ("in_virt34_FL", "FL"),
                ("in_virt34_FR", "FR"),
                ("in_virt56_FL", "FL"),
                ("in_virt56_FR", "FR"),
                ("in_virt78_FL", "FL"),
                ("in_virt78_FR", "FR"),
            ];
            for (i, (name, ch)) in IN_PORT_SPECS.into_iter().enumerate() {
                match add_port(SPA_DIRECTION_INPUT, name, ch) {
                    Ok(port) => mf._state.in_ports[i] = port,
                    Err(err) => {
                        mf.destroy(api);
                        (api.thread_loop_unlock)(thread_loop);
                        return Err(err);
                    }
                }
            }

            const OUT_PORT_SPECS: [(&str, &str); MIXER_PW_OUT_PORTS] = [
                ("out_master_FL", "FL"),
                ("out_master_FR", "FR"),
                ("out_mix34_FL", "FL"),
                ("out_mix34_FR", "FR"),
                ("out_mix56_FL", "FL"),
                ("out_mix56_FR", "FR"),
                ("out_loop78_FL", "FL"),
                ("out_loop78_FR", "FR"),
            ];
            for (i, (name, ch)) in OUT_PORT_SPECS.into_iter().enumerate() {
                match add_port(SPA_DIRECTION_OUTPUT, name, ch) {
                    Ok(port) => mf._state.out_ports[i] = port,
                    Err(err) => {
                        mf.destroy(api);
                        (api.thread_loop_unlock)(thread_loop);
                        return Err(err);
                    }
                }
            }

            if (api.filter_connect)(filter, PW_FILTER_FLAG_RT_PROCESS, std::ptr::null(), 0) < 0 {
                mf.destroy(api);
                (api.thread_loop_unlock)(thread_loop);
                return Err("pw_filter_connect failed".to_owned());
            }

            let my_node_id = loop {
                if !alive.load(Ordering::Acquire) {
                    let msg = last_error
                        .try_lock()
                        .ok()
                        .and_then(|e| e.clone())
                        .unwrap_or_else(|| "PipeWire mixer filter failed".to_owned());
                    mf.destroy(api);
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(msg);
                }
                let nid = (api.filter_get_node_id)(filter);
                if mf._state.filter_state.load(Ordering::Acquire) >= PW_FILTER_STATE_PAUSED
                    && nid != PW_ID_ANY
                {
                    break nid;
                }
                if Instant::now() >= deadline {
                    mf.destroy(api);
                    (api.thread_loop_unlock)(thread_loop);
                    return Err("timed out waiting for PipeWire mixer filter".to_owned());
                }
                (api.thread_loop_timed_wait)(thread_loop, 1);
            };

            let my_node = my_node_id.to_string();
            let hw_src_node_s = hw_src_node.to_string();
            let hw_dst_node_s = hw_dst_node.to_string();
            let hw_src_port = hw_src_ports[0].link_target();
            let hw_dst_l = hw_dst_ports[0].link_target();
            let hw_dst_r = hw_dst_ports.get(1).map(pipewire::PwPort::link_target);
            let mon_node_s: Vec<String> =
                mon_resolved.iter().map(|(n, _, _)| n.to_string()).collect();
            let src_node_s: Vec<String> =
                src_resolved.iter().map(|(n, _, _)| n.to_string()).collect();

            let mut desired: Vec<(&str, &str, &str, &str)> = Vec::with_capacity(17);
            desired.push((
                hw_src_node_s.as_str(),
                hw_src_port.as_str(),
                my_node.as_str(),
                "in_mic",
            ));
            let in_pairs = [
                ("in_main_FL", "in_main_FR"),
                ("in_virt34_FL", "in_virt34_FR"),
                ("in_virt56_FL", "in_virt56_FR"),
                ("in_virt78_FL", "in_virt78_FR"),
            ];
            for (i, (fl_in, fr_in)) in in_pairs.into_iter().enumerate() {
                desired.push((
                    mon_node_s[i].as_str(),
                    mon_resolved[i].1.as_str(),
                    my_node.as_str(),
                    fl_in,
                ));
                desired.push((
                    mon_node_s[i].as_str(),
                    mon_resolved[i].2.as_str(),
                    my_node.as_str(),
                    fr_in,
                ));
            }
            desired.push((
                my_node.as_str(),
                "out_master_FL",
                hw_dst_node_s.as_str(),
                hw_dst_l.as_str(),
            ));
            if let Some(ref right) = hw_dst_r {
                desired.push((
                    my_node.as_str(),
                    "out_master_FR",
                    hw_dst_node_s.as_str(),
                    right.as_str(),
                ));
            }
            let out_pairs = [
                ("out_mix34_FL", "out_mix34_FR"),
                ("out_mix56_FL", "out_mix56_FR"),
                ("out_loop78_FL", "out_loop78_FR"),
            ];
            for (i, (fl_out, fr_out)) in out_pairs.into_iter().enumerate() {
                desired.push((
                    my_node.as_str(),
                    fl_out,
                    src_node_s[i].as_str(),
                    src_resolved[i].1.as_str(),
                ));
                desired.push((
                    my_node.as_str(),
                    fr_out,
                    src_node_s[i].as_str(),
                    src_resolved[i].2.as_str(),
                ));
            }

            let bound_count = Arc::new(AtomicUsize::new(0));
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
                    None,
                ) {
                    Ok(link) => mf.links.push(link),
                    Err(err) => {
                        mf.destroy(api);
                        (api.thread_loop_unlock)(thread_loop);
                        return Err(err);
                    }
                }
            }

            while bound_count.load(Ordering::Acquire) < expected_links
                || mf._state.filter_state.load(Ordering::Acquire) < PW_FILTER_STATE_PAUSED
            {
                if !alive.load(Ordering::Acquire) {
                    let msg = last_error
                        .try_lock()
                        .ok()
                        .and_then(|e| e.clone())
                        .unwrap_or_else(|| "PipeWire mixer link failed".to_owned());
                    mf.destroy(api);
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(msg);
                }
                if Instant::now() >= deadline {
                    mf.destroy(api);
                    (api.thread_loop_unlock)(thread_loop);
                    return Err("timed out waiting for PipeWire mixer links".to_owned());
                }
                (api.thread_loop_timed_wait)(thread_loop, 1);
            }
            (api.thread_loop_unlock)(thread_loop);
            Ok(mf)
        }
    }

    /// Destroys all link proxies and the filter while the thread loop lock is held.
    ///
    /// # Safety
    /// Caller must hold the PipeWire thread loop lock.
    unsafe fn destroy(&mut self, api: &'static PipeWireApi) {
        for link in &mut self.links {
            unsafe { link.destroy(api) };
        }
        self.links.clear();
        if !self.filter.is_null() {
            unsafe { (api.filter_destroy)(self.filter) };
            self.filter = std::ptr::null_mut();
        }
    }
}

fn find_hardware_endpoints(serial: &str) -> std::result::Result<(String, String, u32), String> {
    let graph = pipewire::query_graph()?;
    let sink = pipewire::find_minifuse_sink(&graph, serial)
        .ok_or_else(|| "MiniFuse 1 PipeWire output not found".to_owned())?;
    let source = pipewire::find_minifuse_source(&graph, serial)
        .ok_or_else(|| "MiniFuse 1 PipeWire microphone not found".to_owned())?;
    let rate = source.rate.or(sink.rate).unwrap_or(DEFAULT_RATE);
    Ok((sink.node_name.clone(), source.node_name.clone(), rate))
}

pub fn hardware_endpoints_ready(serial: &str) -> bool {
    find_hardware_endpoints(serial).is_ok()
}

pub struct PipeWireMixer {
    api: &'static PipeWireApi,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    loop_started: bool,
    virtual_nodes: Vec<PwNodeProxy>,
    filter: Option<MixerFilter>,
    alive: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    hw_sink: String,
    hw_source: String,
    virtual_sink_names: [String; 4],
    virtual_source_names: [String; 3],
    rate: u32,
    frames: usize,
    matrix: Arc<MixerMatrix>,
}

// SAFETY: created and mutated synchronously; PipeWire teardown happens under
// the thread loop lock before owned hooks and callback state drop.
unsafe impl Send for PipeWireMixer {}

impl PipeWireMixer {
    pub fn is_healthy(&self) -> bool {
        self.filter.is_some() && self.alive.load(Ordering::Acquire)
    }

    pub fn start(serial: &str) -> std::result::Result<Self, String> {
        let (hw_sink, hw_source, rate) = find_hardware_endpoints(serial)?;
        let frames = target_buffer_frames();
        let sinks = VIRTUAL_SINKS.map(|(n, d)| (n.to_owned(), d.to_owned()));
        let sources = VIRTUAL_SOURCES.map(|(n, d)| (n.to_owned(), d.to_owned()));
        let matrix = Arc::new(MixerMatrix::default());
        Self::start_with_spec(&hw_sink, &hw_source, &sinks, &sources, rate, frames, matrix)
    }

    fn start_with_spec(
        hw_sink: &str,
        hw_source: &str,
        virtual_sinks: &[(String, String); 4],
        virtual_sources: &[(String, String); 3],
        rate: u32,
        frames: usize,
        matrix: Arc<MixerMatrix>,
    ) -> std::result::Result<Self, String> {
        let api = PipeWireApi::get()?;
        let alive = Arc::new(AtomicBool::new(true));
        let last_error = Arc::new(Mutex::new(None));
        let virtual_sink_names = std::array::from_fn(|i| virtual_sinks[i].0.clone());
        let virtual_source_names = std::array::from_fn(|i| virtual_sources[i].0.clone());

        // SAFETY: handles are owned by `mixer` and destroyed in strict order in `Drop`.
        unsafe {
            let thread_loop =
                (api.thread_loop_new)(c"vibefuse-mixer-pw".as_ptr(), std::ptr::null());
            if thread_loop.is_null() {
                return Err("pw_thread_loop_new failed".to_owned());
            }
            let mut mixer = Self {
                api,
                thread_loop,
                context: std::ptr::null_mut(),
                core: std::ptr::null_mut(),
                loop_started: false,
                virtual_nodes: Vec::with_capacity(virtual_sinks.len() + virtual_sources.len()),
                filter: None,
                alive: Arc::clone(&alive),
                last_error: Arc::clone(&last_error),
                hw_sink: hw_sink.to_owned(),
                hw_source: hw_source.to_owned(),
                virtual_sink_names,
                virtual_source_names,
                rate,
                frames,
                matrix: Arc::clone(&matrix),
            };

            let pw_loop = (api.thread_loop_get_loop)(thread_loop);
            let context = (api.context_new)(pw_loop, std::ptr::null_mut(), 0);
            if context.is_null() {
                return Err("pw_context_new failed".to_owned());
            }
            mixer.context = context;

            (api.thread_loop_lock)(thread_loop);
            let core = (api.context_connect)(context, std::ptr::null_mut(), 0);
            if core.is_null() {
                (api.thread_loop_unlock)(thread_loop);
                return Err("pw_context_connect failed".to_owned());
            }
            mixer.core = core;

            let bound_count = Arc::new(AtomicUsize::new(0));
            for (name, desc) in virtual_sinks {
                match PwNodeProxy::create_adapter(
                    api,
                    thread_loop,
                    core,
                    &[
                        ("factory.name", "support.null-audio-sink"),
                        ("node.name", name.as_str()),
                        ("node.description", desc.as_str()),
                        ("media.class", "Audio/Sink"),
                        ("audio.channels", "2"),
                        ("audio.position", "FL,FR"),
                        ("monitor.channel-volumes", "true"),
                    ],
                    Arc::clone(&alive),
                    Arc::clone(&bound_count),
                    Arc::clone(&last_error),
                ) {
                    Ok(node) => mixer.virtual_nodes.push(node),
                    Err(err) => {
                        (api.thread_loop_unlock)(thread_loop);
                        return Err(err);
                    }
                }
            }
            for (name, desc) in virtual_sources {
                match PwNodeProxy::create_adapter(
                    api,
                    thread_loop,
                    core,
                    &[
                        ("factory.name", "support.null-audio-sink"),
                        ("node.name", name.as_str()),
                        ("node.description", desc.as_str()),
                        ("media.class", "Audio/Source/Virtual"),
                        ("audio.channels", "2"),
                        ("audio.position", "FL,FR"),
                    ],
                    Arc::clone(&alive),
                    Arc::clone(&bound_count),
                    Arc::clone(&last_error),
                ) {
                    Ok(node) => mixer.virtual_nodes.push(node),
                    Err(err) => {
                        (api.thread_loop_unlock)(thread_loop);
                        return Err(err);
                    }
                }
            }

            if (api.thread_loop_start)(thread_loop) < 0 {
                (api.thread_loop_unlock)(thread_loop);
                return Err("pw_thread_loop_start failed".to_owned());
            }
            mixer.loop_started = true;

            let expected_nodes = mixer.virtual_nodes.len();
            let deadline = Instant::now() + MIXER_PW_CONNECT_TIMEOUT;
            while bound_count.load(Ordering::Acquire) < expected_nodes {
                if !alive.load(Ordering::Acquire) {
                    let msg = last_error
                        .try_lock()
                        .ok()
                        .and_then(|e| e.clone())
                        .unwrap_or_else(|| "failed to create PipeWire virtual nodes".to_owned());
                    (api.thread_loop_unlock)(thread_loop);
                    return Err(msg);
                }
                if Instant::now() >= deadline {
                    (api.thread_loop_unlock)(thread_loop);
                    return Err("timed out waiting for PipeWire virtual nodes".to_owned());
                }
                (api.thread_loop_timed_wait)(thread_loop, 1);
            }
            (api.thread_loop_unlock)(thread_loop);

            let endpoints = MixerEndpoints {
                hw_sink: &mixer.hw_sink,
                hw_source: &mixer.hw_source,
                virtual_sinks: std::array::from_fn(|i| mixer.virtual_sink_names[i].as_str()),
                virtual_sources: std::array::from_fn(|i| mixer.virtual_source_names[i].as_str()),
            };
            let filter = MixerFilter::start(
                api,
                thread_loop,
                core,
                &endpoints,
                rate,
                frames,
                matrix,
                alive,
                last_error,
                deadline,
            )?;
            mixer.filter = Some(filter);
            Ok(mixer)
        }
    }

    pub fn recover_in_place(&mut self, serial: &str) -> std::result::Result<(), String> {
        self.teardown_pipewire();
        let (hw_sink, hw_source, rate) = find_hardware_endpoints(serial)?;
        let sinks = VIRTUAL_SINKS.map(|(n, d)| (n.to_owned(), d.to_owned()));
        let sources = VIRTUAL_SOURCES.map(|(n, d)| (n.to_owned(), d.to_owned()));
        let fresh = Self::start_with_spec(
            &hw_sink,
            &hw_source,
            &sinks,
            &sources,
            rate,
            target_buffer_frames(),
            Arc::clone(&self.matrix),
        )?;
        *self = fresh;
        Ok(())
    }

    pub fn sync_buffer_frames(&mut self) {
        let wanted = target_buffer_frames();
        if wanted == self.frames {
            return;
        }
        // Replace only the processing filter on the shared core so the virtual
        // sinks and microphones stay alive for connected applications.
        if let Some(mut old) = self.filter.take() {
            // SAFETY: hold thread loop lock around destroying links and filter.
            unsafe {
                (self.api.thread_loop_lock)(self.thread_loop);
                old.destroy(self.api);
                (self.api.thread_loop_unlock)(self.thread_loop);
            }
        }
        let endpoints = MixerEndpoints {
            hw_sink: &self.hw_sink,
            hw_source: &self.hw_source,
            virtual_sinks: std::array::from_fn(|i| self.virtual_sink_names[i].as_str()),
            virtual_sources: std::array::from_fn(|i| self.virtual_source_names[i].as_str()),
        };
        let deadline = Instant::now() + MIXER_PW_CONNECT_TIMEOUT;
        // SAFETY: thread loop lock is not held and `core` outlives the new filter.
        match unsafe {
            MixerFilter::start(
                self.api,
                self.thread_loop,
                self.core,
                &endpoints,
                self.rate,
                wanted,
                Arc::clone(&self.matrix),
                Arc::clone(&self.alive),
                Arc::clone(&self.last_error),
                deadline,
            )
        } {
            Ok(filter) => {
                self.filter = Some(filter);
                self.frames = wanted;
            }
            Err(err) => {
                eprintln!("VibeFuse Mixer buffer change to {wanted} failed: {err}");
                self.alive.store(false, Ordering::Release);
            }
        }
    }

    pub fn set(&mut self, property: &[u8]) -> Result<()> {
        self.matrix.apply_property(property)
    }

    pub fn get(&mut self, property: &mut [u8]) -> Result<()> {
        self.matrix.fill_meters(property)
    }

    fn teardown_pipewire(&mut self) {
        // SAFETY: per pipewire/thread-loop.h, destroy proxies and disconnect
        // core while locked, unlock and stop the loop thread, then destroy the
        // context and thread loop itself.
        unsafe {
            if !self.thread_loop.is_null() {
                (self.api.thread_loop_lock)(self.thread_loop);
                if let Some(mut filter) = self.filter.take() {
                    filter.destroy(self.api);
                }
                for node in &mut self.virtual_nodes {
                    node.destroy(self.api);
                }
                self.virtual_nodes.clear();
                if !self.core.is_null() {
                    (self.api.core_disconnect)(self.core);
                    self.core = std::ptr::null_mut();
                }
                (self.api.thread_loop_unlock)(self.thread_loop);
                if self.loop_started {
                    (self.api.thread_loop_stop)(self.thread_loop);
                    self.loop_started = false;
                }
                if !self.context.is_null() {
                    (self.api.context_destroy)(self.context);
                    self.context = std::ptr::null_mut();
                }
                (self.api.thread_loop_destroy)(self.thread_loop);
                self.thread_loop = std::ptr::null_mut();
            }
        }
    }
}

impl Drop for PipeWireMixer {
    fn drop(&mut self) {
        self.teardown_pipewire();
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
    #[ignore = "needs a local PipeWire server"]
    fn live_pipewire_mixer_routes_audio_to_master_and_buses() {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};

        let pfx = format!("vf_mx_test_{}", std::process::id());
        let frames =
            std::env::var("VIBEFUSE_TEST_FRAMES").map_or(128, |value| value.parse().unwrap());
        let api = PipeWireApi::get().unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let last_error = Arc::new(Mutex::new(None));
        let bound_count = Arc::new(AtomicUsize::new(0));

        // Create isolated mock hardware sink and source via native PipeWire adapters.
        let hw_sink_name = format!("{pfx}_hw");
        let hw_src_name = format!("{pfx}_mic");
        let (tl, ctx, core, hw_nodes) = unsafe {
            let tl = (api.thread_loop_new)(c"vf-mx-test-hw".as_ptr(), std::ptr::null());
            assert!(!tl.is_null());
            let ctx = (api.context_new)((api.thread_loop_get_loop)(tl), std::ptr::null_mut(), 0);
            assert!(!ctx.is_null());
            (api.thread_loop_lock)(tl);
            let core = (api.context_connect)(ctx, std::ptr::null_mut(), 0);
            assert!(!core.is_null());
            let mut hw_nodes = vec![
                PwNodeProxy::create_adapter(
                    api,
                    tl,
                    core,
                    &[
                        ("factory.name", "support.null-audio-sink"),
                        ("node.name", hw_sink_name.as_str()),
                        ("node.description", "Test HW Sink"),
                        ("media.class", "Audio/Sink"),
                        ("audio.channels", "2"),
                        ("audio.position", "FL,FR"),
                    ],
                    Arc::clone(&alive),
                    Arc::clone(&bound_count),
                    Arc::clone(&last_error),
                )
                .unwrap(),
                PwNodeProxy::create_adapter(
                    api,
                    tl,
                    core,
                    &[
                        ("factory.name", "support.null-audio-sink"),
                        ("node.name", hw_src_name.as_str()),
                        ("node.description", "Test HW Mic"),
                        ("media.class", "Audio/Source/Virtual"),
                        ("audio.channels", "2"),
                        ("audio.position", "FL,FR"),
                    ],
                    Arc::clone(&alive),
                    Arc::clone(&bound_count),
                    Arc::clone(&last_error),
                )
                .unwrap(),
            ];
            assert_eq!((api.thread_loop_start)(tl), 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            while bound_count.load(Ordering::Acquire) < 2 {
                assert!(alive.load(Ordering::Acquire), "mock hw node failed");
                assert!(Instant::now() < deadline, "mock hw bind timed out");
                (api.thread_loop_timed_wait)(tl, 1);
            }
            (api.thread_loop_unlock)(tl);
            let _ = &mut hw_nodes;
            (tl, ctx, core, hw_nodes)
        };

        let virtual_sinks = [
            (format!("{pfx}_main"), "Test Main".to_owned()),
            (format!("{pfx}_virt34"), "Test Virt34".to_owned()),
            (format!("{pfx}_virt56"), "Test Virt56".to_owned()),
            (format!("{pfx}_virt78"), "Test Virt78".to_owned()),
        ];
        let virtual_sources = [
            (format!("{pfx}_mix34"), "Test Mix34".to_owned()),
            (format!("{pfx}_mix56"), "Test Mix56".to_owned()),
            (format!("{pfx}_loop78"), "Test Loop78".to_owned()),
        ];

        let matrix = Arc::new(MixerMatrix::default());
        let mut sls = Sls::default();
        sls.apply(sls::SlsControl::Mute {
            mix: 0,
            source: 2,
            muted: false,
        });
        sls.apply(sls::SlsControl::Mute {
            mix: 1,
            source: 2,
            muted: false,
        });
        for prop in sls.all_gains().properties() {
            matrix.apply_property(&prop).unwrap();
        }

        let mut mixer = PipeWireMixer::start_with_spec(
            &hw_sink_name,
            &hw_src_name,
            &virtual_sinks,
            &virtual_sources,
            48_000,
            frames,
            matrix,
        )
        .unwrap();
        assert!(mixer.is_healthy());

        let virt34_name = virtual_sinks[1].0.clone();
        let mix34_name = virtual_sources[0].0.clone();
        let hw_sink_target = hw_sink_name.clone();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_feed = Arc::clone(&stop);
        let feeder = std::thread::spawn(move || {
            let mut child = Command::new("pw-cat")
                .args([
                    "--playback",
                    "--target",
                    &virt34_name,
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
            while !stop_feed.load(Ordering::Relaxed) {
                if stdin.write_all(&chunk).is_err() {
                    break;
                }
            }
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
        });

        let spawn_capture = |target: &str, monitor: bool| {
            let mut args = vec![
                "--record",
                "--target",
                target,
                "--rate=48000",
                "--channels=2",
                "--format=f32",
                "--raw",
            ];
            if monitor {
                args.push("-P");
                args.push("{ stream.capture.sink=true }");
            }
            args.push("-");
            let mut child = Command::new("pw-cat")
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let reader = std::thread::spawn(move || {
                let mut audio = Vec::new();
                let _ = stdout.read_to_end(&mut audio);
                audio
            });
            (child, reader)
        };
        let (mut hw_cap, hw_reader) = spawn_capture(&hw_sink_target, true);
        let (mut m34_cap, m34_reader) = spawn_capture(&mix34_name, false);

        std::thread::sleep(Duration::from_millis(900));
        // Recreate only the filter with a different buffer size; virtual nodes stay alive.
        let next_frames = if frames == 128 { 256 } else { 128 };
        set_buffer_frames(next_frames);
        mixer.sync_buffer_frames();
        assert!(mixer.is_healthy(), "mixer unhealthy after buffer change");
        std::thread::sleep(Duration::from_millis(1_100));

        stop.store(true, Ordering::Relaxed);
        let _ = hw_cap.kill();
        let _ = m34_cap.kill();
        let _ = hw_cap.wait();
        let _ = m34_cap.wait();
        feeder.join().unwrap();
        let hw_audio = hw_reader.join().unwrap();
        let m34_audio = m34_reader.join().unwrap();

        let mix34_node_id = mixer.virtual_nodes[4].node_id();
        drop(mixer);

        // Verify virtual nodes disappeared cleanly after Drop.
        std::thread::sleep(Duration::from_millis(100));
        let graph = pipewire::query_graph().unwrap();
        assert!(!graph.contains_key(&virtual_sources[0].0));
        assert!(!graph.contains_key(&virtual_sinks[1].0));
        assert_ne!(mix34_node_id, PW_ID_ANY);

        unsafe {
            (api.thread_loop_lock)(tl);
            for mut node in hw_nodes {
                node.destroy(api);
            }
            (api.core_disconnect)(core);
            (api.context_destroy)(ctx);
            (api.thread_loop_unlock)(tl);
            (api.thread_loop_stop)(tl);
            (api.thread_loop_destroy)(tl);
        }

        for (label, bytes) in [("master", &hw_audio), ("mix34", &m34_audio)] {
            let samples = bytes.as_chunks::<4>().0;
            assert!(
                samples.len() >= 48_000,
                "not enough audio captured on {label}: {}",
                samples.len()
            );
            let audible = samples[samples.len() - 48_000..]
                .iter()
                .filter(|s| f32::from_le_bytes(**s).abs() > 0.05)
                .count();
            assert!(
                audible >= 40_800,
                "only {audible}/48000 audible samples on {label}"
            );
        }
    }

    #[test]
    #[ignore = "needs a local PipeWire server"]
    fn live_pipewire_mixer_cleans_up_on_failed_start() {
        let pfx = format!("vf_mx_fail_{}", std::process::id());
        let virtual_sinks = [
            (format!("{pfx}_main"), "Test Fail Main".to_owned()),
            (format!("{pfx}_virt34"), "Test Fail Virt34".to_owned()),
            (format!("{pfx}_virt56"), "Test Fail Virt56".to_owned()),
            (format!("{pfx}_virt78"), "Test Fail Virt78".to_owned()),
        ];
        let virtual_sources = [
            (format!("{pfx}_mix34"), "Test Fail Mix34".to_owned()),
            (format!("{pfx}_mix56"), "Test Fail Mix56".to_owned()),
            (format!("{pfx}_loop78"), "Test Fail Loop78".to_owned()),
        ];
        let start = Instant::now();
        let res = PipeWireMixer::start_with_spec(
            &format!("{pfx}_missing_sink"),
            &format!("{pfx}_missing_source"),
            &virtual_sinks,
            &virtual_sources,
            48_000,
            128,
            Arc::new(MixerMatrix::default()),
        );
        assert!(res.is_err(), "expected failure for nonexistent hardware");
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "failed start took {:?}",
            start.elapsed()
        );
        std::thread::sleep(Duration::from_millis(100));
        let graph = pipewire::query_graph().unwrap();
        for (name, _) in virtual_sinks.iter().chain(virtual_sources.iter()) {
            assert!(
                !graph.contains_key(name),
                "stale virtual node remained in PipeWire graph: {name}"
            );
        }
    }
}
