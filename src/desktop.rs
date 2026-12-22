//! How VibeFuse lives on the desktop: one copy per user, the login item, the
//! tray and, on macOS, the Dock icon.

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub mod instance {
    //! One VibeFuse per user. The first start holds a lock file and listens; a
    //! later start (the user opening the app while it sits in the tray) asks it
    //! to show its window and exits. The listener is a Unix socket next to the
    //! lock, a named pipe on Windows.

    use std::fs::File;
    use std::thread;
    use std::time::{Duration, Instant};

    const SHOW: &[u8] = b"show";
    /// How long a later start keeps trying while the first one is starting up.
    const CONNECT_PATIENCE: Duration = Duration::from_secs(3);

    /// Held by the running instance for its whole life.
    pub struct Instance {
        _lock: Option<File>,
    }

    /// Becomes the running instance and calls `on_show` (on a background
    /// thread) whenever a later start asks for the window. Returns `None` when
    /// another instance runs; it has been asked to show its window if `show`.
    pub fn claim(show: bool, on_show: impl Fn() + Send + 'static) -> Option<Instance> {
        let Some(dir) = crate::settings::app_dir() else {
            // Nowhere to coordinate: just run.
            return Some(Instance { _lock: None });
        };
        let _ = std::fs::create_dir_all(&dir);
        let lock = match File::create(dir.join("instance.lock")) {
            Ok(file) => file,
            Err(_) => return Some(Instance { _lock: None }),
        };
        match lock.try_lock() {
            Ok(()) => {
                platform::listen(on_show);
                Some(Instance { _lock: Some(lock) })
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if show {
                    let start = Instant::now();
                    while platform::send(SHOW).is_err() && start.elapsed() < CONNECT_PATIENCE {
                        thread::sleep(Duration::from_millis(100));
                    }
                }
                None
            }
            // Locks are not supported here: run without the guard.
            Err(std::fs::TryLockError::Error(_)) => Some(Instance { _lock: None }),
        }
    }

    fn spawn(name: &str, body: impl FnOnce() + Send + 'static) {
        let _ = thread::Builder::new().name(name.into()).spawn(body);
    }

    #[cfg(unix)]
    mod platform {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::path::PathBuf;

        use super::*;

        fn socket() -> Option<PathBuf> {
            Some(crate::settings::app_dir()?.join("instance.sock"))
        }

        pub fn listen(on_show: impl Fn() + Send + 'static) {
            let Some(path) = socket() else { return };
            // Left over from a crash; the lock says nobody else uses it.
            let _ = std::fs::remove_file(&path);
            let Ok(listener) = UnixListener::bind(&path) else {
                return;
            };
            spawn("vibefuse-instance", move || {
                for mut stream in listener.incoming().map_while(Result::ok) {
                    let mut request = [0; 16];
                    let n = stream.read(&mut request).unwrap_or(0);
                    if request[..n].starts_with(SHOW) {
                        on_show();
                    }
                }
            });
        }

        pub fn send(request: &[u8]) -> std::io::Result<()> {
            let path = socket().ok_or(std::io::ErrorKind::NotFound)?;
            UnixStream::connect(path)?.write_all(request)
        }
    }

    #[cfg(windows)]
    mod platform {
        use std::io::Write;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;

        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{PIPE_ACCESS_INBOUND, ReadFile};
        use windows_sys::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
            PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        };

        use super::*;

        /// Pipes are machine-wide: the user's name keeps sessions apart.
        fn name() -> String {
            let user = std::env::var("USERNAME").unwrap_or_default();
            format!(r"\\.\pipe\VibeFuse-{user}")
        }

        pub fn listen(on_show: impl Fn() + Send + 'static) {
            let wide: Vec<u16> = std::ffi::OsStr::new(&name())
                .encode_wide()
                .chain(Some(0))
                .collect();
            spawn("vibefuse-instance", move || {
                loop {
                    // SAFETY: plain Win32 calls; the handle is closed below.
                    unsafe {
                        let pipe = CreateNamedPipeW(
                            wide.as_ptr(),
                            PIPE_ACCESS_INBOUND,
                            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                            PIPE_UNLIMITED_INSTANCES,
                            0,
                            64,
                            0,
                            ptr::null(),
                        );
                        if pipe == INVALID_HANDLE_VALUE {
                            return;
                        }
                        let connected = ConnectNamedPipe(pipe, ptr::null_mut()) != 0
                            || GetLastError() == ERROR_PIPE_CONNECTED;
                        if connected {
                            let mut request = [0u8; 16];
                            let mut read = 0u32;
                            let ok = ReadFile(
                                pipe,
                                request.as_mut_ptr(),
                                request.len() as u32,
                                &mut read,
                                ptr::null_mut(),
                            ) != 0;
                            if ok && request[..read as usize].starts_with(SHOW) {
                                on_show();
                            }
                            DisconnectNamedPipe(pipe);
                        }
                        CloseHandle(pipe);
                    }
                }
            });
        }

        pub fn send(request: &[u8]) -> std::io::Result<()> {
            use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

            // Grant foreground activation rights to the running instance before
            // asking it to open its window.
            // SAFETY: plain Win32 call with no pointers.
            unsafe {
                AllowSetForegroundWindow(ASFW_ANY);
            }
            std::fs::OpenOptions::new()
                .write(true)
                .open(name())?
                .write_all(request)
        }
    }
}

