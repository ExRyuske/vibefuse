//! Best-effort real-time priority promotion for Linux audio threads.
//!
//! Tries `sched_setscheduler(SCHED_FIFO | SCHED_RESET_ON_FORK)` directly, then
//! falls back to `org.freedesktop.RealtimeKit1` over the system D-Bus loaded
//! dynamically from `libdbus-1.so.3` so building needs no D-Bus headers or
//! extra crates. Silent on failure.

use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

const SCHED_FIFO: c_int = 1;
const SCHED_RESET_ON_FORK: c_int = 0x4000_0000;
const RLIMIT_RTTIME: c_int = 15;
const DEFAULT_RT_PRIORITY: u32 = 20;
const DEFAULT_RTTIME_USEC_MAX: u64 = 200_000;
const DEFAULT_HIGH_NICE: i32 = -11;

const DBUS_BUS_SYSTEM: c_int = 1;
const DBUS_TIMEOUT_MS: c_int = 500;
const DBUS_TYPE_INT32: c_int = b'i' as c_int;
const DBUS_TYPE_UINT32: c_int = b'u' as c_int;
const DBUS_TYPE_INT64: c_int = b'x' as c_int;
const DBUS_TYPE_UINT64: c_int = b't' as c_int;
const DBUS_TYPE_STRING: c_int = b's' as c_int;
const DBUS_TYPE_VARIANT: c_int = b'v' as c_int;

#[repr(C)]
struct SchedParam {
    sched_priority: c_int,
}

#[repr(C)]
struct RLimit {
    rlim_cur: c_ulong,
    rlim_max: c_ulong,
}

#[repr(C)]
struct DbusErrorBuf([usize; 16]);

impl DbusErrorBuf {
    fn zeroed() -> Self {
        Self([0; 16])
    }
}

#[repr(C)]
struct DbusIterBuf([usize; 24]);

impl DbusIterBuf {
    fn zeroed() -> Self {
        Self([0; 24])
    }
}

unsafe extern "C" {
    fn sched_setscheduler(pid: c_int, policy: c_int, param: *const SchedParam) -> c_int;
    fn getrlimit(resource: c_int, rlim: *mut RLimit) -> c_int;
    fn setrlimit(resource: c_int, rlim: *const RLimit) -> c_int;
    fn gettid() -> c_int;
}

type ErrorInitFn = unsafe extern "C" fn(*mut DbusErrorBuf);
type ErrorFreeFn = unsafe extern "C" fn(*mut DbusErrorBuf);
type ErrorIsSetFn = unsafe extern "C" fn(*const DbusErrorBuf) -> c_int;
type BusGetPrivateFn = unsafe extern "C" fn(c_int, *mut DbusErrorBuf) -> *mut c_void;
type ConnSetExitOnDisconnectFn = unsafe extern "C" fn(*mut c_void, c_int);
type ConnSendWithReplyAndBlockFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut DbusErrorBuf) -> *mut c_void;
type ConnCloseFn = unsafe extern "C" fn(*mut c_void);
type ConnUnrefFn = unsafe extern "C" fn(*mut c_void);
type MsgNewMethodCallFn =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *const c_char) -> *mut c_void;
type MsgIterInitAppendFn = unsafe extern "C" fn(*mut c_void, *mut DbusIterBuf);
type MsgIterAppendBasicFn = unsafe extern "C" fn(*mut DbusIterBuf, c_int, *const c_void) -> c_int;
type MsgIterInitFn = unsafe extern "C" fn(*mut c_void, *mut DbusIterBuf) -> c_int;
#[cfg(test)]
type MsgIterNextFn = unsafe extern "C" fn(*mut DbusIterBuf) -> c_int;
type MsgIterGetArgTypeFn = unsafe extern "C" fn(*mut DbusIterBuf) -> c_int;
type MsgIterRecurseFn = unsafe extern "C" fn(*mut DbusIterBuf, *mut DbusIterBuf);
type MsgIterGetBasicFn = unsafe extern "C" fn(*mut DbusIterBuf, *mut c_void);
type MsgUnrefFn = unsafe extern "C" fn(*mut c_void);

