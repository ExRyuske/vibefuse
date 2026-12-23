//! LV2 effects. Lilv reads the standard Turtle bundle metadata and loads the
//! plug-in library. The system library is opened only when LV2 scanning is
//! requested, so machines without Lilv can still use the other formats.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use super::graph::{
    AudioBuffers, AudioProcessor, Loaded, ParamBridge, ParamChange, ParamFormatter, ParamInfo,
    PluginFormat,
};
use super::{Descriptor, Format, Result};
use crate::tr;

const INPUT_PORT: &str = "http://lv2plug.in/ns/lv2core#InputPort";
const OUTPUT_PORT: &str = "http://lv2plug.in/ns/lv2core#OutputPort";
const AUDIO_PORT: &str = "http://lv2plug.in/ns/lv2core#AudioPort";
const CONTROL_PORT: &str = "http://lv2plug.in/ns/lv2core#ControlPort";
const CONNECTION_OPTIONAL: &str = "http://lv2plug.in/ns/lv2core#connectionOptional";
const INTEGER: &str = "http://lv2plug.in/ns/lv2core#integer";
const TOGGLED: &str = "http://lv2plug.in/ns/lv2core#toggled";
const URID_MAP: &str = "http://lv2plug.in/ns/ext/urid#map";
const URID_UNMAP: &str = "http://lv2plug.in/ns/ext/urid#unmap";
const BOUNDED_BLOCK_LENGTH: &str = "http://lv2plug.in/ns/ext/buf-size#boundedBlockLength";
const IS_LIVE: &str = "http://lv2plug.in/ns/lv2core#isLive";

const URI_MAP_C: &CStr = c"http://lv2plug.in/ns/ext/urid#map";
const URI_UNMAP_C: &CStr = c"http://lv2plug.in/ns/ext/urid#unmap";
const URI_BOUNDED_C: &CStr = c"http://lv2plug.in/ns/ext/buf-size#boundedBlockLength";
const URI_LIVE_C: &CStr = c"http://lv2plug.in/ns/lv2core#isLive";

type WorldPtr = *mut c_void;
type PluginPtr = *const c_void;
type PortPtr = *const c_void;
type NodePtr = *mut c_void;
type NodesPtr = *mut c_void;
type PluginsPtr = *const c_void;
type IterPtr = *mut c_void;

type WorldNewFn = unsafe extern "C" fn() -> WorldPtr;
type WorldFreeFn = unsafe extern "C" fn(WorldPtr);
type NewUriFn = unsafe extern "C" fn(WorldPtr, *const c_char) -> NodePtr;
type NewFileUriFn = unsafe extern "C" fn(WorldPtr, *const c_char, *const c_char) -> NodePtr;
type NodeFreeFn = unsafe extern "C" fn(NodePtr);
type NodeAsUriFn = unsafe extern "C" fn(*const c_void) -> *const c_char;
type NodeAsStringFn = unsafe extern "C" fn(*const c_void) -> *const c_char;
type NodeIsFloatFn = unsafe extern "C" fn(*const c_void) -> bool;
type NodeAsFloatFn = unsafe extern "C" fn(*const c_void) -> f32;
type NodeIsIntFn = unsafe extern "C" fn(*const c_void) -> bool;
type NodeAsIntFn = unsafe extern "C" fn(*const c_void) -> i32;
type WorldLoadBundleFn = unsafe extern "C" fn(WorldPtr, *const c_void);
type WorldLoadFn = unsafe extern "C" fn(WorldPtr);
type WorldPluginsFn = unsafe extern "C" fn(WorldPtr) -> PluginsPtr;
type PluginsBeginFn = unsafe extern "C" fn(PluginsPtr) -> IterPtr;
type PluginsGetFn = unsafe extern "C" fn(PluginsPtr, IterPtr) -> PluginPtr;
type PluginsNextFn = unsafe extern "C" fn(PluginsPtr, IterPtr) -> IterPtr;
type PluginsIsEndFn = unsafe extern "C" fn(PluginsPtr, IterPtr) -> bool;
type PluginVerifyFn = unsafe extern "C" fn(PluginPtr) -> bool;
type PluginNodeFn = unsafe extern "C" fn(PluginPtr) -> NodePtr;
type PluginRequiredFeaturesFn = unsafe extern "C" fn(PluginPtr) -> NodesPtr;
type PluginPortCountFn = unsafe extern "C" fn(PluginPtr) -> u32;
type PluginPortFn = unsafe extern "C" fn(PluginPtr, u32) -> PortPtr;
type PortIsAFn = unsafe extern "C" fn(PluginPtr, PortPtr, *const c_void) -> bool;
type PortPropertyFn = unsafe extern "C" fn(PluginPtr, PortPtr, *const c_void) -> bool;
type PortGetRangeFn =
    unsafe extern "C" fn(PluginPtr, PortPtr, *mut NodePtr, *mut NodePtr, *mut NodePtr);
type NodesBeginFn = unsafe extern "C" fn(*const c_void) -> IterPtr;
type NodesGetFn = unsafe extern "C" fn(*const c_void, IterPtr) -> *const c_void;
type NodesNextFn = unsafe extern "C" fn(*const c_void, IterPtr) -> IterPtr;
type NodesIsEndFn = unsafe extern "C" fn(*const c_void, IterPtr) -> bool;
type NodesFreeFn = unsafe extern "C" fn(NodesPtr);
type PluginInstantiateFn =
    unsafe extern "C" fn(PluginPtr, f64, *const *const LV2Feature) -> *mut LilvInstance;
type InstanceFreeFn = unsafe extern "C" fn(*mut LilvInstance);