pub mod autostart {
    //! Starting VibeFuse at login, in the tray without a window: a LaunchAgent
    //! on macOS, the `Run` key of the registry on Windows. Switching it only
    //! changes the registration; the running app is left alone.

    use std::path::PathBuf;

    use crate::tr;

    /// The argument the login item starts the app with.
    pub const BACKGROUND: &str = "--background";

    /// The detail line of the setting.
    pub fn description() -> String {
        if cfg!(target_os = "macos") {
            tr!("Starts hidden in the menu bar.")
        } else {
            tr!("Starts hidden in the tray.")
        }
    }

    fn executable() -> Result<PathBuf, String> {
        std::env::current_exe().map_err(|e| format!("no path to the program: {e}"))
    }

    #[cfg(not(windows))]
    fn write(path: &std::path::Path, text: &str) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, text).map_err(|e| e.to_string())
    }

    #[cfg(not(windows))]
    fn remove(path: Option<PathBuf>) -> Result<(), String> {
        match path {
            Some(path) if path.exists() => std::fs::remove_file(path).map_err(|e| e.to_string()),
            _ => Ok(()),
        }
    }

    #[cfg(target_os = "macos")]
    mod platform {
        use super::*;

        const LABEL: &str = "cc.yeru.vibefuse.login";

        fn plist() -> Option<PathBuf> {
            Some(
                dirs::home_dir()?
                    .join("Library/LaunchAgents")
                    .join(format!("{LABEL}.plist")),
            )
        }

        pub fn is_enabled() -> bool {
            plist().is_some_and(|path| path.exists())
        }

        /// launchd reads the file at the next login; loading it now would start
        /// a second copy.
        pub fn enable() -> Result<(), String> {
            let path = plist().ok_or("no home folder")?;
            let exe = executable()?;
            let escape = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            };
            let text = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
    	<key>Label</key>
    	<string>{LABEL}</string>
    	<key>ProgramArguments</key>
    	<array>
    		<string>{}</string>
    		<string>{BACKGROUND}</string>
    	</array>
    	<key>RunAtLoad</key>
    	<true/>
    	<key>LimitLoadToSessionType</key>
    	<string>Aqua</string>
    	<key>ProcessType</key>
    	<string>Interactive</string>
    </dict>
    </plist>
    "#,
                escape(&exe.to_string_lossy())
            );
            write(&path, &text)
        }

        pub fn disable() -> Result<(), String> {
            remove(plist())
        }
    }

    /// Through the registry's own functions: a hidden `reg.exe` writing to
    /// the `Run` key is what antivirus heuristics look for in malware.
    #[cfg(windows)]
    mod platform {
        use std::ptr;

        use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_ANY, RegDeleteKeyValueW, RegGetValueW,
            RegSetKeyValueW,
        };

        use super::*;

        const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
        const VALUE: &str = "VibeFuse";

        use super::super::wide;

        fn checked(code: u32) -> Result<(), String> {
            match code {
                0 => Ok(()),
                code => Err(std::io::Error::from_raw_os_error(code as i32).to_string()),
            }
        }

        pub fn is_enabled() -> bool {
            let (key, value) = (wide(KEY), wide(VALUE));
            // SAFETY: only asks whether the value is there.
            let code = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_ANY,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            code == 0
        }

        pub fn enable() -> Result<(), String> {
            let (key, value) = (wide(KEY), wide(VALUE));
            let command = wide(&format!("\"{}\" {BACKGROUND}", executable()?.display()));
            // SAFETY: the data is the command with its NUL, sized in bytes.
            checked(unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    REG_SZ,
                    command.as_ptr().cast(),
                    (command.len() * 2) as u32,
                )
            })
        }

        pub fn disable() -> Result<(), String> {
            let (key, value) = (wide(KEY), wide(VALUE));
            // SAFETY: plain Win32 call with NUL-terminated names.
            match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) } {
                ERROR_FILE_NOT_FOUND => Ok(()),
                code => checked(code),
            }
        }
    }

    #[cfg(target_os = "linux")]
    mod platform {
        use super::*;

        fn desktop_file() -> Option<PathBuf> {
            Some(
                dirs::config_dir()?
                    .join("autostart")
                    .join("vibefuse.desktop"),
            )
        }

        pub(super) fn escape_exec(path: &str) -> String {
            let mut out = String::with_capacity(path.len());
            for ch in path.chars() {
                if matches!(ch, '\\' | '"' | '`' | '$') {
                    out.push('\\');
                }
                out.push(ch);
            }
            out
        }

        pub(super) fn desktop_entry(exe: &std::path::Path) -> String {
            let escaped = escape_exec(&exe.to_string_lossy());
            format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=VibeFuse\n\
                 Comment=Control panel for the Arturia MiniFuse 1\n\
                 Exec=\"{escaped}\" {BACKGROUND}\n\
                 Icon=cc.yeru.vibefuse\n\
                 Terminal=false\n\
                 Categories=AudioVideo;Audio;Mixer;\n\
                 StartupWMClass=cc.yeru.vibefuse\n\
                 X-GNOME-Autostart-enabled=true\n"
            )
        }

        pub(super) fn is_hidden(text: &str) -> bool {
            text.lines().any(|line| line.trim() == "Hidden=true")
        }

        pub fn is_enabled() -> bool {
            let Some(path) = desktop_file() else {
                return false;
            };
            std::fs::read_to_string(path).is_ok_and(|text| !is_hidden(&text))
        }

        pub fn enable() -> Result<(), String> {
            let path = desktop_file().ok_or("no config folder")?;
            let exe = executable()?;
            write(&path, &desktop_entry(&exe))
        }

        pub fn disable() -> Result<(), String> {
            remove(desktop_file())
        }

        #[cfg(test)]
        mod tests {
            use super::*;
            use std::path::Path;

            #[test]
            fn desktop_entry_escapes_exec_and_flags_background() {
                let entry = desktop_entry(Path::new("/opt/My Apps/vibe\"$`\\fuse"));
                assert!(
                    entry.contains("Exec=\"/opt/My Apps/vibe\\\"\\$\\`\\\\fuse\" --background")
                );
                assert!(entry.contains("StartupWMClass=cc.yeru.vibefuse"));
                assert!(entry.contains("X-GNOME-Autostart-enabled=true"));
            }

            #[test]
            fn hidden_entry_counts_as_disabled() {
                assert!(!is_hidden("[Desktop Entry]\nName=VibeFuse\n"));
                assert!(is_hidden("[Desktop Entry]\nHidden=true\n"));
                assert!(is_hidden("[Desktop Entry]\n  Hidden=true  \n"));
            }
        }
    }

    pub use platform::{disable, enable, is_enabled};
}

