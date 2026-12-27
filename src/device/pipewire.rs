//! Native PipeWire (`libpipewire-0.3.so.0`) in-graph filter, virtual node,
//! link, and graph-discovery helpers.
//!
//! Loaded dynamically at runtime so building needs no PipeWire development
//! headers or extra crates. Graph endpoints are inspected through `pw-dump`,
//! and audio runs directly inside PipeWire's real-time `data-loop` callback
//! (`pw_filter` with `PW_FILTER_FLAG_RT_PROCESS`).

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::ManuallyDrop;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const SPA_DIRECTION_INPUT: c_int = 0;
pub const SPA_DIRECTION_OUTPUT: c_int = 1;

pub const PW_FILTER_STATE_ERROR: c_int = -1;
pub const PW_FILTER_STATE_PAUSED: c_int = 2;
pub const PW_FILTER_STATE_STREAMING: c_int = 3;

pub const PW_FILTER_FLAG_RT_PROCESS: c_int = 1 << 2;
pub const PW_FILTER_PORT_FLAG_MAP_BUFFERS: c_int = 1 << 0;

pub const PW_VERSION_FILTER_EVENTS: u32 = 1;
pub const PW_VERSION_PROXY_EVENTS: u32 = 1;
pub const PW_VERSION_NODE: u32 = 3;
pub const PW_VERSION_LINK: u32 = 3;
pub const PW_ID_ANY: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SpaFraction {
    pub num: u32,
    pub denom: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpaIoClock {
    pub flags: u32,
    pub id: u32,
    pub name: [c_char; 64],
    pub nsec: u64,
    pub rate: SpaFraction,
    pub position: u64,
    pub duration: u64,
    pub delay: i64,
    pub rate_diff: f64,
    pub next_nsec: u64,
    pub target_rate: SpaFraction,
    pub target_duration: u64,
    pub target_seq: u32,
    pub cycle: u32,
    pub xrun: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpaIoPosition {
    pub clock: SpaIoClock,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpaHook([usize; 6]);

impl SpaHook {
    pub fn zeroed() -> Self {
        Self([0; 6])
    }
}

pub type FilterDestroyCb = unsafe extern "C" fn(*mut c_void);
pub type FilterStateChangedCb = unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char);
pub type FilterIoChangedCb = unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, u32);
pub type FilterParamChangedCb = unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *const c_void);
pub type FilterBufferCb = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
pub type FilterProcessCb = unsafe extern "C" fn(*mut c_void, *mut SpaIoPosition);
pub type FilterDrainedCb = unsafe extern "C" fn(*mut c_void);
pub type FilterCommandCb = unsafe extern "C" fn(*mut c_void, *const c_void);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PwFilterEvents {
    pub version: u32,
    pub destroy: Option<FilterDestroyCb>,
    pub state_changed: Option<FilterStateChangedCb>,
    pub io_changed: Option<FilterIoChangedCb>,
    pub param_changed: Option<FilterParamChangedCb>,
    pub add_buffer: Option<FilterBufferCb>,
    pub remove_buffer: Option<FilterBufferCb>,
    pub process: Option<FilterProcessCb>,
    pub drained: Option<FilterDrainedCb>,
    pub command: Option<FilterCommandCb>,
}

impl Default for PwFilterEvents {
    fn default() -> Self {
        Self {
            version: PW_VERSION_FILTER_EVENTS,
            destroy: None,
            state_changed: None,
            io_changed: None,
            param_changed: None,
            add_buffer: None,
            remove_buffer: None,
            process: None,
            drained: None,
            command: None,
        }
    }
}

pub type ProxyDestroyCb = unsafe extern "C" fn(*mut c_void);
pub type ProxyBoundCb = unsafe extern "C" fn(*mut c_void, u32);
pub type ProxyRemovedCb = unsafe extern "C" fn(*mut c_void);
pub type ProxyDoneCb = unsafe extern "C" fn(*mut c_void, c_int);
pub type ProxyErrorCb = unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char);
pub type ProxyBoundPropsCb = unsafe extern "C" fn(*mut c_void, u32, *const c_void);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PwProxyEvents {
    pub version: u32,
    pub destroy: Option<ProxyDestroyCb>,
    pub bound: Option<ProxyBoundCb>,
    pub removed: Option<ProxyRemovedCb>,
    pub done: Option<ProxyDoneCb>,
    pub error: Option<ProxyErrorCb>,
    pub bound_props: Option<ProxyBoundPropsCb>,
}

impl Default for PwProxyEvents {
    fn default() -> Self {
        Self {
            version: PW_VERSION_PROXY_EVENTS,
            destroy: None,
            bound: None,
            removed: None,
            done: None,
            error: None,
            bound_props: None,
        }
    }
}

type PwInitFn = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type ThreadLoopNewFn = unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
type ThreadLoopDestroyFn = unsafe extern "C" fn(*mut c_void);
type ThreadLoopGetLoopFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type ThreadLoopStartFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type ThreadLoopStopFn = unsafe extern "C" fn(*mut c_void);
type ThreadLoopLockFn = unsafe extern "C" fn(*mut c_void);
type ThreadLoopUnlockFn = unsafe extern "C" fn(*mut c_void);
type ThreadLoopTimedWaitFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type ThreadLoopSignalFn = unsafe extern "C" fn(*mut c_void, bool);

type ContextNewFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type ContextConnectFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type ContextDestroyFn = unsafe extern "C" fn(*mut c_void);
type CoreDisconnectFn = unsafe extern "C" fn(*mut c_void) -> c_int;

type PropertiesNewStringFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type PropertiesSetFn = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type PropertiesFreeFn = unsafe extern "C" fn(*mut c_void);

type FilterNewFn = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void;
type FilterNewSimpleFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *mut c_void,
    *const PwFilterEvents,
    *mut c_void,
) -> *mut c_void;
type FilterAddListenerFn =
    unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwFilterEvents, *mut c_void);
type FilterDestroyFn = unsafe extern "C" fn(*mut c_void);
type FilterAddPortFn = unsafe extern "C" fn(
    *mut c_void,
    c_int,
    c_int,
    usize,
    *mut c_void,
    *const *const c_void,
    u32,
) -> *mut c_void;
type FilterConnectFn = unsafe extern "C" fn(*mut c_void, c_int, *const *const c_void, u32) -> c_int;
type FilterGetNodeIdFn = unsafe extern "C" fn(*mut c_void) -> u32;
type FilterGetStateFn = unsafe extern "C" fn(*mut c_void, *mut *const c_char) -> c_int;
type FilterGetCoreFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FilterGetDspBufferFn = unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void;

type CoreCreateObjectFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    u32,
    *const c_void,
    usize,
) -> *mut c_void;

type ProxyDestroyFn = unsafe extern "C" fn(*mut c_void);
type ProxyAddListenerFn =
    unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwProxyEvents, *mut c_void);

pub struct PipeWireApi {
    _lib: ManuallyDrop<libloading::Library>,
    pub thread_loop_new: ThreadLoopNewFn,
    pub thread_loop_destroy: ThreadLoopDestroyFn,
    pub thread_loop_get_loop: ThreadLoopGetLoopFn,
    pub thread_loop_start: ThreadLoopStartFn,
    pub thread_loop_stop: ThreadLoopStopFn,
    pub thread_loop_lock: ThreadLoopLockFn,
    pub thread_loop_unlock: ThreadLoopUnlockFn,
    pub thread_loop_timed_wait: ThreadLoopTimedWaitFn,
    pub thread_loop_signal: ThreadLoopSignalFn,
    pub context_new: ContextNewFn,
    pub context_connect: ContextConnectFn,
    pub context_destroy: ContextDestroyFn,
    pub core_disconnect: CoreDisconnectFn,
    pub properties_new_string: PropertiesNewStringFn,
    pub properties_set: PropertiesSetFn,
    pub properties_free: PropertiesFreeFn,
    pub filter_new: FilterNewFn,
    pub filter_new_simple: FilterNewSimpleFn,
    pub filter_add_listener: FilterAddListenerFn,
    pub filter_destroy: FilterDestroyFn,
    pub filter_add_port: FilterAddPortFn,
    pub filter_connect: FilterConnectFn,
    pub filter_get_node_id: FilterGetNodeIdFn,
    #[allow(dead_code)]
    pub filter_get_state: FilterGetStateFn,
    pub filter_get_core: FilterGetCoreFn,
    pub filter_get_dsp_buffer: FilterGetDspBufferFn,
    pub core_create_object: CoreCreateObjectFn,
    pub proxy_destroy: ProxyDestroyFn,
    pub proxy_add_listener: ProxyAddListenerFn,
}

// SAFETY: loaded function pointers remain valid for the process lifetime.
unsafe impl Send for PipeWireApi {}
unsafe impl Sync for PipeWireApi {}