struct DbusApi {
    _lib: ManuallyDrop<libloading::Library>,
    error_init: ErrorInitFn,
    error_free: ErrorFreeFn,
    error_is_set: ErrorIsSetFn,
    bus_get_private: BusGetPrivateFn,
    conn_set_exit_on_disconnect: ConnSetExitOnDisconnectFn,
    conn_send_with_reply_and_block: ConnSendWithReplyAndBlockFn,
    conn_close: ConnCloseFn,
    conn_unref: ConnUnrefFn,
    msg_new_method_call: MsgNewMethodCallFn,
    msg_iter_init_append: MsgIterInitAppendFn,
    msg_iter_append_basic: MsgIterAppendBasicFn,
    msg_iter_init: MsgIterInitFn,
    #[cfg(test)]
    msg_iter_next: MsgIterNextFn,
    msg_iter_get_arg_type: MsgIterGetArgTypeFn,
    msg_iter_recurse: MsgIterRecurseFn,
    msg_iter_get_basic: MsgIterGetBasicFn,
    msg_unref: MsgUnrefFn,
}

// SAFETY: loaded function pointers stay valid for the process lifetime.
unsafe impl Send for DbusApi {}
unsafe impl Sync for DbusApi {}

impl DbusApi {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<DbusApi>> = OnceLock::new();
        API.get_or_init(Self::load).as_ref()
    }

    fn load() -> Option<Self> {
        // SAFETY: loading system libdbus-1 client library.
        unsafe {
            let lib = libloading::Library::new("libdbus-1.so.3").ok()?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    *lib.get::<$ty>($name).ok()?
                };
            }
            Some(Self {
                error_init: sym!(b"dbus_error_init\0", ErrorInitFn),
                error_free: sym!(b"dbus_error_free\0", ErrorFreeFn),
                error_is_set: sym!(b"dbus_error_is_set\0", ErrorIsSetFn),
                bus_get_private: sym!(b"dbus_bus_get_private\0", BusGetPrivateFn),
                conn_set_exit_on_disconnect: sym!(
                    b"dbus_connection_set_exit_on_disconnect\0",
                    ConnSetExitOnDisconnectFn
                ),
                conn_send_with_reply_and_block: sym!(
                    b"dbus_connection_send_with_reply_and_block\0",
                    ConnSendWithReplyAndBlockFn
                ),
                conn_close: sym!(b"dbus_connection_close\0", ConnCloseFn),
                conn_unref: sym!(b"dbus_connection_unref\0", ConnUnrefFn),
                msg_new_method_call: sym!(b"dbus_message_new_method_call\0", MsgNewMethodCallFn),
                msg_iter_init_append: sym!(b"dbus_message_iter_init_append\0", MsgIterInitAppendFn),
                msg_iter_append_basic: sym!(
                    b"dbus_message_iter_append_basic\0",
                    MsgIterAppendBasicFn
                ),
                msg_iter_init: sym!(b"dbus_message_iter_init\0", MsgIterInitFn),
                #[cfg(test)]
                msg_iter_next: sym!(b"dbus_message_iter_next\0", MsgIterNextFn),
                msg_iter_get_arg_type: sym!(
                    b"dbus_message_iter_get_arg_type\0",
                    MsgIterGetArgTypeFn
                ),
                msg_iter_recurse: sym!(b"dbus_message_iter_recurse\0", MsgIterRecurseFn),
                msg_iter_get_basic: sym!(b"dbus_message_iter_get_basic\0", MsgIterGetBasicFn),
                msg_unref: sym!(b"dbus_message_unref\0", MsgUnrefFn),
                _lib: ManuallyDrop::new(lib),
            })
        }
    }
}

struct DbusError {
    api: &'static DbusApi,
    buf: DbusErrorBuf,
}

impl DbusError {
    fn new(api: &'static DbusApi) -> Self {
        let mut buf = DbusErrorBuf::zeroed();
        // SAFETY: `buf` is larger than `DBusError`.
        unsafe { (api.error_init)(&mut buf) };
        Self { api, buf }
    }

    fn is_set(&self) -> bool {
        // SAFETY: initialized by `dbus_error_init`.
        unsafe { (self.api.error_is_set)(&self.buf) != 0 }
    }
}

impl Drop for DbusError {
    fn drop(&mut self) {
        // SAFETY: frees any allocated error strings once.
        unsafe { (self.api.error_free)(&mut self.buf) };
    }
}

struct DbusConnection {
    api: &'static DbusApi,
    ptr: *mut c_void,
}

impl Drop for DbusConnection {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: private connections must be closed before unref.
            unsafe {
                (self.api.conn_close)(self.ptr);
                (self.api.conn_unref)(self.ptr);
            }
        }
    }
}

struct DbusMessage {
    api: &'static DbusApi,
    ptr: *mut c_void,
}

impl Drop for DbusMessage {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: owned message reference released once.
            unsafe { (self.api.msg_unref)(self.ptr) };
        }
    }
}