struct LilvApi {
    _library: ManuallyDrop<libloading::Library>,
    world_new: WorldNewFn,
    world_free: WorldFreeFn,
    new_uri: NewUriFn,
    new_file_uri: NewFileUriFn,
    node_free: NodeFreeFn,
    node_as_uri: NodeAsUriFn,
    node_as_string: NodeAsStringFn,
    node_is_float: NodeIsFloatFn,
    node_as_float: NodeAsFloatFn,
    node_is_int: NodeIsIntFn,
    node_as_int: NodeAsIntFn,
    world_load_bundle: WorldLoadBundleFn,
    world_load_specifications: WorldLoadFn,
    world_load_plugin_classes: WorldLoadFn,
    world_get_all_plugins: WorldPluginsFn,
    plugins_begin: PluginsBeginFn,
    plugins_get: PluginsGetFn,
    plugins_next: PluginsNextFn,
    plugins_is_end: PluginsIsEndFn,
    plugin_verify: PluginVerifyFn,
    plugin_get_uri: PluginNodeFn,
    plugin_get_name: PluginNodeFn,
    plugin_get_author_name: PluginNodeFn,
    plugin_get_required_features: PluginRequiredFeaturesFn,
    plugin_get_num_ports: PluginPortCountFn,
    plugin_get_port_by_index: PluginPortFn,
    port_is_a: PortIsAFn,
    port_has_property: PortPropertyFn,
    port_get_name: unsafe extern "C" fn(PluginPtr, PortPtr) -> NodePtr,
    port_get_range: PortGetRangeFn,
    nodes_begin: NodesBeginFn,
    nodes_get: NodesGetFn,
    nodes_next: NodesNextFn,
    nodes_is_end: NodesIsEndFn,
    nodes_free: NodesFreeFn,
    plugin_instantiate: PluginInstantiateFn,
    instance_free: InstanceFreeFn,
}

// SAFETY: the dynamic library is held for process lifetime and Lilv's API
// function pointers are immutable after loading.
unsafe impl Send for LilvApi {}
// SAFETY: calls use independent worlds, except for instances which are
// confined to their owning processor.
unsafe impl Sync for LilvApi {}

impl LilvApi {
    fn get() -> Result<&'static Self> {
        static API: OnceLock<std::result::Result<LilvApi, String>> = OnceLock::new();
        API.get_or_init(Self::load).as_ref().map_err(Clone::clone)
    }

    fn load() -> std::result::Result<Self, String> {
        // SAFETY: symbols are loaded from Lilv's stable C ABI.
        unsafe {
            let library = libloading::Library::new("liblilv-0.so.0")
                .map_err(|error| format!("LV2 support needs liblilv-0.so.0: {error}"))?;
            macro_rules! symbol {
                ($name:literal, $kind:ty) => {
                    *library
                        .get::<$kind>(concat!($name, "\0").as_bytes())
                        .map_err(|error| format!("Lilv symbol {}: {error}", $name))?
                };
            }
            Ok(Self {
                world_new: symbol!("lilv_world_new", WorldNewFn),
                world_free: symbol!("lilv_world_free", WorldFreeFn),
                new_uri: symbol!("lilv_new_uri", NewUriFn),
                new_file_uri: symbol!("lilv_new_file_uri", NewFileUriFn),
                node_free: symbol!("lilv_node_free", NodeFreeFn),
                node_as_uri: symbol!("lilv_node_as_uri", NodeAsUriFn),
                node_as_string: symbol!("lilv_node_as_string", NodeAsStringFn),
                node_is_float: symbol!("lilv_node_is_float", NodeIsFloatFn),
                node_as_float: symbol!("lilv_node_as_float", NodeAsFloatFn),
                node_is_int: symbol!("lilv_node_is_int", NodeIsIntFn),
                node_as_int: symbol!("lilv_node_as_int", NodeAsIntFn),
                world_load_bundle: symbol!("lilv_world_load_bundle", WorldLoadBundleFn),
                world_load_specifications: symbol!("lilv_world_load_specifications", WorldLoadFn),
                world_load_plugin_classes: symbol!("lilv_world_load_plugin_classes", WorldLoadFn),
                world_get_all_plugins: symbol!("lilv_world_get_all_plugins", WorldPluginsFn),
                plugins_begin: symbol!("lilv_plugins_begin", PluginsBeginFn),
                plugins_get: symbol!("lilv_plugins_get", PluginsGetFn),
                plugins_next: symbol!("lilv_plugins_next", PluginsNextFn),
                plugins_is_end: symbol!("lilv_plugins_is_end", PluginsIsEndFn),
                plugin_verify: symbol!("lilv_plugin_verify", PluginVerifyFn),
                plugin_get_uri: symbol!("lilv_plugin_get_uri", PluginNodeFn),
                plugin_get_name: symbol!("lilv_plugin_get_name", PluginNodeFn),
                plugin_get_author_name: symbol!("lilv_plugin_get_author_name", PluginNodeFn),
                plugin_get_required_features: symbol!(
                    "lilv_plugin_get_required_features",
                    PluginRequiredFeaturesFn
                ),
                plugin_get_num_ports: symbol!("lilv_plugin_get_num_ports", PluginPortCountFn),
                plugin_get_port_by_index: symbol!("lilv_plugin_get_port_by_index", PluginPortFn),
                port_is_a: symbol!("lilv_port_is_a", PortIsAFn),
                port_has_property: symbol!("lilv_port_has_property", PortPropertyFn),
                port_get_name: symbol!(
                    "lilv_port_get_name",
                    unsafe extern "C" fn(PluginPtr, PortPtr) -> NodePtr
                ),
                port_get_range: symbol!("lilv_port_get_range", PortGetRangeFn),
                nodes_begin: symbol!("lilv_nodes_begin", NodesBeginFn),
                nodes_get: symbol!("lilv_nodes_get", NodesGetFn),
                nodes_next: symbol!("lilv_nodes_next", NodesNextFn),
                nodes_is_end: symbol!("lilv_nodes_is_end", NodesIsEndFn),
                nodes_free: symbol!("lilv_nodes_free", NodesFreeFn),
                plugin_instantiate: symbol!("lilv_plugin_instantiate", PluginInstantiateFn),
                instance_free: symbol!("lilv_instance_free", InstanceFreeFn),
                _library: ManuallyDrop::new(library),
            })
        }
    }
}