#[cfg(target_os = "macos")]
pub mod dock {
    //! macOS: the Dock icon is there only while the window is, and opening the
    //! app again (Finder, Spotlight, Launchpad) while it sits in the menu bar
    //! brings the window back. winit handles neither, so this talks to AppKit.

    use std::sync::OnceLock;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject};
    use objc2::{AllocAnyThread, MainThreadMarker, define_class, msg_send, sel};

    /// `NSApplicationActivationPolicyRegular` and `…Accessory`.
    const POLICY_REGULAR: isize = 0;
    const POLICY_ACCESSORY: isize = 1;
    /// The "reopen application" Apple Event: `kCoreEventClass`, `kAEReopenApplication`.
    const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
    const REOPEN_APPLICATION: u32 = u32::from_be_bytes(*b"rapp");

    static ON_REOPEN: OnceLock<fn()> = OnceLock::new();

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "VibeFuseReopenHandler"]
        struct ReopenHandler;

        impl ReopenHandler {
            #[unsafe(method(handleReopen:withReplyEvent:))]
            fn handle_reopen(&self, _event: &AnyObject, _reply: &AnyObject) {
                if let Some(reopen) = ON_REOPEN.get() {
                    reopen();
                }
            }
        }
    );

    /// The app object; AppKit may only be used from the main thread (tests run
    /// elsewhere).
    fn application() -> Option<Retained<AnyObject>> {
        MainThreadMarker::new()?;
        let class = AnyClass::get(c"NSApplication")?;
        // SAFETY: `sharedApplication` returns the app object, creating it if needed.
        unsafe { msg_send![class, sharedApplication] }
    }

    /// Shows or hides the Dock icon; showing it also brings the app to the front.
    pub fn show_in_dock(visible: bool) {
        let Some(app) = application() else { return };
        let policy = if visible {
            POLICY_REGULAR
        } else {
            POLICY_ACCESSORY
        };
        // SAFETY: documented NSApplication methods, on the main thread.
        unsafe {
            let _: bool = msg_send![&*app, setActivationPolicy: policy];
            if visible {
                let _: () = msg_send![&*app, activateIgnoringOtherApps: true];
            }
        }
    }

    /// Calls `reopen` when the app is opened again while it runs. Call once the
    /// event loop runs: AppKit installs its own handler while launching.
    pub fn on_reopen(reopen: fn()) {
        if ON_REOPEN.set(reopen).is_err() {
            return;
        }
        let Some(class) = AnyClass::get(c"NSAppleEventManager") else {
            return;
        };
        // SAFETY: a plain NSObject subclass; the handler lives as long as the
        // process (forgotten below), as the event manager does not retain it.
        unsafe {
            let handler: Retained<ReopenHandler> = msg_send![ReopenHandler::alloc(), init];
            let manager: Option<Retained<AnyObject>> = msg_send![class, sharedAppleEventManager];
            if let Some(manager) = manager {
                let _: () = msg_send![
                    &*manager,
                    setEventHandler: &*handler,
                    andSelector: sel!(handleReopen:withReplyEvent:),
                    forEventClass: CORE_EVENT_CLASS,
                    andEventID: REOPEN_APPLICATION
                ];
            }
            std::mem::forget(handler);
        }
    }
}