fn clamped_priority(max_prio: i32) -> Option<u32> {
    (max_prio > 0).then(|| DEFAULT_RT_PRIORITY.min(max_prio as u32))
}

fn clamped_nice(min_nice: i32) -> i32 {
    DEFAULT_HIGH_NICE.max(min_nice).clamp(-20, 19)
}

fn clamped_rlimit(current_cur: c_ulong, current_max: c_ulong, max_usec: u64) -> (c_ulong, c_ulong) {
    let limit = max_usec as c_ulong;
    let new_max = current_max.min(limit);
    let new_cur = current_cur.min(new_max);
    (new_cur, new_max)
}

fn apply_rttime_limit(max_usec: u64) {
    if max_usec == 0 {
        return;
    }
    let mut rlim = RLimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: valid writable `rlimit` struct.
    if unsafe { getrlimit(RLIMIT_RTTIME, &mut rlim) } != 0 {
        return;
    }
    let (new_cur, new_max) = clamped_rlimit(rlim.rlim_cur, rlim.rlim_max, max_usec);
    let updated = RLimit {
        rlim_cur: new_cur,
        rlim_max: new_max,
    };
    // SAFETY: valid readable `rlimit` struct.
    let _ = unsafe { setrlimit(RLIMIT_RTTIME, &updated) };
}

fn call_rtkit_property(
    conn: &DbusConnection,
    property: &CStr,
    expected_type: c_int,
    out: *mut c_void,
) -> bool {
    let api = conn.api;
    let iface = c"org.freedesktop.RealtimeKit1";
    // SAFETY: static NUL-terminated strings and owned message handles.
    let msg_ptr = unsafe {
        (api.msg_new_method_call)(
            c"org.freedesktop.RealtimeKit1".as_ptr(),
            c"/org/freedesktop/RealtimeKit1".as_ptr(),
            c"org.freedesktop.DBus.Properties".as_ptr(),
            c"Get".as_ptr(),
        )
    };
    if msg_ptr.is_null() {
        return false;
    }
    let msg = DbusMessage { api, ptr: msg_ptr };
    let mut iter = DbusIterBuf::zeroed();
    let iface_ptr = iface.as_ptr();
    let prop_ptr = property.as_ptr();
    // SAFETY: `DBUS_TYPE_STRING` expects a pointer to `*const c_char`.
    unsafe {
        (api.msg_iter_init_append)(msg.ptr, &mut iter);
        if (api.msg_iter_append_basic)(
            &mut iter,
            DBUS_TYPE_STRING,
            (&raw const iface_ptr).cast::<c_void>(),
        ) == 0
            || (api.msg_iter_append_basic)(
                &mut iter,
                DBUS_TYPE_STRING,
                (&raw const prop_ptr).cast::<c_void>(),
            ) == 0
        {
            return false;
        }
    }
    let mut err = DbusError::new(api);
    // SAFETY: blocking call with short timeout on private system bus connection.
    let reply_ptr = unsafe {
        (api.conn_send_with_reply_and_block)(conn.ptr, msg.ptr, DBUS_TIMEOUT_MS, &mut err.buf)
    };
    if reply_ptr.is_null() || err.is_set() {
        if !reply_ptr.is_null() {
            unsafe { (api.msg_unref)(reply_ptr) };
        }
        return false;
    }
    let reply = DbusMessage {
        api,
        ptr: reply_ptr,
    };
    let mut reply_iter = DbusIterBuf::zeroed();
    let mut variant_iter = DbusIterBuf::zeroed();
    // SAFETY: checks variant and inner type before writing to `out`.
    unsafe {
        if (api.msg_iter_init)(reply.ptr, &mut reply_iter) == 0
            || (api.msg_iter_get_arg_type)(&mut reply_iter) != DBUS_TYPE_VARIANT
        {
            return false;
        }
        (api.msg_iter_recurse)(&mut reply_iter, &mut variant_iter);
        if (api.msg_iter_get_arg_type)(&mut variant_iter) != expected_type {
            return false;
        }
        (api.msg_iter_get_basic)(&mut variant_iter, out);
    }
    true
}

