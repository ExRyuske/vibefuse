//! Plug-in windows on Linux: a top-level X11 window (via XWayland on Wayland
//! compositors such as Hyprland, or native X11 on Xorg) whose Window ID is
//! passed to VST3 (`X11EmbedWindowID`) and VST2 (`effEditOpen`).
//!
//! `libX11.so.6` is loaded dynamically at runtime so building requires no X11
//! development headers and the app still runs cleanly without XWayland.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_int, c_long, c_uchar, c_ulong, c_void};
use std::mem::ManuallyDrop;
use std::ptr::{self, addr_of};

use crate::fx::Result;

const MIN_WIDTH: i32 = 160;
const MIN_HEIGHT: i32 = 120;

const CLIENT_MESSAGE: c_int = 33;
const CONFIGURE_NOTIFY: c_int = 22;
const DESTROY_NOTIFY: c_int = 17;
const STRUCTURE_NOTIFY_MASK: c_long = 0x20000;
const PROP_MODE_REPLACE: c_int = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct XEvent([c_long; 24]);

#[repr(C)]
struct XClientMessageEvent {
    event_type: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    window: c_ulong,
    message_type: c_ulong,
    format: c_int,
    data: [c_long; 5],
}

#[repr(C)]
struct XConfigureEvent {
    event_type: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    event: c_ulong,
    window: c_ulong,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
}

#[repr(C)]
struct XWindowAttributes {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    _rest: [u64; 15],
}

type XOpenDisplayFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type XDefaultScreenFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type XRootWindowFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_ulong;
type XCreateSimpleWindowFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    c_ulong,
    c_ulong,
) -> c_ulong;
type XDestroyWindowFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type XMapRaisedFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type XUnmapWindowFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type XResizeWindowFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int;
type XStoreNameFn = unsafe extern "C" fn(*mut c_void, c_ulong, *const c_char) -> c_int;
type XInternAtomFn = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong;
type XSetWMProtocolsFn = unsafe extern "C" fn(*mut c_void, c_ulong, *mut c_ulong, c_int) -> c_int;
type XChangePropertyFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_ulong,
    c_ulong,
    c_int,
    c_int,
    *const c_uchar,
    c_int,
) -> c_int;
type XSelectInputFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_long) -> c_int;
type XPendingFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type XNextEventFn = unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int;
type XFlushFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type XGetWindowAttributesFn =
    unsafe extern "C" fn(*mut c_void, c_ulong, *mut XWindowAttributes) -> c_int;

struct X11Api {
    _lib: ManuallyDrop<libloading::Library>,
    open_display: XOpenDisplayFn,
    default_screen: XDefaultScreenFn,
    root_window: XRootWindowFn,
    create_simple_window: XCreateSimpleWindowFn,
    destroy_window: XDestroyWindowFn,
    map_raised: XMapRaisedFn,
    unmap_window: XUnmapWindowFn,
    resize_window: XResizeWindowFn,
    store_name: XStoreNameFn,
    intern_atom: XInternAtomFn,
    set_wm_protocols: XSetWMProtocolsFn,
    change_property: XChangePropertyFn,
    select_input: XSelectInputFn,
    pending: XPendingFn,
    next_event: XNextEventFn,
    flush: XFlushFn,
    get_window_attributes: XGetWindowAttributesFn,
}

impl X11Api {
    fn load() -> Result<Self> {
        // SAFETY: loading the system X11 client library; kept open for the
        // process lifetime so function pointers remain valid during teardown.
        unsafe {
            let lib =
                libloading::Library::new("libX11.so.6").map_err(|e| format!("libX11.so.6: {e}"))?;
            let load_sym = |name: &[u8]| {
                lib.get::<*const c_void>(name)
                    .map(|sym| *sym)
                    .map_err(|e| format!("libX11 symbol: {e}"))
            };
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(load_sym($name)?)
                };
            }
            let api = Self {
                open_display: sym!(b"XOpenDisplay\0", XOpenDisplayFn),
                default_screen: sym!(b"XDefaultScreen\0", XDefaultScreenFn),
                root_window: sym!(b"XRootWindow\0", XRootWindowFn),
                create_simple_window: sym!(b"XCreateSimpleWindow\0", XCreateSimpleWindowFn),
                destroy_window: sym!(b"XDestroyWindow\0", XDestroyWindowFn),
                map_raised: sym!(b"XMapRaised\0", XMapRaisedFn),
                unmap_window: sym!(b"XUnmapWindow\0", XUnmapWindowFn),
                resize_window: sym!(b"XResizeWindow\0", XResizeWindowFn),
                store_name: sym!(b"XStoreName\0", XStoreNameFn),
                intern_atom: sym!(b"XInternAtom\0", XInternAtomFn),
                set_wm_protocols: sym!(b"XSetWMProtocols\0", XSetWMProtocolsFn),
                change_property: sym!(b"XChangeProperty\0", XChangePropertyFn),
                select_input: sym!(b"XSelectInput\0", XSelectInputFn),
                pending: sym!(b"XPending\0", XPendingFn),
                next_event: sym!(b"XNextEvent\0", XNextEventFn),
                flush: sym!(b"XFlush\0", XFlushFn),
                get_window_attributes: sym!(b"XGetWindowAttributes\0", XGetWindowAttributesFn),
                _lib: ManuallyDrop::new(lib),
            };
            Ok(api)
        }
    }
}