impl PipeWireApi {
    pub fn get() -> Result<&'static Self, String> {
        static API: OnceLock<Result<PipeWireApi, String>> = OnceLock::new();
        match API.get_or_init(Self::load) {
            Ok(api) => Ok(api),
            Err(err) => Err(err.clone()),
        }
    }

    fn load() -> Result<Self, String> {
        // SAFETY: loading system libpipewire client library; `pw_init` runs once.
        unsafe {
            let lib = libloading::Library::new("libpipewire-0.3.so.0")
                .map_err(|e| format!("libpipewire-0.3.so.0: {e}"))?;
            let load_sym = |name: &[u8]| {
                lib.get::<*const c_void>(name)
                    .map(|sym| *sym)
                    .map_err(|e| format!("libpipewire symbol: {e}"))
            };
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(load_sym($name)?)
                };
            }
            let init: PwInitFn = sym!(b"pw_init\0", PwInitFn);
            let api = Self {
                thread_loop_new: sym!(b"pw_thread_loop_new\0", ThreadLoopNewFn),
                thread_loop_destroy: sym!(b"pw_thread_loop_destroy\0", ThreadLoopDestroyFn),
                thread_loop_get_loop: sym!(b"pw_thread_loop_get_loop\0", ThreadLoopGetLoopFn),
                thread_loop_start: sym!(b"pw_thread_loop_start\0", ThreadLoopStartFn),
                thread_loop_stop: sym!(b"pw_thread_loop_stop\0", ThreadLoopStopFn),
                thread_loop_lock: sym!(b"pw_thread_loop_lock\0", ThreadLoopLockFn),
                thread_loop_unlock: sym!(b"pw_thread_loop_unlock\0", ThreadLoopUnlockFn),
                thread_loop_timed_wait: sym!(b"pw_thread_loop_timed_wait\0", ThreadLoopTimedWaitFn),
                thread_loop_signal: sym!(b"pw_thread_loop_signal\0", ThreadLoopSignalFn),
                context_new: sym!(b"pw_context_new\0", ContextNewFn),
                context_connect: sym!(b"pw_context_connect\0", ContextConnectFn),
                context_destroy: sym!(b"pw_context_destroy\0", ContextDestroyFn),
                core_disconnect: sym!(b"pw_core_disconnect\0", CoreDisconnectFn),
                properties_new_string: sym!(b"pw_properties_new_string\0", PropertiesNewStringFn),
                properties_set: sym!(b"pw_properties_set\0", PropertiesSetFn),
                properties_free: sym!(b"pw_properties_free\0", PropertiesFreeFn),
                filter_new: sym!(b"pw_filter_new\0", FilterNewFn),
                filter_new_simple: sym!(b"pw_filter_new_simple\0", FilterNewSimpleFn),
                filter_add_listener: sym!(b"pw_filter_add_listener\0", FilterAddListenerFn),
                filter_destroy: sym!(b"pw_filter_destroy\0", FilterDestroyFn),
                filter_add_port: sym!(b"pw_filter_add_port\0", FilterAddPortFn),
                filter_connect: sym!(b"pw_filter_connect\0", FilterConnectFn),
                filter_get_node_id: sym!(b"pw_filter_get_node_id\0", FilterGetNodeIdFn),
                filter_get_state: sym!(b"pw_filter_get_state\0", FilterGetStateFn),
                filter_get_core: sym!(b"pw_filter_get_core\0", FilterGetCoreFn),
                filter_get_dsp_buffer: sym!(b"pw_filter_get_dsp_buffer\0", FilterGetDspBufferFn),
                core_create_object: sym!(b"pw_core_create_object\0", CoreCreateObjectFn),
                proxy_destroy: sym!(b"pw_proxy_destroy\0", ProxyDestroyFn),
                proxy_add_listener: sym!(b"pw_proxy_add_listener\0", ProxyAddListenerFn),
                _lib: ManuallyDrop::new(lib),
            };
            init(std::ptr::null_mut(), std::ptr::null_mut());
            Ok(api)
        }
    }

    /// Allocates a `pw_properties` object without using variadic C FFI.
    pub fn make_props(&self, pairs: &[(&str, &str)]) -> Result<*mut c_void, String> {
        // SAFETY: empty NUL-terminated string creates an empty property dictionary.
        let props = unsafe { (self.properties_new_string)(c"".as_ptr()) };
        if props.is_null() {
            return Err("pw_properties_new_string failed".to_owned());
        }
        for &(key, value) in pairs {
            let Ok(k) = CString::new(key) else {
                unsafe { (self.properties_free)(props) };
                return Err(format!("invalid PipeWire property key: {key}"));
            };
            let Ok(v) = CString::new(value) else {
                unsafe { (self.properties_free)(props) };
                return Err(format!("invalid PipeWire property value for {key}"));
            };
            // SAFETY: valid owned `props` and NUL-terminated strings.
            unsafe { (self.properties_set)(props, k.as_ptr(), v.as_ptr()) };
        }
        Ok(props)
    }
}

struct ProxyCbState {
    api: &'static PipeWireApi,
    thread_loop: *mut c_void,
    label: &'static str,
    alive: Arc<AtomicBool>,
    bound_count: Arc<AtomicUsize>,
    global_id: AtomicU32,
    last_error: Arc<Mutex<Option<String>>>,
    on_wake: Option<fn()>,
    bound_once: AtomicBool,
}

unsafe extern "C" fn on_proxy_bound(data: *mut c_void, global_id: u32) {
    // SAFETY: `data` points to `ProxyCbState` owned by the proxy wrapper, freed
    // only after `pw_proxy_destroy` under the thread loop lock.
    let state = unsafe { &*data.cast::<ProxyCbState>() };
    state.global_id.store(global_id, Ordering::Release);
    if !state.bound_once.swap(true, Ordering::AcqRel) {
        state.bound_count.fetch_add(1, Ordering::AcqRel);
    }
    unsafe { (state.api.thread_loop_signal)(state.thread_loop, false) };
}

unsafe extern "C" fn on_proxy_removed(data: *mut c_void) {
    // SAFETY: see `on_proxy_bound`. Never calls `pw_proxy_destroy` here to avoid
    // double-free when the wrapper tears down.
    let state = unsafe { &*data.cast::<ProxyCbState>() };
    state.alive.store(false, Ordering::Release);
    if let Ok(mut err) = state.last_error.try_lock()
        && err.is_none()
    {
        *err = Some(format!("PipeWire {} removed", state.label));
    }
    unsafe { (state.api.thread_loop_signal)(state.thread_loop, false) };
    if let Some(wake) = state.on_wake {
        wake();
    }
}