#[cfg(windows)]
pub mod window {
    //! Bringing a VibeFuse window reliably above other windows on Windows.

    use std::ptr;

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, HWND_NOTOPMOST,
        HWND_TOPMOST, IsIconic, SW_RESTORE, SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SetForegroundWindow, SetWindowPos, ShowWindow,
    };

    /// Raises `hwnd` above other windows and activates it, restoring it first
    /// only when minimized.
    pub fn bring_to_front(hwnd: HWND) {
        if hwnd.is_null() {
            return;
        }
        // SAFETY: `hwnd` is a live top-level window on the UI thread; all
        // parameters passed to the Win32 calls below are valid for this call.
        unsafe {
            // Avoid SW_RESTORE on a non-minimized window so a maximized window
            // keeps its maximized state.
            let show = if IsIconic(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            ShowWindow(hwnd, show);

            if SetForegroundWindow(hwnd) == 0 {
                let foreground = GetForegroundWindow();
                let fg_thread = if foreground.is_null() {
                    0
                } else {
                    GetWindowThreadProcessId(foreground, ptr::null_mut())
                };
                let our_thread = GetCurrentThreadId();
                let attached = fg_thread != 0
                    && fg_thread != our_thread
                    && AttachThreadInput(fg_thread, our_thread, 1) != 0;
                BringWindowToTop(hwnd);
                SetForegroundWindow(hwnd);
                if attached {
                    AttachThreadInput(fg_thread, our_thread, 0);
                }
            }

            if GetForegroundWindow() != hwnd {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
                SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
                SetForegroundWindow(hwnd);
                BringWindowToTop(hwnd);
            } else {
                BringWindowToTop(hwnd);
            }
        }
    }
}

#[cfg(windows)]
pub mod tray {
    //! Native Windows tray icon on a real top-level hidden window.
    //!
    //! Slint's built-in Windows tray uses a message-only window (`HWND_MESSAGE`),
    //! which never receives `TaskbarCreated` broadcasts, and does not retry when
    //! `Shell_NotifyIconW(NIM_ADD)` fails at boot before Explorer is ready.