struct WindowState {
    closed: bool,
    width: i32,
    height: i32,
}

struct X11Conn {
    api: X11Api,
    display: *mut c_void,
    wm_protocols: c_ulong,
    wm_delete_window: c_ulong,
    net_wm_name: c_ulong,
    utf8_string: c_ulong,
    windows: HashMap<c_ulong, WindowState>,
}

impl X11Conn {
    fn open() -> Result<Self> {
        let api = X11Api::load()?;
        // SAFETY: `DISPLAY` is read from the environment when passing null.
        let display = unsafe { (api.open_display)(ptr::null()) };
        if display.is_null() {
            return Err("no X11 display (is XWayland running?)".into());
        }
        // SAFETY: valid display pointer and NUL-terminated static atom names.
        let (wm_protocols, wm_delete_window, net_wm_name, utf8_string) = unsafe {
            (
                (api.intern_atom)(display, c"WM_PROTOCOLS".as_ptr(), 0),
                (api.intern_atom)(display, c"WM_DELETE_WINDOW".as_ptr(), 0),
                (api.intern_atom)(display, c"_NET_WM_NAME".as_ptr(), 0),
                (api.intern_atom)(display, c"UTF8_STRING".as_ptr(), 0),
            )
        };
        Ok(Self {
            api,
            display,
            wm_protocols,
            wm_delete_window,
            net_wm_name,
            utf8_string,
            windows: HashMap::new(),
        })
    }

    fn pump_events(&mut self) {
        // SAFETY: `self.display` is a live X11 Display on the UI thread.
        unsafe {
            while (self.api.pending)(self.display) > 0 {
                let mut event = XEvent([0; 24]);
                (self.api.next_event)(self.display, &mut event);
                let kind = ptr::read(addr_of!(event).cast::<c_int>());
                match kind {
                    CLIENT_MESSAGE => {
                        let msg = &*(addr_of!(event).cast::<XClientMessageEvent>());
                        if msg.message_type == self.wm_protocols
                            && msg.data[0] as c_ulong == self.wm_delete_window
                            && let Some(state) = self.windows.get_mut(&msg.window)
                        {
                            (self.api.unmap_window)(self.display, msg.window);
                            (self.api.flush)(self.display);
                            state.closed = true;
                        }
                    }
                    CONFIGURE_NOTIFY => {
                        let cfg = &*(addr_of!(event).cast::<XConfigureEvent>());
                        if cfg.width > 0
                            && cfg.height > 0
                            && let Some(state) = self.windows.get_mut(&cfg.window)
                        {
                            state.width = cfg.width;
                            state.height = cfg.height;
                        }
                    }
                    DESTROY_NOTIFY => {
                        let cfg = &*(addr_of!(event).cast::<XConfigureEvent>());
                        if let Some(state) = self.windows.get_mut(&cfg.window) {
                            state.closed = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

thread_local! {
    static CONN: RefCell<Option<X11Conn>> = const { RefCell::new(None) };
}

fn with_conn<R>(f: impl FnOnce(&mut X11Conn) -> Result<R>) -> Result<R> {
    CONN.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(X11Conn::open()?);
        }
        f(slot.as_mut().expect("connection was just opened"))
    })
}

fn clamped_size(width: i32, height: i32) -> (i32, i32) {
    (width.max(MIN_WIDTH), height.max(MIN_HEIGHT))
}

pub struct PluginWindow {
    window: c_ulong,
}

impl PluginWindow {
    pub fn open(title: &str, width: i32, height: i32) -> Result<Self> {
        let (width, height) = clamped_size(width, height);
        let title_bytes = title.replace('\0', "");
        let title_c = CString::new(title_bytes.as_str()).unwrap_or_default();
        let window = with_conn(|conn| {
            // SAFETY: live X11 display and valid atom/string pointers.
            let win = unsafe {
                let screen = (conn.api.default_screen)(conn.display);
                let root = (conn.api.root_window)(conn.display, screen);
                let win = (conn.api.create_simple_window)(
                    conn.display,
                    root,
                    0,
                    0,
                    width,
                    height,
                    0,
                    0,
                    0,
                );
                if win == 0 {
                    return Err("the X11 window did not open".into());
                }
                (conn.api.store_name)(conn.display, win, title_c.as_ptr());
                if conn.net_wm_name != 0 && conn.utf8_string != 0 {
                    (conn.api.change_property)(
                        conn.display,
                        win,
                        conn.net_wm_name,
                        conn.utf8_string,
                        8,
                        PROP_MODE_REPLACE,
                        title_bytes.as_ptr(),
                        title_bytes.len() as c_int,
                    );
                }
                if conn.wm_delete_window != 0 {
                    let mut protocol = conn.wm_delete_window;
                    (conn.api.set_wm_protocols)(conn.display, win, &mut protocol, 1);
                }
                (conn.api.select_input)(conn.display, win, STRUCTURE_NOTIFY_MASK);
                (conn.api.flush)(conn.display);
                win
            };
            conn.windows.insert(
                win,
                WindowState {
                    closed: false,
                    width,
                    height,
                },
            );
            Ok(win)
        })?;
        Ok(Self { window })
    }

    pub fn show(&self) {
        let _ = CONN.try_with(|cell| {
            if let Some(conn) = cell.borrow_mut().as_mut() {
                if let Some(state) = conn.windows.get_mut(&self.window) {
                    state.closed = false;
                }
                // SAFETY: `self.window` is owned by `self` and lives on `conn.display`.
                unsafe {
                    (conn.api.map_raised)(conn.display, self.window);
                    (conn.api.flush)(conn.display);
                }
            }
        });
    }

    pub fn resize(&self, width: i32, height: i32) {
        resize_handle(self.handle(), width, height);
    }

    pub fn handle(&self) -> *mut c_void {
        self.window as usize as *mut c_void
    }

    pub fn closed_by_user(&self) -> bool {
        CONN.try_with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(conn) = slot.as_mut() else {
                return false;
            };
            conn.pump_events();
            conn.windows
                .get(&self.window)
                .is_some_and(|state| state.closed)
        })
        .unwrap_or(false)
    }
}

impl Drop for PluginWindow {
    fn drop(&mut self) {
        let _ = CONN.try_with(|cell| {
            if let Some(conn) = cell.borrow_mut().as_mut() {
                conn.windows.remove(&self.window);
                // SAFETY: `self.window` is destroyed once while owned by `conn.display`.
                unsafe {
                    (conn.api.destroy_window)(conn.display, self.window);
                    (conn.api.flush)(conn.display);
                }
            }
        });
    }
}

pub fn resize_handle(handle: *mut c_void, width: i32, height: i32) {
    let win = handle as usize as c_ulong;
    if win == 0 {
        return;
    }
    let (width, height) = clamped_size(width, height);
    let _ = CONN.try_with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(conn) = slot.as_mut() else { return };
        let Some(state) = conn.windows.get_mut(&win) else {
            return;
        };
        // SAFETY: `win` is verified to be one of our open X11 windows.
        unsafe {
            (conn.api.resize_window)(conn.display, win, width, height);
            (conn.api.flush)(conn.display);
        }
        state.width = width;
        state.height = height;
    });
}