fn call_rtkit_thread(
    conn: &DbusConnection,
    method: &CStr,
    tid: u64,
    arg_type: c_int,
    arg_ptr: *const c_void,
) -> bool {
    let api = conn.api;
    // SAFETY: static NUL-terminated strings and owned message handles.
    let msg_ptr = unsafe {
        (api.msg_new_method_call)(
            c"org.freedesktop.RealtimeKit1".as_ptr(),
            c"/org/freedesktop/RealtimeKit1".as_ptr(),
            c"org.freedesktop.RealtimeKit1".as_ptr(),
            method.as_ptr(),
        )
    };
    if msg_ptr.is_null() {
        return false;
    }
    let msg = DbusMessage { api, ptr: msg_ptr };
    let mut iter = DbusIterBuf::zeroed();
    // SAFETY: appends `tid` (`u64`) and the second scalar argument matching `arg_type`.
    unsafe {
        (api.msg_iter_init_append)(msg.ptr, &mut iter);
        if (api.msg_iter_append_basic)(&mut iter, DBUS_TYPE_UINT64, (&raw const tid).cast()) == 0
            || (api.msg_iter_append_basic)(&mut iter, arg_type, arg_ptr) == 0
        {
            return false;
        }
    }
    let mut err = DbusError::new(api);
    // SAFETY: blocking call with short timeout on private system bus connection.
    let reply_ptr = unsafe {
        (api.conn_send_with_reply_and_block)(conn.ptr, msg.ptr, DBUS_TIMEOUT_MS, &mut err.buf)
    };
    let ok = !reply_ptr.is_null() && !err.is_set();
    if !reply_ptr.is_null() {
        unsafe { (api.msg_unref)(reply_ptr) };
    }
    ok
}

fn promote_via_rtkit() {
    let Some(api) = DbusApi::get() else {
        return;
    };
    // SAFETY: thread id of the calling OS thread.
    let tid = unsafe { gettid() };
    if tid <= 0 {
        return;
    }
    let mut err = DbusError::new(api);
    // SAFETY: private connection so we never interfere with other D-Bus users in-process.
    let conn_ptr = unsafe { (api.bus_get_private)(DBUS_BUS_SYSTEM, &mut err.buf) };
    if conn_ptr.is_null() || err.is_set() {
        if !conn_ptr.is_null() {
            unsafe {
                (api.conn_close)(conn_ptr);
                (api.conn_unref)(conn_ptr);
            }
        }
        return;
    }
    // SAFETY: disable process exit on bus disconnect immediately.
    unsafe { (api.conn_set_exit_on_disconnect)(conn_ptr, 0) };
    let conn = DbusConnection { api, ptr: conn_ptr };

    let mut max_prio: i32 = 0;
    let has_max_prio = call_rtkit_property(
        &conn,
        c"MaxRealtimePriority",
        DBUS_TYPE_INT32,
        (&raw mut max_prio).cast(),
    );
    let mut rttime_max: i64 = 0;
    let rttime_usec = if call_rtkit_property(
        &conn,
        c"RTTimeUSecMax",
        DBUS_TYPE_INT64,
        (&raw mut rttime_max).cast(),
    ) && rttime_max > 0
    {
        rttime_max as u64
    } else {
        DEFAULT_RTTIME_USEC_MAX
    };
    let mut min_nice: i32 = DEFAULT_HIGH_NICE;
    let _ = call_rtkit_property(
        &conn,
        c"MinNiceLevel",
        DBUS_TYPE_INT32,
        (&raw mut min_nice).cast(),
    );

    apply_rttime_limit(rttime_usec);

    let tid_u64 = tid as u64;
    let prio_cap = if has_max_prio {
        max_prio
    } else {
        DEFAULT_RT_PRIORITY as i32
    };
    if let Some(priority) = clamped_priority(prio_cap)
        && call_rtkit_thread(
            &conn,
            c"MakeThreadRealtime",
            tid_u64,
            DBUS_TYPE_UINT32,
            (&raw const priority).cast(),
        )
    {
        return;
    }
    let nice = clamped_nice(min_nice);
    let _ = call_rtkit_thread(
        &conn,
        c"MakeThreadHighPriority",
        tid_u64,
        DBUS_TYPE_INT32,
        (&raw const nice).cast(),
    );
}