unsafe extern "C" fn on_proxy_error(
    data: *mut c_void,
    _seq: c_int,
    res: c_int,
    message: *const c_char,
) {
    // SAFETY: see `on_proxy_bound`.
    let state = unsafe { &*data.cast::<ProxyCbState>() };
    state.alive.store(false, Ordering::Release);
    if let Ok(mut err) = state.last_error.try_lock() {
        let text = if message.is_null() {
            format!("PipeWire {} error {res}", state.label)
        } else {
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        *err = Some(text);
    }
    unsafe { (state.api.thread_loop_signal)(state.thread_loop, false) };
    if let Some(wake) = state.on_wake {
        wake();
    }
}

static PROXY_EVENTS: PwProxyEvents = PwProxyEvents {
    version: PW_VERSION_PROXY_EVENTS,
    destroy: None,
    bound: Some(on_proxy_bound),
    removed: Some(on_proxy_removed),
    done: None,
    error: Some(on_proxy_error),
    bound_props: None,
};

/// A non-lingering PipeWire proxy (`PwLink` or `PwNodeProxy`).
///
/// The owner must call `destroy` under the thread loop lock before dropping
/// this value so `pw_proxy_destroy` completes before `_hook` and `_state` drop.
struct OwnedProxy {
    proxy: *mut c_void,
    _hook: Box<SpaHook>,
    _state: Box<ProxyCbState>,
}

// SAFETY: only created and destroyed while holding the PipeWire thread loop lock.
unsafe impl Send for OwnedProxy {}

impl OwnedProxy {
    #[allow(clippy::too_many_arguments)]
    unsafe fn create(
        api: &'static PipeWireApi,
        thread_loop: *mut c_void,
        core: *mut c_void,
        factory: &CStr,
        iface: &CStr,
        version: u32,
        props_pairs: &[(&str, &str)],
        label: &'static str,
        alive: Arc<AtomicBool>,
        bound_count: Arc<AtomicUsize>,
        last_error: Arc<Mutex<Option<String>>>,
        on_wake: Option<fn()>,
    ) -> Result<Self, String> {
        let props = api.make_props(props_pairs)?;
        // SAFETY: `pw_core_create_object` borrows `&props->dict` (at offset 0).
        let proxy = unsafe {
            let p =
                (api.core_create_object)(core, factory.as_ptr(), iface.as_ptr(), version, props, 0);
            (api.properties_free)(props);
            p
        };
        if proxy.is_null() {
            return Err(format!("failed to create PipeWire {label}"));
        }
        let mut hook = Box::new(SpaHook::zeroed());
        let state = Box::new(ProxyCbState {
            api,
            thread_loop,
            label,
            alive,
            bound_count,
            global_id: AtomicU32::new(PW_ID_ANY),
            last_error,
            on_wake,
            bound_once: AtomicBool::new(false),
        });
        // SAFETY: `_hook` and `_state` remain pinned on the heap until after `destroy`.
        unsafe {
            (api.proxy_add_listener)(
                proxy,
                &mut *hook,
                &PROXY_EVENTS,
                (&raw const *state).cast_mut().cast(),
            );
        }
        Ok(Self {
            proxy,
            _hook: hook,
            _state: state,
        })
    }

    unsafe fn destroy(&mut self, api: &'static PipeWireApi) {
        if !self.proxy.is_null() {
            unsafe { (api.proxy_destroy)(self.proxy) };
            self.proxy = std::ptr::null_mut();
        }
    }
}

/// A non-lingering PipeWire link created via `link-factory`.
pub struct PwLink(OwnedProxy);

impl PwLink {
    /// Creates a link from `output_node:output_port` to `input_node:input_port`.
    ///
    /// # Safety
    /// Caller must hold `thread_loop`'s lock, and `core` must remain valid until
    /// [`PwLink::destroy`] is called.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn create(
        api: &'static PipeWireApi,
        thread_loop: *mut c_void,
        core: *mut c_void,
        output_node: &str,
        output_port: &str,
        input_node: &str,
        input_port: &str,
        alive: Arc<AtomicBool>,
        bound_count: Arc<AtomicUsize>,
        last_error: Arc<Mutex<Option<String>>>,
        on_wake: Option<fn()>,
    ) -> Result<Self, String> {
        let props = [
            ("link.output.node", output_node),
            ("link.output.port", output_port),
            ("link.input.node", input_node),
            ("link.input.port", input_port),
            ("object.linger", "false"),
        ];
        unsafe {
            OwnedProxy::create(
                api,
                thread_loop,
                core,
                c"link-factory",
                c"PipeWire:Interface:Link",
                PW_VERSION_LINK,
                &props,
                "link",
                alive,
                bound_count,
                last_error,
                on_wake,
            )
            .map(Self)
        }
    }

    /// Destroys the underlying proxy.
    ///
    /// # Safety
    /// Caller must hold the PipeWire thread loop lock.
    pub unsafe fn destroy(&mut self, api: &'static PipeWireApi) {
        unsafe { self.0.destroy(api) };
    }
}

/// A non-lingering PipeWire virtual node created via the `adapter` factory.
pub struct PwNodeProxy(OwnedProxy);