struct LilvWorld {
    api: &'static LilvApi,
    ptr: WorldPtr,
}

// SAFETY: the world and everything it owns move with the LV2 processor and
// are accessed by one thread at a time.
unsafe impl Send for LilvWorld {}

impl LilvWorld {
    fn new(api: &'static LilvApi) -> Result<Self> {
        // SAFETY: Lilv returns a new world or null.
        let ptr = unsafe { (api.world_new)() };
        if ptr.is_null() {
            Err("Lilv could not create a world".into())
        } else {
            Ok(Self { api, ptr })
        }
    }

    fn uri(&self, value: &str) -> Option<NodeGuard> {
        let value = CString::new(value).ok()?;
        // SAFETY: the world and URI are live for the call.
        let ptr = unsafe { (self.api.new_uri)(self.ptr, value.as_ptr()) };
        (!ptr.is_null()).then_some(NodeGuard { api: self.api, ptr })
    }

    fn plugins(&self) -> Vec<PluginPtr> {
        // SAFETY: the collection and iterator are owned by this live world.
        unsafe {
            let collection = (self.api.world_get_all_plugins)(self.ptr);
            if collection.is_null() {
                return Vec::new();
            }
            let mut iter = (self.api.plugins_begin)(collection);
            let mut plugins = Vec::new();
            while !(iter.is_null() || (self.api.plugins_is_end)(collection, iter)) {
                let plugin = (self.api.plugins_get)(collection, iter);
                if !plugin.is_null() {
                    plugins.push(plugin);
                }
                iter = (self.api.plugins_next)(collection, iter);
            }
            plugins
        }
    }
}

impl Drop for LilvWorld {
    fn drop(&mut self) {
        // SAFETY: this world is uniquely owned and freed once.
        unsafe { (self.api.world_free)(self.ptr) };
    }
}

struct NodeGuard {
    api: &'static LilvApi,
    ptr: NodePtr,
}

impl Drop for NodeGuard {
    fn drop(&mut self) {
        // SAFETY: this node came from Lilv and is owned by this guard.
        unsafe { (self.api.node_free)(self.ptr) };
    }
}

struct NodesGuard {
    api: &'static LilvApi,
    ptr: NodesPtr,
}

impl Drop for NodesGuard {
    fn drop(&mut self) {
        // SAFETY: this collection came from Lilv and is owned by this guard.
        unsafe { (self.api.nodes_free)(self.ptr) };
    }
}

fn node_text(api: &'static LilvApi, node: *const c_void, uri: bool) -> Option<String> {
    if node.is_null() {
        return None;
    }
    // SAFETY: Lilv returns a borrowed NUL-terminated string for a live node.
    let text = unsafe {
        if uri {
            (api.node_as_uri)(node)
        } else {
            (api.node_as_string)(node)
        }
    };
    (!text.is_null()).then(|| {
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    })
}

fn node_number(api: &'static LilvApi, node: *const c_void) -> Option<f32> {
    if node.is_null() {
        return None;
    }
    // SAFETY: the node is borrowed from a live Lilv world.
    unsafe {
        if (api.node_is_float)(node) {
            Some((api.node_as_float)(node))
        } else if (api.node_is_int)(node) {
            Some((api.node_as_int)(node) as f32)
        } else {
            None
        }
    }
    .filter(|value| value.is_finite())
}

fn open_bundle(path: &Path) -> Result<(LilvWorld, Vec<PluginPtr>)> {
    let api = LilvApi::get()?;
    let mut path_text = path.to_string_lossy().into_owned();
    if !path_text.ends_with(std::path::MAIN_SEPARATOR) {
        path_text.push(std::path::MAIN_SEPARATOR);
    }
    let path_c = CString::new(path_text).map_err(|_| "invalid LV2 bundle path".to_owned())?;
    let world = LilvWorld::new(api)?;
    // SAFETY: the bundle URI belongs to the world and stays alive through all
    // load calls; loaded plugin records remain owned by the world.
    unsafe {
        let bundle = (api.new_file_uri)(world.ptr, std::ptr::null(), path_c.as_ptr());
        if bundle.is_null() {
            return Err(format!("{}: invalid LV2 bundle", path.display()));
        }
        (api.world_load_bundle)(world.ptr, bundle);
        (api.node_free)(bundle);
        (api.world_load_specifications)(world.ptr);
        (api.world_load_plugin_classes)(world.ptr);
    }
    let plugins = world.plugins();
    Ok((world, plugins))
}

#[derive(Clone)]
struct PortInfo {
    index: usize,
    name: String,
    input: bool,
    audio: bool,
    disconnected: bool,
    minimum: f32,
    maximum: f32,
    default: f32,
    integer: bool,
    toggled: bool,
}

impl PortInfo {
    fn normalize(&self, value: f32) -> f64 {
        if self.toggled {
            return if value >= 0.5 { 1.0 } else { 0.0 };
        }
        f64::from(((value - self.minimum) / (self.maximum - self.minimum)).clamp(0.0, 1.0))
    }