/// Promotes the calling audio thread to real-time priority (`SCHED_FIFO`), or
/// falls back to RTKit over the system D-Bus (and high-priority nice level).
pub fn promote_audio_thread() {
    let param = SchedParam {
        sched_priority: DEFAULT_RT_PRIORITY as c_int,
    };
    // SAFETY: promotes only the calling thread (`pid == 0`) with `SCHED_RESET_ON_FORK`.
    if unsafe { sched_setscheduler(0, SCHED_FIFO | SCHED_RESET_ON_FORK, &param) } == 0 {
        return;
    }
    promote_via_rtkit();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn priority_nice_and_rlimit_clamping() {
        assert_eq!(clamped_priority(0), None);
        assert_eq!(clamped_priority(-5), None);
        assert_eq!(clamped_priority(10), Some(10));
        assert_eq!(clamped_priority(99), Some(DEFAULT_RT_PRIORITY));

        assert_eq!(clamped_nice(-20), DEFAULT_HIGH_NICE);
        assert_eq!(clamped_nice(-5), -5);
        assert_eq!(clamped_nice(30), 19);
        assert_eq!(clamped_nice(-40), DEFAULT_HIGH_NICE);

        assert_eq!(
            clamped_rlimit(c_ulong::MAX, c_ulong::MAX, 200_000),
            (200_000, 200_000)
        );
        assert_eq!(clamped_rlimit(50_000, 100_000, 200_000), (50_000, 100_000));
        assert_eq!(
            clamped_rlimit(300_000, 400_000, 200_000),
            (200_000, 200_000)
        );
    }

    #[test]
    fn libdbus_method_call_round_trips_arguments() {
        let Some(api) = DbusApi::get() else {
            return;
        };
        let iface = CString::new("org.freedesktop.RealtimeKit1").unwrap();
        let prop = CString::new("MaxRealtimePriority").unwrap();
        let tid: u64 = 123_456_789;
        let prio: u32 = 17;

        // SAFETY: constructs and inspects a local message without touching D-Bus.
        let msg_ptr = unsafe {
            (api.msg_new_method_call)(
                c"org.freedesktop.RealtimeKit1".as_ptr(),
                c"/org/freedesktop/RealtimeKit1".as_ptr(),
                c"org.freedesktop.RealtimeKit1".as_ptr(),
                c"Test".as_ptr(),
            )
        };
        assert!(!msg_ptr.is_null());
        let msg = DbusMessage { api, ptr: msg_ptr };
        let iface_ptr = iface.as_ptr();
        let prop_ptr = prop.as_ptr();
        let mut append = DbusIterBuf::zeroed();
        unsafe {
            (api.msg_iter_init_append)(msg.ptr, &mut append);
            assert_ne!(
                (api.msg_iter_append_basic)(
                    &mut append,
                    DBUS_TYPE_STRING,
                    (&raw const iface_ptr).cast(),
                ),
                0
            );
            assert_ne!(
                (api.msg_iter_append_basic)(
                    &mut append,
                    DBUS_TYPE_STRING,
                    (&raw const prop_ptr).cast(),
                ),
                0
            );
            assert_ne!(
                (api.msg_iter_append_basic)(&mut append, DBUS_TYPE_UINT64, (&raw const tid).cast()),
                0
            );
            assert_ne!(
                (api.msg_iter_append_basic)(
                    &mut append,
                    DBUS_TYPE_UINT32,
                    (&raw const prio).cast(),
                ),
                0
            );
        }

        let mut read = DbusIterBuf::zeroed();
        let mut got_iface: *const c_char = std::ptr::null();
        let mut got_prop: *const c_char = std::ptr::null();
        let mut got_tid: u64 = 0;
        let mut got_prio: u32 = 0;
        unsafe {
            assert_ne!((api.msg_iter_init)(msg.ptr, &mut read), 0);
            assert_eq!((api.msg_iter_get_arg_type)(&mut read), DBUS_TYPE_STRING);
            (api.msg_iter_get_basic)(&mut read, (&raw mut got_iface).cast());
            assert_ne!((api.msg_iter_next)(&mut read), 0);
            assert_eq!((api.msg_iter_get_arg_type)(&mut read), DBUS_TYPE_STRING);
            (api.msg_iter_get_basic)(&mut read, (&raw mut got_prop).cast());
            assert_ne!((api.msg_iter_next)(&mut read), 0);
            assert_eq!((api.msg_iter_get_arg_type)(&mut read), DBUS_TYPE_UINT64);
            (api.msg_iter_get_basic)(&mut read, (&raw mut got_tid).cast());
            assert_ne!((api.msg_iter_next)(&mut read), 0);
            assert_eq!((api.msg_iter_get_arg_type)(&mut read), DBUS_TYPE_UINT32);
            (api.msg_iter_get_basic)(&mut read, (&raw mut got_prio).cast());
            assert_eq!(
                CStr::from_ptr(got_iface).to_str().unwrap(),
                "org.freedesktop.RealtimeKit1"
            );
            assert_eq!(
                CStr::from_ptr(got_prop).to_str().unwrap(),
                "MaxRealtimePriority"
            );
        }
        assert_eq!(got_tid, tid);
        assert_eq!(got_prio, prio);
    }
}