impl PwNodeProxy {
    /// Creates an adapter node (such as a virtual sink or virtual microphone)
    /// that disappears automatically when destroyed or when the app exits.
    ///
    /// # Safety
    /// Caller must hold `thread_loop`'s lock, and `core` must remain valid until
    /// [`PwNodeProxy::destroy`] is called.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn create_adapter(
        api: &'static PipeWireApi,
        thread_loop: *mut c_void,
        core: *mut c_void,
        props_pairs: &[(&str, &str)],
        alive: Arc<AtomicBool>,
        bound_count: Arc<AtomicUsize>,
        last_error: Arc<Mutex<Option<String>>>,
    ) -> Result<Self, String> {
        let mut props = Vec::with_capacity(props_pairs.len() + 1);
        props.extend_from_slice(props_pairs);
        if !props.iter().any(|&(k, _)| k == "object.linger") {
            props.push(("object.linger", "false"));
        }
        unsafe {
            OwnedProxy::create(
                api,
                thread_loop,
                core,
                c"adapter",
                c"PipeWire:Interface:Node",
                PW_VERSION_NODE,
                &props,
                "virtual node",
                alive,
                bound_count,
                last_error,
                None,
            )
            .map(Self)
        }
    }

    #[allow(dead_code)]
    pub fn node_id(&self) -> u32 {
        self.0._state.global_id.load(Ordering::Acquire)
    }

    /// Destroys the underlying proxy.
    ///
    /// # Safety
    /// Caller must hold the PipeWire thread loop lock.
    pub unsafe fn destroy(&mut self, api: &'static PipeWireApi) {
        unsafe { self.0.destroy(api) };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PwPort {
    pub object_id: u32,
    pub port_id: u32,
    pub name: String,
    pub channel: String,
}

impl PwPort {
    /// Object id (or port name fallback) to hand to `link-factory`.
    pub fn link_target(&self) -> String {
        if self.object_id != 0 && self.object_id != PW_ID_ANY {
            self.object_id.to_string()
        } else {
            self.name.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PwNode {
    pub node_id: u32,
    pub node_name: String,
    pub description: String,
    pub media_class: String,
    pub vendor_id: String,
    pub product_id: String,
    pub product_name: String,
    pub card_name: String,
    pub serial: String,
    pub rate: Option<u32>,
    pub inputs: Vec<PwPort>,
    pub outputs: Vec<PwPort>,
    pub monitors: Vec<PwPort>,
}

#[derive(Debug, Clone, Copy)]
pub enum PortKind {
    Source,
    Sink,
}

fn channel_rank(channel: &str, name: &str) -> u8 {
    let ch = channel.to_ascii_uppercase();
    match ch.as_str() {
        "MONO" | "FL" | "AUX0" => return 0,
        "FR" | "AUX1" => return 1,
        "FC" | "AUX2" => return 2,
        "LFE" | "AUX3" => return 3,
        _ => {}
    }
    let upper = name.to_ascii_uppercase();
    if upper.ends_with("_MONO") || upper.ends_with("_FL") || upper.ends_with("_0") {
        0
    } else if upper.ends_with("_FR") || upper.ends_with("_1") {
        1
    } else if upper.ends_with("_FC") || upper.ends_with("_2") {
        2
    } else {
        10
    }
}

fn sort_ports(ports: &mut [PwPort]) {
    ports.sort_by_key(|p| (channel_rank(&p.channel, &p.name), p.port_id, p.object_id));
}

fn prop_str(props: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    match props.get(key) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn prop_u32(props: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<u32> {
    match props.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_u64().and_then(|v| u32::try_from(v).ok()),
        Some(serde_json::Value::String(s)) => s.parse::<u32>().ok(),
        _ => None,
    }
}

fn prop_bool(props: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    match props.get(key) {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true") || s == "1",
        _ => false,
    }
}

fn inherited_prop(
    node_props: &serde_json::Map<String, serde_json::Value>,
    device_props: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> String {
    let direct = prop_str(node_props, key);
    if !direct.is_empty() {
        return direct;
    }
    device_props.map(|dp| prop_str(dp, key)).unwrap_or_default()
}

fn extract_param_rate(params: &serde_json::Map<String, serde_json::Value>) -> Option<u32> {
    for key in ["Format", "EnumFormat"] {
        let Some(serde_json::Value::Array(items)) = params.get(key) else {
            continue;
        };
        for item in items {
            let Some(rate_val) = item.get("rate") else {
                continue;
            };
            if let Some(rate) = rate_val
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&r| r > 0)
            {
                return Some(rate);
            }
            if let Some(rate) = rate_val
                .get("default")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&r| r > 0)
            {
                return Some(rate);
            }
        }
    }
    None
}

pub fn parse_pw_dump_json(json: &str) -> Result<HashMap<String, PwNode>, String> {
    let objects: Vec<serde_json::Value> =
        serde_json::from_str(json).map_err(|e| format!("pw-dump json: {e}"))?;
    let empty = serde_json::Map::new();
    let mut devices: HashMap<u32, &serde_json::Map<String, serde_json::Value>> = HashMap::new();
    for obj in &objects {
        if obj.get("type").and_then(serde_json::Value::as_str) != Some("PipeWire:Interface:Device")
        {
            continue;
        }
        let Some(id) = obj
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            continue;
        };
        if let Some(props) = obj
            .get("info")
            .and_then(|i| i.get("props"))
            .and_then(serde_json::Value::as_object)
        {
            devices.insert(id, props);
        }
    }

    let mut by_id: HashMap<u32, PwNode> = HashMap::new();
    for obj in &objects {
        if obj.get("type").and_then(serde_json::Value::as_str) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(id) = obj
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            continue;
        };
        let Some(info) = obj.get("info").and_then(serde_json::Value::as_object) else {
            continue;
        };
        let props = info
            .get("props")
            .and_then(serde_json::Value::as_object)
            .unwrap_or(&empty);
        let params = info
            .get("params")
            .and_then(serde_json::Value::as_object)
            .unwrap_or(&empty);
        let node_name = prop_str(props, "node.name");
        if node_name.is_empty() {
            continue;
        }
        let device_props =
            prop_u32(props, "device.id").and_then(|dev_id| devices.get(&dev_id).copied());
        let description = {
            let desc = prop_str(props, "node.description");
            if !desc.is_empty() {
                desc
            } else {
                let nick = prop_str(props, "node.nick");
                if !nick.is_empty() {
                    nick
                } else {
                    node_name.clone()
                }
            }
        };
        let rate = prop_u32(props, "audio.rate")
            .filter(|&r| r > 0)
            .or_else(|| extract_param_rate(params));
        by_id.insert(
            id,
            PwNode {
                node_id: id,
                node_name,
                description,
                media_class: prop_str(props, "media.class"),
                vendor_id: inherited_prop(props, device_props, "device.vendor.id"),
                product_id: inherited_prop(props, device_props, "device.product.id"),
                product_name: inherited_prop(props, device_props, "device.product.name"),
                card_name: inherited_prop(props, device_props, "alsa.card_name"),
                serial: inherited_prop(props, device_props, "device.serial"),
                rate,
                inputs: Vec::new(),
                outputs: Vec::new(),
                monitors: Vec::new(),
            },
        );
    }

    for obj in &objects {
        if obj.get("type").and_then(serde_json::Value::as_str) != Some("PipeWire:Interface:Port") {
            continue;
        }
        let Some(object_id) = obj
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            continue;
        };
        let Some(props) = obj
            .get("info")
            .and_then(|i| i.get("props"))
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        if prop_bool(props, "port.control")
            || prop_str(props, "format.dsp")
                .to_ascii_lowercase()
                .contains("midi")
        {
            continue;
        }
        let Some(node_id) = prop_u32(props, "node.id") else {
            continue;
        };
        let Some(node) = by_id.get_mut(&node_id) else {
            continue;
        };
        let port = PwPort {
            object_id,
            port_id: prop_u32(props, "port.id").unwrap_or(u32::MAX),
            name: prop_str(props, "port.name"),
            channel: prop_str(props, "audio.channel"),
        };
        let direction = prop_str(props, "port.direction");
        let monitor = prop_bool(props, "port.monitor");
        if direction == "in" {
            node.inputs.push(port);
        } else if direction == "out" {
            if monitor {
                node.monitors.push(port);
            } else {
                node.outputs.push(port);
            }
        }
    }

    let mut by_name: HashMap<String, PwNode> = HashMap::with_capacity(by_id.len());
    for (_, mut node) in by_id {
        sort_ports(&mut node.inputs);
        sort_ports(&mut node.outputs);
        sort_ports(&mut node.monitors);
        let new_rank = (
            node.media_class.starts_with("Audio/"),
            node.inputs.len() + node.outputs.len() + node.monitors.len(),
        );
        let replace = by_name.get(&node.node_name).is_none_or(|old| {
            let old_rank = (
                old.media_class.starts_with("Audio/"),
                old.inputs.len() + old.outputs.len() + old.monitors.len(),
            );
            new_rank > old_rank
        });
        if replace {
            by_name.insert(node.node_name.clone(), node);
        }
    }
    Ok(by_name)
}

pub fn query_graph() -> Result<HashMap<String, PwNode>, String> {
    let output = Command::new("pw-dump")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("pw-dump: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("pw-dump exited with {}", output.status)
        } else {
            stderr
        });
    }
    let json = String::from_utf8_lossy(&output.stdout);
    parse_pw_dump_json(&json)
}