    fn denormalize(&self, value: f64) -> f32 {
        if self.toggled {
            return if value >= 0.5 { 1.0 } else { 0.0 };
        }
        let value = self.minimum + (self.maximum - self.minimum) * value.clamp(0.0, 1.0) as f32;
        if self.integer { value.round() } else { value }
    }
}

fn supported_features(api: &'static LilvApi, plugin: PluginPtr) -> bool {
    // SAFETY: Lilv returns an owned collection for the live plugin.
    let ptr = unsafe { (api.plugin_get_required_features)(plugin) };
    if ptr.is_null() {
        return true;
    }
    let features = NodesGuard { api, ptr };
    // SAFETY: nodes and iterator stay valid until the guard is dropped.
    unsafe {
        let mut iter = (api.nodes_begin)(features.ptr);
        while !iter.is_null() && !(api.nodes_is_end)(features.ptr, iter) {
            let node = (api.nodes_get)(features.ptr, iter);
            let uri = node_text(api, node, true);
            if !uri.as_deref().is_some_and(|uri| {
                matches!(uri, URID_MAP | URID_UNMAP | BOUNDED_BLOCK_LENGTH | IS_LIVE)
            }) {
                return false;
            }
            iter = (api.nodes_next)(features.ptr, iter);
        }
    }
    true
}