    use std::cell::Cell;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use windows_sys::Win32::Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, ChangeWindowMessageFilterEx, CreateIconFromResourceEx, CreatePopupMenu,
        CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, FindWindowW,
        GWLP_USERDATA, GetCursorPos, GetWindowLongPtrW, HICON, IMAGE_ICON, IsHungAppWindow,
        KillTimer, LR_DEFAULTCOLOR, LR_DEFAULTSIZE, LoadImageW, MF_SEPARATOR, MF_STRING,
        MSGFLT_ALLOW, PostMessageW, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
        SetTimer, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL,
        WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
    };

    use super::wide;
    use crate::tr;

    pub(crate) const TRAY_PNG: &[u8] = include_bytes!("../assets/tray-color.png");
    const TRAY_UID: u32 = 1;
    const RETRY_TIMER_ID: usize = 1;
    const RETRY_INTERVAL_MS: u32 = 1_500;
    const WATCHDOG_TIMER_ID: usize = 2;
    const WATCHDOG_INTERVAL_MS: u32 = 15_000;
    const MENU_SHOW: usize = 1;
    const MENU_HIDE: usize = 2;
    const MENU_QUIT: usize = 3;
    const CLASS_NAME: &str = "VibeFuseTrayWindow";

    fn taskbar_created_message() -> u32 {
        static MSG: AtomicU32 = AtomicU32::new(0);
        let cached = MSG.load(Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        let name = wide("TaskbarCreated");
        // SAFETY: NUL-terminated static message name.
        let id = unsafe { RegisterWindowMessageW(name.as_ptr()) };
        if id != 0 {
            MSG.store(id, Ordering::Relaxed);
        }
        id
    }

    fn tray_callback_message() -> u32 {
        static MSG: AtomicU32 = AtomicU32::new(0);
        let cached = MSG.load(Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        let name = wide("VibeFuseTrayIcon");
        // SAFETY: NUL-terminated static message name.
        let id = unsafe { RegisterWindowMessageW(name.as_ptr()) };
        let resolved = if id != 0 { id } else { WM_APP + 1 };
        MSG.store(resolved, Ordering::Relaxed);
        resolved
    }

    fn ensure_class_registered(hinstance: HMODULE) -> Result<(), String> {
        static REGISTERED: AtomicBool = AtomicBool::new(false);
        if REGISTERED.load(Ordering::Acquire) {
            return Ok(());
        }
        let class = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: class.as_ptr(),
            ..WNDCLASSW::default()
        };
        // SAFETY: `class` lives for the call and `wnd_proc` is a valid proc.
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            // SAFETY: thread-local last error right after RegisterClassW.
            let error = unsafe { GetLastError() };
            if error != ERROR_CLASS_ALREADY_EXISTS {
                return Err(format!(
                    "failed to register tray window class: {}",
                    std::io::Error::from_raw_os_error(error as i32)
                ));
            }
        }
        REGISTERED.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn tip_buffer(text: &str) -> [u16; 128] {
        let mut buf = [0u16; 128];
        for (dst, code) in buf[..127].iter_mut().zip(text.encode_utf16()) {
            *dst = code;
        }
        buf
    }

    fn create_tray_icon(hinstance: HMODULE) -> HICON {
        // SAFETY: `TRAY_PNG` is static embedded PNG bytes; Vista+ user32 decodes
        // raw PNG icon payloads directly in CreateIconFromResourceEx.
        let from_png = unsafe {
            CreateIconFromResourceEx(
                TRAY_PNG.as_ptr(),
                TRAY_PNG.len() as u32,
                1,
                0x0003_0000,
                0,
                0,
                LR_DEFAULTCOLOR,
            )
        };
        if !from_png.is_null() {
            return from_png;
        }
        // Fallback to resource ID 1 embedded by build.rs via MAKEINTRESOURCEW(1).
        // SAFETY: `hinstance` is the current module and resource 1 is the app icon.
        unsafe {
            LoadImageW(
                hinstance,
                ptr::without_provenance(1),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE,
            )
        }
    }

    fn shell_tray_hwnd() -> HWND {
        let class = wide("Shell_TrayWnd");
        // SAFETY: NUL-terminated window class name.
        unsafe { FindWindowW(class.as_ptr(), ptr::null()) }
    }

    struct Inner {
        hwnd: HWND,
        hicon: HICON,
        window_open: Cell<bool>,
        added: Cell<bool>,
        last_taskbar: Cell<HWND>,
        retry_timer_active: Cell<bool>,
        menu_open: Cell<bool>,
        on_open: fn(),
        on_hide: fn(),
        on_quit: fn(),
    }

    impl Inner {
        fn notify(&self, message: u32) -> bool {
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_UID,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: tray_callback_message(),
                hIcon: self.hicon,
                szTip: tip_buffer("VibeFuse"),
                ..NOTIFYICONDATAW::default()
            };
            // SAFETY: `data` is fully initialized with valid `hwnd` and `hicon`.
            unsafe { Shell_NotifyIconW(message, &data) != 0 }
        }

        fn notify_tip(&self) -> bool {
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_UID,
                uFlags: NIF_TIP,
                szTip: tip_buffer("VibeFuse"),
                ..NOTIFYICONDATAW::default()
            };
            // SAFETY: `data` has a valid `hwnd`, `uID`, and NUL-terminated tip.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
        }

        fn mark_present(&self) {
            self.added.set(true);
            self.last_taskbar.set(shell_tray_hwnd());
            if self.retry_timer_active.replace(false) {
                // SAFETY: `hwnd` is owned by `Inner` and stays alive until Drop.
                unsafe {
                    KillTimer(self.hwnd, RETRY_TIMER_ID);
                }
            }
        }

        fn mark_missing(&self) {
            self.added.set(false);
            if !self.retry_timer_active.replace(true) {
                // SAFETY: `hwnd` is owned by `Inner` and pumps via the UI loop.
                unsafe {
                    SetTimer(self.hwnd, RETRY_TIMER_ID, RETRY_INTERVAL_MS, None);
                }
            }
        }

        fn try_add(&self) {
            if shell_tray_hwnd().is_null() {
                self.last_taskbar.set(ptr::null_mut());
                self.mark_missing();
                return;
            }
            if self.notify(NIM_ADD) || self.notify(NIM_MODIFY) {
                self.mark_present();
            } else {
                self.mark_missing();
            }
        }

        fn on_taskbar_created(&self) {
            if self.notify(NIM_ADD) || self.notify(NIM_MODIFY) {
                self.mark_present();
            } else {
                self.mark_missing();
            }
        }

        fn watchdog_tick(&self) {
            let taskbar = shell_tray_hwnd();
            if taskbar.is_null() {
                self.last_taskbar.set(ptr::null_mut());
                self.mark_missing();
                return;
            }
            if !self.added.get() || taskbar != self.last_taskbar.get() {
                self.try_add();
                return;
            }
            // Only probe Explorer when it is responsive so a hung shell never blocks UI.
            // SAFETY: `taskbar` is a top-level HWND just retrieved from FindWindowW.
            if unsafe { IsHungAppWindow(taskbar) } == 0 && !self.notify_tip() {
                self.try_add();
            }
        }
    }

    /// Native Windows system tray icon that recovers across late Explorer boot
    /// and taskbar restarts.
    pub struct WindowsTray {
        inner: Box<Inner>,
    }

    impl WindowsTray {
        /// Creates the hidden top-level helper window, registers the tray icon
        /// (retrying automatically if Explorer is not ready yet), and arms the
        /// shell watchdog.
        pub fn new(on_open: fn(), on_hide: fn(), on_quit: fn()) -> Result<Self, String> {
            // SAFETY: `lpModuleName == NULL` returns the current executable module.
            let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
            if hinstance.is_null() {
                return Err("failed to obtain module handle for tray window".to_owned());
            }
            ensure_class_registered(hinstance)?;
            let taskbar_msg = taskbar_created_message();
            let _ = tray_callback_message();

            let class = wide(CLASS_NAME);
            // Must be a top-level window (NULL parent, not HWND_MESSAGE) so
            // Explorer's TaskbarCreated broadcast reaches wnd_proc.
            // SAFETY: `class` is registered above and NUL-terminated.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                )
            };
            if hwnd.is_null() {
                // SAFETY: thread-local error right after CreateWindowExW.
                let err = std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32);
                return Err(format!("failed to create tray window: {err}"));
            }

            if taskbar_msg != 0 {
                // SAFETY: allow TaskbarCreated even across UIPI elevation boundaries.
                unsafe {
                    ChangeWindowMessageFilterEx(hwnd, taskbar_msg, MSGFLT_ALLOW, ptr::null_mut());
                }
            }

            let hicon = create_tray_icon(hinstance);
            if hicon.is_null() {
                // SAFETY: `hwnd` was created above and has no Inner attached yet.
                unsafe {
                    DestroyWindow(hwnd);
                }
                return Err("failed to create tray icon".to_owned());
            }

            let inner = Box::new(Inner {
                hwnd,
                hicon,
                window_open: Cell::new(false),
                added: Cell::new(false),
                last_taskbar: Cell::new(ptr::null_mut()),
                retry_timer_active: Cell::new(false),
                menu_open: Cell::new(false),
                on_open,
                on_hide,
                on_quit,
            });

            // SAFETY: `inner` stays heap-pinned until Drop clears GWLP_USERDATA
            // and destroys `hwnd`.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw const *inner) as isize);
                SetTimer(hwnd, WATCHDOG_TIMER_ID, WATCHDOG_INTERVAL_MS, None);
            }

            inner.try_add();
            Ok(Self { inner })
        }

        pub fn set_window_open(&self, open: bool) {
            self.inner.window_open.set(open);
        }

        /// Verifies the tray icon is currently registered and re-adds it if lost.
        pub fn ensure_present(&self) {
            let taskbar = shell_tray_hwnd();
            if taskbar.is_null() {
                self.inner.last_taskbar.set(ptr::null_mut());
                self.inner.mark_missing();
                return;
            }
            let needs_readd = !self.inner.added.get()
                || taskbar != self.inner.last_taskbar.get()
                // SAFETY: `taskbar` is a top-level HWND returned by FindWindowW.
                || (unsafe { IsHungAppWindow(taskbar) } == 0 && !self.inner.notify_tip());
            if needs_readd {
                self.inner.try_add();
            }
        }
    }

    impl Drop for WindowsTray {
        fn drop(&mut self) {
            // SAFETY: constructed and dropped on the UI thread; zeroing USERDATA
            // and destroying `hwnd` ensures `wnd_proc` never dereferences `Inner`
            // once `self.inner` is freed.
            unsafe {
                SetWindowLongPtrW(self.inner.hwnd, GWLP_USERDATA, 0);
                if self.inner.retry_timer_active.get() {
                    KillTimer(self.inner.hwnd, RETRY_TIMER_ID);
                }
                KillTimer(self.inner.hwnd, WATCHDOG_TIMER_ID);
                self.inner.notify(NIM_DELETE);
                DestroyWindow(self.inner.hwnd);
                if !self.inner.hicon.is_null() {
                    DestroyIcon(self.inner.hicon);
                }
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: GWLP_USERDATA holds either 0 or a valid pinned `*const Inner`
        // for the lifetime of `hwnd`.
        let inner = || unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Inner).as_ref() };

        if msg == tray_callback_message() && wparam == TRAY_UID as usize {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                if let Some(inner) = inner() {
                    show_popup_menu(hwnd, inner);
                }
            } else if event == WM_LBUTTONUP
                && let Some(inner) = inner()
                && !inner.menu_open.get()
            {
                // SAFETY: claim foreground rights from the click context before
                // opening or raising the app window.
                unsafe {
                    SetForegroundWindow(hwnd);
                }
                (inner.on_open)();
            }
            return 0;
        }

        if msg == WM_TIMER {
            if wparam == RETRY_TIMER_ID {
                if let Some(inner) = inner() {
                    inner.try_add();
                }
                return 0;
            }
            if wparam == WATCHDOG_TIMER_ID {
                if let Some(inner) = inner() {
                    inner.watchdog_tick();
                }
                return 0;
            }
        }

        let taskbar_msg = taskbar_created_message();
        if taskbar_msg != 0 && msg == taskbar_msg {
            if let Some(inner) = inner() {
                inner.on_taskbar_created();
            }
            return 0;
        }

        // SAFETY: forward all other messages to DefWindowProcW.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn show_popup_menu(hwnd: HWND, inner: &Inner) {
        if inner.menu_open.replace(true) {
            return;
        }
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is stack-allocated and mutable.
        if unsafe { GetCursorPos(&mut pt) } == 0 {
            inner.menu_open.set(false);
            return;
        }
        // SAFETY: CreatePopupMenu returns a new menu handle or null on failure.
        let hmenu = unsafe { CreatePopupMenu() };
        if hmenu.is_null() {
            inner.menu_open.set(false);
            return;
        }

        let (toggle_id, toggle_label) = if inner.window_open.get() {
            (MENU_HIDE, tr!("Hide VibeFuse"))
        } else {
            (MENU_SHOW, tr!("Show VibeFuse"))
        };
        let toggle_wide = wide(&toggle_label);
        let quit_wide = wide(&tr!("Quit"));

        // SAFETY: all strings are NUL-terminated UTF-16 and `hmenu` is valid.
        let cmd = unsafe {
            AppendMenuW(hmenu, MF_STRING, toggle_id, toggle_wide.as_ptr());
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(hmenu, MF_STRING, MENU_QUIT, quit_wide.as_ptr());

            // Q135788: foreground the owner before TrackPopupMenu so clicking outside
            // dismisses the popup menu cleanly.
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                hmenu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                0,
                hwnd,
                ptr::null(),
            );
            DestroyMenu(hmenu);
            PostMessageW(hwnd, WM_NULL, 0, 0);
            cmd as usize
        };

        inner.menu_open.set(false);

        match cmd {
            MENU_SHOW => {
                // SAFETY: restore foreground right after menu dismissal before raising.
                unsafe {
                    SetForegroundWindow(hwnd);
                }
                (inner.on_open)();
            }
            MENU_HIDE => (inner.on_hide)(),
            MENU_QUIT => (inner.on_quit)(),
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
pub mod window {
    //! Raising the VibeFuse window on Linux compositors that expose an IPC
    //! focus command (Hyprland).

    use std::process::{Command, Stdio};

    /// Asks Hyprland to focus this process's window when running under Hyprland.
    /// Supports both Hyprland 0.57+ Lua IPC (`hyprctl eval`) and older classic
    /// `hyprctl dispatch focuswindow`.
    pub fn bring_to_front() {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
            return;
        }
        let pid = std::process::id();
        let _ = std::thread::Builder::new()
            .name("vibefuse-focus".into())
            .spawn(move || {
                let lua = format!("hl.dispatch(hl.dsp.focus({{ window = \"pid:{pid}\" }}))");
                let ok = Command::new("hyprctl")
                    .args(["eval", &lua])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if !ok {
                    let target = format!("pid:{pid}");
                    let _ = Command::new("hyprctl")
                        .args(["dispatch", "focuswindow", &target])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            });
    }
}

#[cfg(target_os = "linux")]
pub mod tray {
    //! Native Linux StatusNotifierItem tray via `ksni` with
    //! `assume_sni_available(true)` so autostart works even when VibeFuse
    //! launches before the panel / watcher (e.g. `noctalia`, Waybar) is ready.

    use std::cell::RefCell;
    use std::io::Cursor;

    use ksni::blocking::{Handle, TrayMethods};

    use crate::tr;

    const TRAY_PNG: &[u8] = include_bytes!("../assets/tray-color.png");

    pub(crate) fn decode_tray_icon() -> Result<ksni::Icon, String> {
        let mut decoder = png::Decoder::new(Cursor::new(TRAY_PNG));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder.read_info().map_err(|e| format!("tray png: {e}"))?;
        let mut buf = vec![
            0u8;
            reader
                .output_buffer_size()
                .ok_or("tray png buffer too large")?
        ];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|e| format!("tray png frame: {e}"))?;
        let mut data = buf[..info.buffer_size()].to_vec();
        if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
            return Err(format!(
                "unexpected tray png format: {:?} {:?}",
                info.color_type, info.bit_depth
            ));
        }
        for pixel in data.as_chunks_mut::<4>().0 {
            // RGBA -> ARGB (network byte order as required by SNI IconPixmap).
            pixel.rotate_right(1);
        }
        Ok(ksni::Icon {
            width: info.width as i32,
            height: info.height as i32,
            data,
        })
    }

    struct TrayService {
        icon: ksni::Icon,
        window_open: bool,
        on_open: fn(),
        on_hide: fn(),
        on_quit: fn(),
    }

    impl ksni::Tray for TrayService {
        fn id(&self) -> String {
            "vibefuse".into()
        }

        fn category(&self) -> ksni::Category {
            ksni::Category::Hardware
        }

        fn title(&self) -> String {
            "VibeFuse".into()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: "VibeFuse".into(),
                ..Default::default()
            }
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icon.clone()]
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            let on_open = self.on_open;
            let _ = slint::invoke_from_event_loop(on_open);
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            let (toggle_label, toggle_cb) = if self.window_open {
                (tr!("Hide VibeFuse"), self.on_hide)
            } else {
                (tr!("Show VibeFuse"), self.on_open)
            };
            let on_quit = self.on_quit;
            vec![
                ksni::menu::StandardItem {
                    label: toggle_label,
                    activate: Box::new(move |_tray: &mut Self| {
                        let _ = slint::invoke_from_event_loop(toggle_cb);
                    }),
                    ..Default::default()
                }
                .into(),
                ksni::MenuItem::Separator,
                ksni::menu::StandardItem {
                    label: tr!("Quit"),
                    activate: Box::new(move |_tray: &mut Self| {
                        let _ = slint::invoke_from_event_loop(on_quit);
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub struct LinuxTray {
        handle: RefCell<Option<Handle<TrayService>>>,
    }

    impl LinuxTray {
        pub fn new(on_open: fn(), on_hide: fn(), on_quit: fn()) -> Result<Self, String> {
            let icon = decode_tray_icon()?;
            let service = TrayService {
                icon,
                window_open: false,
                on_open,
                on_hide,
                on_quit,
            };
            let handle = match service.assume_sni_available(true).spawn() {
                Ok(handle) => Some(handle),
                Err(error) => {
                    eprintln!("tray unavailable: {error}");
                    None
                }
            };
            Ok(Self {
                handle: RefCell::new(handle),
            })
        }

        pub fn set_window_open(&self, open: bool) {
            if let Some(handle) = self.handle.borrow().as_ref() {
                handle.update(move |tray| tray.window_open = open);
            }
        }

        pub fn refresh(&self) {
            if let Some(handle) = self.handle.borrow().as_ref() {
                handle.update(|_| {});
            }
        }
    }

    impl Drop for LinuxTray {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.borrow_mut().take() {
                handle.shutdown();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn embedded_tray_icon_decodes_to_argb() {
            let icon = decode_tray_icon().expect("tray PNG must decode");
            assert!(icon.width > 0 && icon.height > 0);
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn wide_appends_single_nul() {
        assert_eq!(wide("abc"), vec![b'a' as u16, b'b' as u16, b'c' as u16, 0]);
        assert_eq!(wide(""), vec![0]);
    }

    #[test]
    fn tray_tip_buffer_handles_ascii_cyrillic_and_truncation() {
        let short = tray::tip_buffer("VibeFuse");
        assert_eq!(&short[..8], &[86, 105, 98, 101, 70, 117, 115, 101]);
        assert_eq!(short[8], 0);

        let cyrillic = tray::tip_buffer("ВайбФьюз");
        assert_eq!(cyrillic[8], 0);
        assert_ne!(cyrillic[0], 0);

        let long = "x".repeat(200);
        let truncated = tray::tip_buffer(&long);
        assert_eq!(truncated[126], b'x' as u16);
        assert_eq!(truncated[127], 0);
    }

    #[test]
    fn embedded_tray_png_has_valid_header() {
        assert!(tray::TRAY_PNG.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