fn matches_usb_id(raw: &str, expected: u16) -> bool {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u16::from_str_radix(hex, 16).ok() == Some(expected);
    }
    trimmed.parse::<u16>().ok() == Some(expected)
        || u16::from_str_radix(trimmed, 16).ok() == Some(expected)
}

fn contains_serial(haystack: &str, serial: &str) -> bool {
    let norm = |s: &str| s.to_ascii_lowercase().replace('-', "_");
    norm(haystack).contains(&norm(serial))
}

pub fn is_minifuse_node(node: &PwNode, serial: &str) -> bool {
    let id_match =
        matches_usb_id(&node.vendor_id, 0x1c75) && matches_usb_id(&node.product_id, 0xaf80);
    let name_match = node.node_name.to_ascii_lowercase().contains("minifuse")
        || node.description.to_ascii_lowercase().contains("minifuse")
        || node.product_name.to_ascii_lowercase().contains("minifuse")
        || node.card_name.to_ascii_lowercase().contains("minifuse");
    if !id_match && !name_match {
        return false;
    }
    serial.is_empty()
        || contains_serial(&node.node_name, serial)
        || contains_serial(&node.serial, serial)
        || !node.node_name.contains("usb-")
}

/// Returns `(node_name, description)` for all PipeWire playback sinks, sorted by name.
pub fn list_audio_sinks(graph: &HashMap<String, PwNode>) -> Vec<(String, String)> {
    let mut sinks: Vec<(String, String)> = graph
        .values()
        .filter(|node| matches!(node.media_class.as_str(), "Audio/Sink" | "Audio/Duplex"))
        .map(|node| (node.node_name.clone(), node.description.clone()))
        .collect();
    sinks.sort_by_key(|(_, desc)| desc.to_lowercase());
    sinks
}

fn find_minifuse_source_matching<'a>(
    graph: &'a HashMap<String, PwNode>,
    serial: &str,
) -> Option<&'a PwNode> {
    graph
        .values()
        .filter(|node| {
            matches!(node.media_class.as_str(), "Audio/Source" | "Audio/Duplex")
                && !node.node_name.starts_with("vibefuse_")
                && is_minifuse_node(node, serial)
        })
        .max_by_key(|node| {
            let low = node.node_name.to_ascii_lowercase();
            let desc = node.description.to_ascii_lowercase();
            let has_ports = !node.outputs.is_empty() || !node.monitors.is_empty();
            (
                has_ports,
                low.contains("__mic__") || desc.contains("mic/line/inst"),
                !low.contains("line2") && !desc.contains("loopback"),
            )
        })
}

pub fn find_minifuse_source<'a>(
    graph: &'a HashMap<String, PwNode>,
    serial: &str,
) -> Option<&'a PwNode> {
    find_minifuse_source_matching(graph, serial).or_else(|| {
        if serial.is_empty() {
            None
        } else {
            find_minifuse_source_matching(graph, "")
        }
    })
}

fn find_minifuse_sink_matching<'a>(
    graph: &'a HashMap<String, PwNode>,
    serial: &str,
) -> Option<&'a PwNode> {
    graph
        .values()
        .filter(|node| {
            matches!(node.media_class.as_str(), "Audio/Sink" | "Audio/Duplex")
                && !node.node_name.starts_with("vibefuse_")
                && is_minifuse_node(node, serial)
        })
        .max_by_key(|node| {
            let low = node.node_name.to_ascii_lowercase();
            let desc = node.description.to_ascii_lowercase();
            let has_ports = !node.inputs.is_empty();
            (
                has_ports,
                low.contains("line1") || desc.contains("direct"),
                !low.contains("line2") && !desc.contains("loopback"),
            )
        })
}