pub fn client_size(handle: *mut c_void) -> (i32, i32) {
    let win = handle as usize as c_ulong;
    if win == 0 {
        return (0, 0);
    }
    CONN.try_with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(conn) = slot.as_mut() else {
            return (0, 0);
        };
        conn.pump_events();
        if !conn.windows.contains_key(&win) {
            return (0, 0);
        }
        let mut attrs = XWindowAttributes {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            _rest: [0; 15],
        };
        // SAFETY: `win` is owned by `conn.display` and `attrs` matches X11 ABI.
        if unsafe { (conn.api.get_window_attributes)(conn.display, win, &mut attrs) } != 0
            && attrs.width > 0
            && attrs.height > 0
        {
            if let Some(state) = conn.windows.get_mut(&win) {
                state.width = attrs.width;
                state.height = attrs.height;
            }
            return (attrs.width, attrs.height);
        }
        conn.windows
            .get(&win)
            .map_or((0, 0), |state| (state.width, state.height))
    })
    .unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn x11_event_and_attribute_layouts_match_lp64() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<XEvent>(), 192);
            assert_eq!(offset_of!(XClientMessageEvent, event_type), 0);
            assert_eq!(offset_of!(XClientMessageEvent, window), 32);
            assert_eq!(offset_of!(XClientMessageEvent, message_type), 40);
            assert_eq!(offset_of!(XClientMessageEvent, format), 48);
            assert_eq!(offset_of!(XClientMessageEvent, data), 56);
            assert_eq!(offset_of!(XConfigureEvent, event_type), 0);
            assert_eq!(offset_of!(XConfigureEvent, window), 40);
            assert_eq!(offset_of!(XConfigureEvent, width), 56);
            assert_eq!(offset_of!(XConfigureEvent, height), 60);
            assert_eq!(size_of::<XWindowAttributes>(), 136);
            assert_eq!(offset_of!(XWindowAttributes, width), 8);
            assert_eq!(offset_of!(XWindowAttributes, height), 12);
        }
    }

    #[test]
    fn x11_window_opens_resizes_and_closes_when_display_exists() {
        if std::env::var_os("DISPLAY").is_none() {
            eprintln!("no DISPLAY: skipped");
            return;
        }
        let window = PluginWindow::open("VibeFuse Test", 320, 240).expect("X11 window open");
        window.show();
        assert!(!window.closed_by_user());
        window.resize(400, 300);
        let (w, h) = client_size(window.handle());
        assert!(w >= MIN_WIDTH && h >= MIN_HEIGHT, "unexpected size {w}x{h}");
    }
}