fn inspect_ports(world: &LilvWorld, plugin: PluginPtr) -> Option<Vec<PortInfo>> {
    let input = world.uri(INPUT_PORT)?;
    let output = world.uri(OUTPUT_PORT)?;
    let audio = world.uri(AUDIO_PORT)?;
    let control = world.uri(CONTROL_PORT)?;
    let optional = world.uri(CONNECTION_OPTIONAL)?;
    let integer = world.uri(INTEGER)?;
    let toggled = world.uri(TOGGLED)?;
    let api = world.api;
    // SAFETY: all pointers refer to this world's live plugin metadata.
    let count = unsafe { (api.plugin_get_num_ports)(plugin) };
    let mut ports = Vec::with_capacity(count as usize);
    for index in 0..count {
        // SAFETY: index is less than the port count reported by Lilv.
        let port = unsafe { (api.plugin_get_port_by_index)(plugin, index) };
        if port.is_null() {
            return None;
        }
        let (is_input, is_output, is_audio, is_control) = unsafe {
            (
                (api.port_is_a)(plugin, port, input.ptr),
                (api.port_is_a)(plugin, port, output.ptr),
                (api.port_is_a)(plugin, port, audio.ptr),
                (api.port_is_a)(plugin, port, control.ptr),
            )
        };
        if is_input == is_output || (is_audio && is_control) {
            return None;
        }
        // LV2 requires an explicit NULL connection for unused optional ports.
        let disconnected = !is_audio && !is_control;
        if disconnected && !unsafe { (api.port_has_property)(plugin, port, optional.ptr) } {
            return None;
        }
        // SAFETY: the port name is an owned Lilv node.
        let name_node = unsafe { (api.port_get_name)(plugin, port) };
        let name_guard = (!name_node.is_null()).then_some(NodeGuard {
            api,
            ptr: name_node,
        });
        let name = name_guard
            .as_ref()
            .and_then(|node| node_text(api, node.ptr, false))
            .unwrap_or_else(|| format!("Port {index}"));
        let (minimum, maximum, default) = if is_control {
            let (mut default_node, mut min_node, mut max_node) = (
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            // SAFETY: the output pointers are writable and the function
            // returns nodes owned by this caller.
            unsafe {
                (api.port_get_range)(
                    plugin,
                    port,
                    &mut default_node,
                    &mut min_node,
                    &mut max_node,
                )
            };
            let default_guard = (!default_node.is_null()).then_some(NodeGuard {
                api,
                ptr: default_node,
            });
            let min_guard = (!min_node.is_null()).then_some(NodeGuard { api, ptr: min_node });
            let max_guard = (!max_node.is_null()).then_some(NodeGuard { api, ptr: max_node });
            let minimum = min_guard
                .as_ref()
                .and_then(|node| node_number(api, node.ptr));
            let maximum = max_guard
                .as_ref()
                .and_then(|node| node_number(api, node.ptr));
            let default = default_guard
                .as_ref()
                .and_then(|node| node_number(api, node.ptr));
            let (minimum, maximum) = match (minimum, maximum) {
                (Some(minimum), Some(maximum)) if maximum > minimum => (minimum, maximum),
                _ => (0.0, 1.0),
            };
            (
                minimum,
                maximum,
                default.unwrap_or(minimum).clamp(minimum, maximum),
            )
        } else {
            (0.0, 1.0, 0.0)
        };
        let (is_integer, is_toggled) = unsafe {
            (
                is_control && (api.port_has_property)(plugin, port, integer.ptr),
                is_control && (api.port_has_property)(plugin, port, toggled.ptr),
            )
        };
        ports.push(PortInfo {
            index: index as usize,
            name,
            input: is_input,
            audio: is_audio,
            disconnected,
            minimum,
            maximum,
            default,
            integer: is_integer,
            toggled: is_toggled,
        });
    }
    (ports.iter().any(|port| port.audio && port.input)
        && ports.iter().any(|port| port.audio && !port.input))
    .then_some(ports)
}

fn plugin_text(api: &'static LilvApi, plugin: PluginPtr, name: bool) -> Option<String> {
    // Name and author nodes are newly allocated; free after copying.
    let node = unsafe {
        if name {
            (api.plugin_get_name)(plugin)
        } else {
            (api.plugin_get_author_name)(plugin)
        }
    };
    if node.is_null() {
        return None;
    }
    let guard = NodeGuard { api, ptr: node };
    node_text(api, guard.ptr, false)
}

fn plugin_uri(api: &'static LilvApi, plugin: PluginPtr) -> Option<String> {
    // SAFETY: the URI node is borrowed from its live world-owned plugin.
    let node = unsafe { (api.plugin_get_uri)(plugin) };
    node_text(api, node, true)
}

pub struct Lv2Format;

impl PluginFormat for Lv2Format {
    fn format(&self) -> Format {
        Format::Lv2
    }

    fn probe(&self, path: &Path) -> Result<Vec<Descriptor>> {
        let (world, plugins) = open_bundle(path)?;
        let api = world.api;
        let mut found = Vec::new();
        for plugin in plugins {
            // SAFETY: plugins and their metadata stay valid while `world` lives.
            if !unsafe { (api.plugin_verify)(plugin) } || !supported_features(api, plugin) {
                continue;
            }
            let Some(ports) = inspect_ports(&world, plugin) else {
                continue;
            };
            let Some(uri) = plugin_uri(api, plugin) else {
                continue;
            };
            let name = plugin_text(api, plugin, true)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| uri.rsplit(['/', '#']).next().unwrap_or(&uri).to_owned());
            let vendor = plugin_text(api, plugin, false).unwrap_or_default();
            found.push(Descriptor {
                format: Format::Lv2,
                path: path.to_path_buf(),
                uid: uri,
                name,
                vendor,
                is_instrument: !ports.iter().any(|port| port.audio && port.input),
            });
        }
        Ok(found)
    }

    fn instantiate(&self, descriptor: &Descriptor, _sample_rate: f64) -> Result<Loaded> {
        let fail = |reason: &str| format!("{}: {reason}", descriptor.name);
        let (world, plugins) = open_bundle(&descriptor.path)?;
        let api = world.api;
        let plugin = plugins
            .into_iter()
            .find(|plugin| plugin_uri(api, *plugin).as_deref() == Some(&descriptor.uid))
            .ok_or_else(|| fail("not found in its LV2 bundle"))?;
        if !supported_features(api, plugin) {
            return Err(fail(
                "requires an LV2 host feature that VibeFuse does not provide",
            ));
        }
        let ports = inspect_ports(&world, plugin)
            .ok_or_else(|| fail("uses port types this host does not support"))?;
        let control_inputs: Vec<PortInfo> = ports
            .iter()
            .filter(|port| !port.disconnected && !port.audio && port.input)
            .cloned()
            .collect();
        let parameters = control_inputs
            .iter()
            .map(|port| ParamInfo {
                id: port.index as u32,
                title: port.name.clone(),
                units: String::new(),
                read_only: false,
            })
            .collect::<Vec<_>>();
        let values = control_inputs
            .iter()
            .map(|port| port.normalize(port.default))
            .collect();
        let (bridge, changes) = ParamBridge::for_parameters(parameters.len());
        Ok(Loaded {
            parameters,
            values,
            bridge,
            formatter: Some(Box::new(Formatter {
                ports: control_inputs.clone(),
            })),
            editor: None,
            notifications: None,
            state: None,
            processor: Box::new(Lv2Instance {
                // Instance cleanup may call the host features and Lilv APIs,
                // so these fields are declared after the instance.
                instance: None,
                mapper: UridMapper::default(),
                map: LV2UridMap {
                    handle: std::ptr::null_mut(),
                    map: map_urid,
                },
                unmap: LV2UridUnmap {
                    handle: std::ptr::null_mut(),
                    unmap: unmap_urid,
                },
                features: [LV2Feature {
                    uri: std::ptr::null(),
                    data: std::ptr::null_mut(),
                }; 4],
                feature_ptrs: [std::ptr::null(); 5],
                world,
                plugin,
                ports,
                inputs: Vec::new(),
                outputs: Vec::new(),
                controls: control_inputs
                    .iter()
                    .map(|port| ControlValue {
                        index: port.index,
                        value: port.default,
                    })
                    .collect(),
                meters: Vec::new(),
                changes,
                max_frames: 0,
                name: descriptor.name.clone(),
            }),
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LV2Feature {
    uri: *const c_char,
    data: *mut c_void,
}

#[repr(C)]
struct LV2UridMap {
    handle: *mut c_void,
    map: extern "C" fn(*mut c_void, *const c_char) -> u32,
}

#[repr(C)]
struct LV2UridUnmap {
    handle: *mut c_void,
    unmap: extern "C" fn(*mut c_void, u32) -> *const c_char,
}

#[repr(C)]
struct LV2Descriptor {
    uri: *const c_char,
    instantiate: Option<
        unsafe extern "C" fn(
            *const LV2Descriptor,
            f64,
            *const c_char,
            *const *const LV2Feature,
        ) -> *mut c_void,
    >,
    connect_port: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void)>,
    activate: Option<unsafe extern "C" fn(*mut c_void)>,
    run: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    cleanup: Option<unsafe extern "C" fn(*mut c_void)>,
    extension_data: Option<unsafe extern "C" fn(*const c_char) -> *const c_void>,
}

#[repr(C)]
struct LilvInstance {
    lv2_descriptor: *const LV2Descriptor,
    lv2_handle: *mut c_void,
    pimpl: *mut c_void,
}

struct InstanceHandle {
    api: &'static LilvApi,
    ptr: *mut LilvInstance,
    active: bool,
}

// SAFETY: a plug-in instance is moved between its setup and audio threads
// only while the rack lock excludes processing.
unsafe impl Send for InstanceHandle {}

impl InstanceHandle {
    fn new(api: &'static LilvApi, ptr: *mut LilvInstance) -> Result<Self> {
        if ptr.is_null() {
            return Err("LV2 plug-in did not instantiate".into());
        }
        // SAFETY: Lilv returns an instance struct with a valid descriptor.
        if unsafe { (*ptr).lv2_descriptor.is_null() } {
            unsafe { (api.instance_free)(ptr) };
            return Err("LV2 plug-in returned no descriptor".into());
        }
        // SAFETY: the live Lilv instance points to its LV2 descriptor.
        let descriptor = unsafe { &*(*ptr).lv2_descriptor };
        if descriptor.connect_port.is_none() || descriptor.run.is_none() {
            unsafe { (api.instance_free)(ptr) };
            return Err("LV2 plug-in has an incomplete descriptor".into());
        }
        Ok(Self {
            api,
            ptr,
            active: false,
        })
    }

    fn connect(&mut self, port: usize, data: *mut c_void) -> Result<()> {
        let Ok(port) = u32::try_from(port) else {
            return Err("LV2 port index is too large".into());
        };
        // SAFETY: the instance descriptor belongs to this live Lilv instance.
        unsafe {
            let descriptor = (*self.ptr).lv2_descriptor;
            let Some(connect_port) = (*descriptor).connect_port else {
                return Err("LV2 plug-in has no connect_port function".into());
            };
            connect_port((*self.ptr).lv2_handle, port, data);
        }
        Ok(())
    }

    fn activate(&mut self) {
        // SAFETY: descriptor and handle are valid until `instance_free`.
        unsafe {
            let instance = &*self.ptr;
            if let Some(activate) = (*instance.lv2_descriptor).activate {
                activate(instance.lv2_handle);
            }
        }
        self.active = true;
    }

    fn run(&mut self, frames: usize) {
        // SAFETY: all ports point to buffers large enough for this block.
        unsafe {
            let instance = &*self.ptr;
            if let Some(run) = (*instance.lv2_descriptor).run {
                run(instance.lv2_handle, frames as u32);
            }
        }
    }
}

impl Drop for InstanceHandle {
    fn drop(&mut self) {
        // SAFETY: the instance is uniquely owned and freed exactly once.
        unsafe {
            if self.active {
                let instance = &*self.ptr;
                if let Some(deactivate) = (*instance.lv2_descriptor).deactivate {
                    deactivate(instance.lv2_handle);
                }
            }
            (self.api.instance_free)(self.ptr);
        }
    }
}

#[derive(Default)]
struct UridMapper {
    values: Mutex<UridValues>,
}

#[derive(Default)]
struct UridValues {
    by_uri: HashMap<String, u32>,
    uris: Vec<CString>,
}

extern "C" fn map_urid(handle: *mut c_void, uri: *const c_char) -> u32 {
    if handle.is_null() || uri.is_null() {
        return 0;
    }
    // SAFETY: LV2 supplies a live, NUL-terminated URI and the host keeps the
    // mapper alive until the instance is cleaned up.
    let mapper = unsafe { &*handle.cast::<UridMapper>() };
    let uri = unsafe { CStr::from_ptr(uri) }
        .to_string_lossy()
        .into_owned();
    let mut values = mapper
        .values
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&id) = values.by_uri.get(&uri) {
        return id;
    }
    let Some(id) = u32::try_from(values.uris.len() + 1).ok() else {
        return 0;
    };
    let Ok(c_uri) = CString::new(uri.as_bytes()) else {
        return 0;
    };
    values.uris.push(c_uri);
    values.by_uri.insert(uri, id);
    id
}

extern "C" fn unmap_urid(handle: *mut c_void, id: u32) -> *const c_char {
    if handle.is_null() || id == 0 {
        return std::ptr::null();
    }
    // SAFETY: URI strings are never removed or mutated.
    let mapper = unsafe { &*handle.cast::<UridMapper>() };
    let values = mapper
        .values
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    values
        .uris
        .get(id as usize - 1)
        .map_or(std::ptr::null(), |uri| uri.as_ptr())
}

struct ControlValue {
    index: usize,
    value: f32,
}

struct Lv2Instance {
    // Instance must drop before feature data, its mapper, and the Lilv world.
    instance: Option<InstanceHandle>,
    mapper: UridMapper,
    map: LV2UridMap,
    unmap: LV2UridUnmap,
    features: [LV2Feature; 4],
    feature_ptrs: [*const LV2Feature; 5],
    world: LilvWorld,
    plugin: PluginPtr,
    ports: Vec<PortInfo>,
    inputs: Vec<Vec<f32>>,
    outputs: Vec<Vec<f32>>,
    controls: Vec<ControlValue>,
    meters: Vec<ControlValue>,
    changes: rtrb::Consumer<ParamChange>,
    max_frames: usize,
    name: String,
}

// SAFETY: owned by one thread at a time; the plugin is never called
// concurrently and the Lilv world moves with it.
unsafe impl Send for Lv2Instance {}

impl AudioProcessor for Lv2Instance {
    fn activate(&mut self, sample_rate: f64, max_frames: usize, _channels: usize) -> Result<()> {
        self.deactivate();
        self.max_frames = max_frames;
        self.inputs = self
            .ports
            .iter()
            .filter(|port| port.audio && port.input)
            .map(|_| vec![0.0; max_frames])
            .collect();
        self.outputs = self
            .ports
            .iter()
            .filter(|port| port.audio && !port.input)
            .map(|_| vec![0.0; max_frames])
            .collect();
        // Keep the control values when the stream is reactivated at a new
        // sample rate; the user may have changed them since instantiation.
        self.meters = self
            .ports
            .iter()
            .filter(|port| !port.disconnected && !port.audio && !port.input)
            .map(|port| ControlValue {
                index: port.index,
                value: 0.0,
            })
            .collect();

        let mapper_ptr = std::ptr::addr_of_mut!(self.mapper).cast();
        self.map.handle = mapper_ptr;
        self.unmap.handle = mapper_ptr;
        self.features = [
            LV2Feature {
                uri: URI_MAP_C.as_ptr(),
                data: std::ptr::addr_of_mut!(self.map).cast(),
            },
            LV2Feature {
                uri: URI_UNMAP_C.as_ptr(),
                data: std::ptr::addr_of_mut!(self.unmap).cast(),
            },
            LV2Feature {
                uri: URI_BOUNDED_C.as_ptr(),
                data: std::ptr::null_mut(),
            },
            LV2Feature {
                uri: URI_LIVE_C.as_ptr(),
                data: std::ptr::null_mut(),
            },
        ];
        let feature_base = self.features.as_ptr();
        self.feature_ptrs = [
            feature_base,
            unsafe { feature_base.add(1) },
            unsafe { feature_base.add(2) },
            unsafe { feature_base.add(3) },
            std::ptr::null(),
        ];
        // SAFETY: feature data and mapper live in `self` until after the
        // instance is cleaned up.
        let raw = unsafe {
            (self.world.api.plugin_instantiate)(
                self.plugin,
                sample_rate,
                self.feature_ptrs.as_ptr(),
            )
        };
        let mut instance = InstanceHandle::new(self.world.api, raw)
            .map_err(|_| format!("{}: the LV2 plug-in did not start", self.name))?;

        let mut input_index = 0;
        let mut output_index = 0;
        for port in &self.ports {
            let data = if port.disconnected {
                std::ptr::null_mut()
            } else if port.audio && port.input {
                let data = self.inputs[input_index].as_mut_ptr().cast();
                input_index += 1;
                data
            } else if port.audio {
                let data = self.outputs[output_index].as_mut_ptr().cast();
                output_index += 1;
                data
            } else if port.input {
                self.controls
                    .iter_mut()
                    .find(|control| control.index == port.index)
                    .map_or(std::ptr::null_mut(), |control| {
                        std::ptr::addr_of_mut!(control.value).cast()
                    })
            } else {
                self.meters
                    .iter_mut()
                    .find(|control| control.index == port.index)
                    .map_or(std::ptr::null_mut(), |control| {
                        std::ptr::addr_of_mut!(control.value).cast()
                    })
            };
            instance.connect(port.index, data)?;
        }
        while let Ok(change) = self.changes.pop() {
            if let Some(control) = self
                .controls
                .iter_mut()
                .find(|c| c.index == change.id as usize)
                && let Some(info) = self.ports.iter().find(|port| port.index == control.index)
            {
                control.value = info.denormalize(change.value);
            }
        }
        instance.activate();
        self.instance = Some(instance);
        Ok(())
    }

    fn deactivate(&mut self) {
        self.instance.take();
    }

    fn process(&mut self, buffers: &mut AudioBuffers<'_>) {
        let frames = buffers.frames();
        if frames == 0 || frames > self.max_frames || buffers.channel_count() == 0 {
            return;
        }
        while let Ok(change) = self.changes.pop() {
            if let Some(control) = self
                .controls
                .iter_mut()
                .find(|c| c.index == change.id as usize)
                && let Some(info) = self.ports.iter().find(|port| port.index == control.index)
            {
                control.value = info.denormalize(change.value);
            }
        }
        buffers.spread_into(&mut self.inputs);
        if let Some(instance) = &mut self.instance {
            instance.run(frames);
            buffers.collect_from(&self.outputs);
        }
    }
}

struct Formatter {
    ports: Vec<PortInfo>,
}

impl ParamFormatter for Formatter {
    fn text(&self, id: u32, value: f64) -> Option<String> {
        let port = self.ports.iter().find(|port| port.index == id as usize)?;
        let value = port.denormalize(value);
        Some(if port.toggled {
            if value >= 0.5 { tr!("On") } else { tr!("Off") }
        } else if port.integer || value.abs() >= 100.0 {
            format!("{value:.0}")
        } else if value.abs() >= 1.0 {
            format!("{value:.2}")
        } else {
            format!("{value:.3}")
        })
    }

    fn set(&self, _id: u32, _value: f64) {}

    fn get(&self, _id: u32) -> Option<f64> {
        None
    }

    fn parse(&self, id: u32, text: &str) -> Option<f64> {
        let port = self.ports.iter().find(|port| port.index == id as usize)?;
        if port.toggled {
            let text = text.trim().to_lowercase();
            if [tr!("On").to_lowercase(), "on".into(), "1".into()].contains(&text) {
                return Some(1.0);
            }
            if [tr!("Off").to_lowercase(), "off".into(), "0".into()].contains(&text) {
                return Some(0.0);
            }
            return None;
        }
        if text.trim().ends_with('%') {
            return None;
        }
        crate::fx::graph::leading_number(text).map(|value| port.normalize(value as f32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::graph::AudioBuffers;

    const PLUGIN_C: &str = r#"
        #include <stdlib.h>
        #include <stdint.h>
        #include <string.h>
        typedef void Handle;
        typedef struct { const char *URI; } Feature;
        typedef struct Descriptor {
            const char *URI;
            Handle *(*instantiate)(const struct Descriptor *, double, const char *, const Feature *const *);
            void (*connect_port)(Handle *, uint32_t, void *);
            void (*activate)(Handle *);
            void (*run)(Handle *, uint32_t);
            void (*deactivate)(Handle *);
            void (*cleanup)(Handle *);
            const void *(*extension_data)(const char *);
        } Descriptor;
        typedef struct { float *gain, *in, *out; int events_disconnected; } Amp;
        static Handle *make(const Descriptor *d, double rate, const char *bundle, const Feature *const *features) {
            (void)d; (void)rate; (void)bundle; (void)features;
            return calloc(1, sizeof(Amp));
        }
        static void connect(Handle *h, uint32_t port, void *data) {
            Amp *a = h;
            if (port == 0) a->gain = data;
            else if (port == 1) a->in = data;
            else if (port == 2) a->out = data;
            else if (port == 3) a->events_disconnected = data == NULL;
        }
        static void run(Handle *h, uint32_t n) {
            Amp *a = h;
            for (uint32_t i = 0; i < n; i++)
                a->out[i] = a->events_disconnected ? a->in[i] * (*a->gain) : 0.0f;
        }
        static void cleanup(Handle *h) { free(h); }
        static const Descriptor amp = {
            "http://example.org/amp", make, connect, 0, run, 0, cleanup, 0
        };
        __attribute__((visibility("default")))
        const Descriptor *lv2_descriptor(uint32_t index) { return index == 0 ? &amp : 0; }
    "#;

    fn build_bundle(name: &str) -> Option<std::path::PathBuf> {
        LilvApi::get().ok()?;
        let dir = std::env::temp_dir().join(format!("vibefuse-test-lv2-{name}.lv2"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        let source = dir.join("amp.c");
        let library = dir.join("amp.so");
        std::fs::write(&source, PLUGIN_C).ok()?;
        let built = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-O2", "-o"])
            .arg(&library)
            .arg(&source)
            .status()
            .ok()?;
        if !built.success() {
            return None;
        }
        std::fs::write(
            dir.join("manifest.ttl"),
            r#"@prefix lv2: <http://lv2plug.in/ns/lv2core#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
<http://example.org/amp> a lv2:Plugin ;
    lv2:binary <amp.so> ;
    rdfs:seeAlso <amp.ttl> .
"#,
        )
        .ok()?;
        std::fs::write(
            dir.join("amp.ttl"),
            r#"@prefix lv2: <http://lv2plug.in/ns/lv2core#> .
@prefix doap: <http://usefulinc.com/ns/doap#> .
@prefix atom: <http://lv2plug.in/ns/ext/atom#> .
<http://example.org/amp>
    a lv2:Plugin, lv2:AmplifierPlugin ;
    doap:name "Test LV2 Amplifier" ;
    lv2:port [
        a lv2:InputPort, lv2:ControlPort ;
        lv2:index 0 ;
        lv2:symbol "gain" ;
        lv2:name "Gain" ;
        lv2:default 1.0 ;
        lv2:minimum 0.0 ;
        lv2:maximum 4.0
    ], [
        a lv2:InputPort, lv2:AudioPort ;
        lv2:index 1 ;
        lv2:symbol "in" ;
        lv2:name "In"
    ], [
        a lv2:OutputPort, lv2:AudioPort ;
        lv2:index 2 ;
        lv2:symbol "out" ;
        lv2:name "Out"
    ], [
        a lv2:InputPort, atom:AtomPort ;
        lv2:index 3 ;
        lv2:symbol "events" ;
        lv2:name "Events" ;
        lv2:portProperty lv2:connectionOptional ;
        atom:bufferType atom:Sequence
    ] .
"#,
        )
        .ok()?;
        Some(dir)
    }

    #[test]
    #[ignore = "requires an installed LV2 bundle"]
    fn installed_lv2_bundle_processes_audio() {
        let bundle = std::env::var_os("VIBEFUSE_TEST_LV2_BUNDLE").expect("set bundle path");
        let found = Lv2Format.probe(Path::new(&bundle)).unwrap();
        assert!(!found.is_empty());
        for descriptor in &found {
            println!("Testing {}", descriptor.name);
            let mut loaded = Lv2Format.instantiate(descriptor, 48_000.0).unwrap();
            loaded.processor.activate(48_000.0, 1024, 1).unwrap();
            let mut channels = vec![vec![0.0; 256]];
            for block in 0..8 {
                for (i, sample) in channels[0].iter_mut().enumerate() {
                    *sample = 0.2 * ((block * 256 + i) as f32 * 0.0576).sin();
                }
                loaded
                    .processor
                    .process(&mut AudioBuffers::new(&mut channels, 256));
                assert!(
                    channels[0].iter().all(|s| s.is_finite()),
                    "{}",
                    descriptor.name
                );
            }
        }
        println!("Processed {} plug-ins", found.len());
    }

    #[test]
    fn a_lv2_amplifier_runs_with_its_gain() {
        let Some(bundle) = build_bundle("unit") else {
            eprintln!("no C compiler or Lilv: skipped");
            return;
        };
        let found = Lv2Format.probe(&bundle).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Test LV2 Amplifier");
        assert_eq!(found[0].uid, "http://example.org/amp");
        assert!(!found[0].is_instrument);
        let mut loaded = Lv2Format.instantiate(&found[0], 48_000.0).unwrap();
        assert_eq!(loaded.parameters.len(), 1);
        assert_eq!(loaded.parameters[0].title, "Gain");
        assert_eq!(loaded.values, [0.25], "1.0 in 0..4");
        assert_eq!(
            loaded.formatter.as_ref().unwrap().text(0, 0.25).as_deref(),
            Some("1.00")
        );
        loaded.processor.activate(48_000.0, 64, 1).unwrap();
        let mut channels = vec![vec![0.5; 64]];
        loaded
            .processor
            .process(&mut AudioBuffers::new(&mut channels, 64));
        assert!((channels[0][0] - 0.5).abs() < 1e-6);
        loaded.bridge.send(ParamChange { id: 0, value: 0.75 });
        loaded
            .processor
            .process(&mut AudioBuffers::new(&mut channels, 64));
        assert!((channels[0][0] - 1.5).abs() < 1e-6, "gain 3");
        let _ = std::fs::remove_dir_all(bundle);
    }
}