pub fn find_minifuse_sink<'a>(
    graph: &'a HashMap<String, PwNode>,
    serial: &str,
) -> Option<&'a PwNode> {
    find_minifuse_sink_matching(graph, serial).or_else(|| {
        if serial.is_empty() {
            None
        } else {
            find_minifuse_sink_matching(graph, "")
        }
    })
}

pub fn minifuse_sink_rate() -> Option<u32> {
    let graph = query_graph().ok()?;
    find_minifuse_sink(&graph, "").and_then(|node| node.rate)
}

pub fn resolve_source_ports<'a>(
    graph: &'a HashMap<String, PwNode>,
    source_name: &str,
) -> Option<(u32, &'a [PwPort])> {
    if let Some(base) = source_name.strip_suffix(".monitor") {
        let node = graph.get(base)?;
        Some((node.node_id, &node.monitors))
    } else {
        let node = graph.get(source_name)?;
        if !node.outputs.is_empty() {
            Some((node.node_id, &node.outputs))
        } else if node.media_class.starts_with("Audio/Source") && !node.monitors.is_empty() {
            // `support.null-audio-sink` virtual sources mark `capture_*` as monitor ports.
            Some((node.node_id, &node.monitors))
        } else {
            Some((node.node_id, &node.outputs))
        }
    }
}

pub fn resolve_sink_ports<'a>(
    graph: &'a HashMap<String, PwNode>,
    sink_name: &str,
) -> Option<(u32, &'a [PwPort])> {
    let node = graph.get(sink_name)?;
    Some((node.node_id, &node.inputs))
}

/// Polls `pw-dump` until every required endpoint exists with at least the
/// requested number of ports, handling newly created nodes whose ports
/// appear asynchronously.
pub fn wait_for_nodes(
    requirements: &[(&str, PortKind, usize)],
    timeout: Duration,
) -> Result<HashMap<String, PwNode>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let graph = query_graph()?;
        let missing = requirements.iter().find_map(|&(name, kind, min_ports)| {
            let ports = match kind {
                PortKind::Source => resolve_source_ports(&graph, name).map(|(_, p)| p),
                PortKind::Sink => resolve_sink_ports(&graph, name).map(|(_, p)| p),
            };
            match ports {
                Some(p) if p.len() >= min_ports => None,
                Some(p) => Some(format!("{name} has {} ports, need {min_ports}", p.len())),
                None => Some(format!("{name} not found in PipeWire graph")),
            }
        });
        if let Some(reason) = missing {
            if Instant::now() >= deadline {
                return Err(reason);
            }
            thread::sleep(Duration::from_millis(25));
            continue;
        }
        return Ok(graph);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn pipewire_abi_layouts_match_headers() {
        assert_eq!(size_of::<SpaFraction>(), 8);
        assert_eq!(size_of::<SpaIoClock>(), 160);
        assert_eq!(offset_of!(SpaIoClock, rate), 80);
        assert_eq!(offset_of!(SpaIoClock, position), 88);
        assert_eq!(offset_of!(SpaIoClock, duration), 96);
        assert_eq!(offset_of!(SpaIoClock, target_rate), 128);
        assert_eq!(offset_of!(SpaIoClock, target_duration), 136);
        assert_eq!(offset_of!(SpaIoPosition, clock), 0);
        assert_eq!(size_of::<SpaHook>(), 6 * size_of::<usize>());
        assert_eq!(
            size_of::<PwFilterEvents>(),
            size_of::<usize>() + 9 * size_of::<usize>()
        );
        assert_eq!(
            size_of::<PwProxyEvents>(),
            size_of::<usize>() + 6 * size_of::<usize>()
        );
    }

    #[test]
    fn parses_pw_dump_inherits_device_props_and_selects_minifuse() {
        let json = r#"[
            {
                "id": 5,
                "type": "PipeWire:Interface:Device",
                "info": {
                    "props": {
                        "device.vendor.id": "0x1c75",
                        "device.product.id": "0xaf80",
                        "device.product.name": "MiniFuse 1",
                        "device.serial": "8831400564280731",
                        "alsa.card_name": "MiniFuse 1"
                    }
                }
            },
            {
                "id": 10,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "device.id": 5,
                        "node.name": "alsa_input.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line2__source",
                        "node.description": "MiniFuse 1 Loopback L/R",
                        "media.class": "Audio/Source",
                        "audio.rate": 48000
                    }
                }
            },
            {
                "id": 11,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "device.id": 5,
                        "node.name": "alsa_input.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Mic__source",
                        "node.description": "MiniFuse 1 Mic/Line/Inst 1 (L)",
                        "media.class": "Audio/Source"
                    },
                    "params": {
                        "EnumFormat": [ { "rate": { "default": 48000 } } ]
                    }
                }
            },
            {
                "id": 12,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 11, "port.id": 0, "port.direction": "out", "port.name": "capture_MONO", "audio.channel": "MONO" } }
            },
            {
                "id": 20,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "device.id": 5,
                        "node.name": "alsa_output.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line1__sink",
                        "node.description": "MiniFuse 1 Direct",
                        "media.class": "Audio/Sink"
                    },
                    "params": {
                        "Format": [ { "rate": 96000 } ]
                    }
                }
            },
            {
                "id": 21,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "device.id": 5,
                        "node.name": "alsa_output.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line2__sink",
                        "node.description": "MiniFuse 1 Loopback",
                        "media.class": "Audio/Sink"
                    }
                }
            },
            {
                "id": 22,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 20, "port.id": 1, "port.direction": "in", "port.name": "playback_FR", "audio.channel": "FR" } }
            },
            {
                "id": 23,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 20, "port.id": 0, "port.direction": "in", "port.name": "playback_FL", "audio.channel": "FL" } }
            },
            {
                "id": 24,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 20, "port.id": 1, "port.direction": "out", "port.monitor": true, "port.name": "monitor_FR", "audio.channel": "FR" } }
            },
            {
                "id": 25,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 20, "port.id": 0, "port.direction": "out", "port.monitor": true, "port.name": "monitor_FL", "audio.channel": "FL" } }
            },
            {
                "id": 30,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "node.name": "vibefuse_mix34",
                        "node.description": "VibeFuse Mix 3/4",
                        "media.class": "Audio/Source/Virtual"
                    }
                }
            },
            {
                "id": 31,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 30, "port.id": 0, "port.direction": "out", "port.monitor": true, "port.name": "capture_FL", "audio.channel": "FL" } }
            },
            {
                "id": 32,
                "type": "PipeWire:Interface:Port",
                "info": { "props": { "node.id": 30, "port.id": 1, "port.direction": "out", "port.monitor": true, "port.name": "capture_FR", "audio.channel": "FR" } }
            }
        ]"#;
        let graph = parse_pw_dump_json(json).unwrap();

        let mic = find_minifuse_source(&graph, "8831400564280731").unwrap();
        assert_eq!(mic.node_id, 11);
        assert_eq!(mic.rate, Some(48_000));
        assert_eq!(mic.vendor_id, "0x1c75");
        assert_eq!(mic.product_id, "0xaf80");

        let sink = find_minifuse_sink(&graph, "8831400564280731").unwrap();
        assert_eq!(sink.node_id, 20);
        assert_eq!(sink.rate, Some(96_000));
        assert_eq!(sink.inputs[0].name, "playback_FL");
        assert_eq!(sink.inputs[1].name, "playback_FR");

        let sinks = list_audio_sinks(&graph);
        assert_eq!(
            sinks,
            vec![
                (
                    "alsa_output.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line1__sink"
                        .to_owned(),
                    "MiniFuse 1 Direct".to_owned(),
                ),
                (
                    "alsa_output.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line2__sink"
                        .to_owned(),
                    "MiniFuse 1 Loopback".to_owned(),
                ),
            ]
        );

        let (mon_id, mon_ports) = resolve_source_ports(
            &graph,
            "alsa_output.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line1__sink.monitor",
        )
        .unwrap();
        assert_eq!(mon_id, 20);
        assert_eq!(mon_ports[0].name, "monitor_FL");
        assert_eq!(mon_ports[1].name, "monitor_FR");

        let (virt_id, virt_ports) = resolve_source_ports(&graph, "vibefuse_mix34").unwrap();
        assert_eq!(virt_id, 30);
        assert_eq!(virt_ports[0].name, "capture_FL");
        assert_eq!(virt_ports[1].name, "capture_FR");

        assert!(
            resolve_source_ports(
                &graph,
                "alsa_output.usb-ARTURIA_MiniFuse_1_8831400564280731-00.HiFi__Line1__sink",
            )
            .unwrap()
            .1
            .is_empty()
        );
    }

    #[test]
    fn parses_pw_dump_with_null_fields_decimal_ids_serial_fallback_and_non_audio_ports() {
        let json = r#"[
            { "id": 1, "type": "PipeWire:Interface:Module", "info": null },
            { "id": 2, "type": "PipeWire:Interface:Node", "info": { "props": null, "params": null } },
            { "id": 3, "type": "PipeWire:Interface:Port", "info": { "props": null } },
            {
                "id": 5,
                "type": "PipeWire:Interface:Device",
                "info": {
                    "props": {
                        "device.vendor.id": 7285,
                        "device.product.id": 44928
                    },
                    "params": null
                }
            },
            {
                "id": 10,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "device.id": 5,
                        "node.name": "alsa_output.usb-Arturia_MiniFuse_1-00.analog-stereo",
                        "node.description": "MiniFuse 1 Analog Stereo",
                        "media.class": "Audio/Sink"
                    },
                    "params": null
                }
            },
            {
                "id": 11,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "props": {
                        "node.id": 10,
                        "port.id": 0,
                        "port.direction": "in",
                        "port.name": "control",
                        "port.control": true
                    }
                }
            },
            {
                "id": 12,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "props": {
                        "node.id": 10,
                        "port.id": 1,
                        "port.direction": "in",
                        "port.name": "midi_in",
                        "format.dsp": "8 bit raw midi"
                    }
                }
            },
            {
                "id": 13,
                "type": "PipeWire:Interface:Port",
                "info": {
                    "props": {
                        "node.id": 10,
                        "port.id": 2,
                        "port.direction": "in",
                        "port.name": "playback_FL",
                        "audio.channel": "FL"
                    }
                }
            }
        ]"#;
        let graph = parse_pw_dump_json(json).unwrap();
        let sink = find_minifuse_sink(&graph, "8831400564280731").unwrap();
        assert_eq!(sink.node_id, 10);
        assert_eq!(sink.inputs.len(), 1);
        assert_eq!(sink.inputs[0].name, "playback_FL");
        assert_eq!(sink.inputs[0].link_target(), "13");
    }
}
