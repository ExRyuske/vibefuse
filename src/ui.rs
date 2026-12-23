//! Slint front end.
//!
//! The app lives in the tray; the window is created when it is opened and
//! dropped when it is closed, so a closed window costs no memory for its
//! renderer. The device thread posts events into the UI event loop; the
//! controller below keeps the model and pushes it into the window, if there
//! is one. Nothing animates and unchanged values are not pushed, so the
//! window only draws a frame when something visible changed, and an idle
//! panel costs nothing.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::desktop::{autostart, instance};
use crate::device::demo::DemoBus;
use crate::device::protocol::{Inputs, Mix, MixControl, Param, RawState, meter as slot};
use crate::device::sls::{self, Names, Sls, SlsControl};
use crate::device::worker::{self, Command, Event, Pace, Restoration, Restore};
use crate::device::{self, Asio, DeviceInfo, SampleRate};
use crate::firmware::{self, Version};
use crate::fx::{self, Effects};
use crate::i18n::{self, Language};
use crate::settings::presets::{self, Snapshot};
use crate::settings::{self, Accent, FirmwareCheck, Settings};
use crate::tr;
use crate::update;

slint::include_modules!();

/// How long device readings are ignored for a control after the user moved
/// it, so polling does not fight a drag in progress.
const EDIT_GRACE: Duration = Duration::from_millis(800);
const SAVE_DELAY: Duration = Duration::from_secs(1);
const MESSAGE_TTL: Duration = Duration::from_secs(8);
/// How long the device thread may take for its first report.
const WORKER_PATIENCE: Duration = Duration::from_secs(8);

const STATUS_SEARCHING: i32 = 0;
const STATUS_STORAGE: i32 = 1;
const STATUS_UNAVAILABLE: i32 = 2;
const STATUS_CONNECTED: i32 = 3;

/// The firmware is looked up on Arturia's site at most this often.
const FIRMWARE_CHECK_PERIOD: u64 = 24 * 60 * 60;
/// What [`parse_number`] returns for text that is not a number.
const NOT_A_NUMBER: f32 = -1.0e9;

/// Names of the device's own loopback channels, for the sources they share
/// with the software mixer (Input 1, Main 1/2 = USB 1-2, Virtual 3/4 = USB 3-4).
const LOOPBACK_NAMES: [&str; 3] = ["Input 1", "USB 1-2", "USB 3-4"];
/// The mixes as the tabs name them; the driver's names are longer.
const TAB_NAMES: [&str; sls::MIXES] = ["Monitor & Phones", "Mix 3/4", "Mix 5/6"];

/// A channel name in the current language.
fn channel_name(name: &str) -> String {
    if name == "Input 1" {
        tr!("Input 1")
    } else {
        name.to_owned()
    }
}

/// Whether `text` is just one of the names a source has anyway, in any
/// language.
fn is_default_name(source: usize, text: &str) -> bool {
    let text = text.trim().to_lowercase();
    let mut defaults = vec![sls::SOURCE_NAMES[source].to_owned()];
    defaults.extend(LOOPBACK_NAMES.get(source).map(|&name| name.to_owned()));
    if source == sls::INPUT_1 {
        defaults.extend(["Input 1".to_owned(), "Вход 1".to_owned()]);
    }
    defaults.iter().any(|d| d.to_lowercase() == text)
}

/// How the app starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// With the window open.
    Window,
    /// In the tray only (the login item).
    Tray,
    /// With a simulated device: `windows` the Windows driver with its
    /// software mixer, otherwise the bare device. Runs beside a real copy.
    Demo { windows: bool },
}

/// Runs the app until the user quits it from the tray. Returns at once if
/// another copy runs: that one shows its window instead.
pub fn run(start: Start) -> Result<(), slint::PlatformError> {
    let demo = match start {
        Start::Demo { windows } => Some(windows),
        _ => None,
    };
    let _instance = if demo.is_none() {
        let on_show = || {
            let _ = slint::invoke_from_event_loop(show_window);
        };
        match instance::claim(start == Start::Window, on_show) {
            Some(instance) => Some(instance),
            None => return Ok(()),
        }
    } else {
        None
    };
    // Before the device thread starts: it reports through the event loop,
    // which only exists once there is a backend.
    select_backend()?;

    // Slint draws with FemtoVG on OpenGL and falls back to software rendering
    // when no GPU is available.
    let (bus, restore): (Box<dyn device::Bus>, Restore) = match demo {
        Some(windows) => (
            Box::new(DemoBus::new(windows)),
            Box::new(|_, _, mixer| Restoration {
                writes: Vec::new(),
                mixer: mixer.then(Sls::default),
            }),
        ),
        None => (device::system_bus(), Box::new(settings::restore)),
    };
    let pace = if start == Start::Tray {
        Pace::Background
    } else {
        Pace::Visible
    };
    let (commands, worker_handle) = worker::spawn_joinable(bus, restore, pace, move |event| {
        slint::invoke_from_event_loop(move || {
            with(|c| c.on_event(event));
        })
        .is_ok()
    });
    CONTROLLER.with(|c| *c.borrow_mut() = Some(Controller::new(commands, demo.is_some())));
    // The device thread reports at once unless the driver or USB bus hangs.
    Timer::single_shot(WORKER_PATIENCE, || {
        with(|c| {
            if !c.heard_from_worker {
                c.status = STATUS_UNAVAILABLE;
                c.status_text = device::unresponsive();
                c.push();
            }
        });
    });
    let language = with(|c| c.settings.language).unwrap_or_default();
    i18n::set(language);

    let tray = TrayHandle::new(show_window, hide_window, quit_app)?;
    with(|c| c.tray = Some(tray.clone()));
    if start != Start::Tray {
        show_window();
    }
    // Plug-ins load once the event loop runs when effects are active at start;
    // otherwise opening the Effects page loads them on demand.
    if with(|c| c.effects_needed_at_start()).unwrap_or(false) {
        Timer::single_shot(Duration::ZERO, || {
            with(Controller::load_effects);
        });
    }

    #[cfg(target_os = "linux")]
    let _signals = shutdown_signal::install();

    slint::run_event_loop_until_quit()?;
    with(|c| {
        c.flush();
        c.tray = None;
    });
    drop(tray);
    CONTROLLER.with(|c| *c.borrow_mut() = None);
    let _ = worker_handle.join();
    Ok(())
}

#[cfg(target_os = "linux")]
mod shutdown_signal {
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::thread::{self, JoinHandle};

    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;

    static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    unsafe extern "C" {
        fn pipe(fds: *mut c_int) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn close(fd: c_int) -> c_int;
        fn signal(signum: c_int, handler: extern "C" fn(c_int)) -> usize;
    }

    extern "C" fn handle_signal(_sig: c_int) {
        let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: write(2) on a pipe fd is async-signal-safe.
            unsafe {
                let _ = write(fd, (&raw const byte).cast(), 1);
            }
        }
    }

    pub struct Guard {
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let fd = SIGNAL_WRITE_FD.swap(-1, Ordering::Relaxed);
            if fd >= 0 {
                // SAFETY: closing the write end wakes the watcher thread with EOF.
                unsafe {
                    let _ = close(fd);
                }
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub fn install() -> Option<Guard> {
        let mut fds = [0 as c_int; 2];
        // SAFETY: `fds` points to two writable c_int slots.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        if SIGNAL_WRITE_FD
            .compare_exchange(-1, write_fd, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            // SAFETY: valid fds returned by pipe(2).
            unsafe {
                let _ = close(read_fd);
                let _ = close(write_fd);
            }
            return None;
        }
        let handle = thread::Builder::new()
            .name("vibefuse-signal".into())
            .spawn(move || {
                let mut byte: u8 = 0;
                // SAFETY: `read_fd` is owned by this thread until read returns <= 0.
                let n = unsafe { read(read_fd, (&raw mut byte).cast(), 1) };
                unsafe {
                    let _ = close(read_fd);
                }
                if n > 0 {
                    let _ = slint::invoke_from_event_loop(super::quit_app);
                }
            })
            .ok();
        let Some(handle) = handle else {
            SIGNAL_WRITE_FD.store(-1, Ordering::Relaxed);
            // SAFETY: valid fds returned by pipe(2).
            unsafe {
                let _ = close(read_fd);
                let _ = close(write_fd);
            }
            return None;
        };
        // SAFETY: registering an async-signal-safe handler for SIGINT/SIGTERM.
        unsafe {
            let _ = signal(SIGINT, handle_signal);
            let _ = signal(SIGTERM, handle_signal);
        }
        Some(Guard {
            thread: Some(handle),
        })
    }
}

struct TrayHandle {
    #[cfg(windows)]
    inner: Rc<crate::desktop::tray::WindowsTray>,
    #[cfg(target_os = "linux")]
    inner: Rc<crate::desktop::tray::LinuxTray>,
}

impl Clone for TrayHandle {
    fn clone(&self) -> Self {
        Self {
            inner: Rc::clone(&self.inner),
        }
    }
}

impl TrayHandle {
    fn new(on_open: fn(), on_hide: fn(), on_quit: fn()) -> Result<Self, slint::PlatformError> {
        #[cfg(windows)]
        let tray = crate::desktop::tray::WindowsTray::new(on_open, on_hide, on_quit)
            .map_err(slint::PlatformError::Other)?;
        #[cfg(target_os = "linux")]
        let tray = crate::desktop::tray::LinuxTray::new(on_open, on_hide, on_quit)
            .map_err(slint::PlatformError::Other)?;
        Ok(Self {
            inner: Rc::new(tray),
        })
    }

    fn set_window_open(&self, open: bool) {
        self.inner.set_window_open(open);
    }

    fn refresh(&self) {
        #[cfg(target_os = "linux")]
        self.inner.refresh();
    }

    #[cfg(windows)]
    fn ensure_present(&self) {
        self.inner.ensure_present();
    }
}

fn quit_app() {
    with(Controller::flush);
    let _ = slint::quit_event_loop();
}

fn select_backend() -> Result<(), slint::PlatformError> {
    slint::BackendSelector::new().select()?;
    #[cfg(target_os = "linux")]
    let _ = slint::set_xdg_app_id("cc.yeru.vibefuse");
    Ok(())
}

/// Opens the window, or brings it to the front.
fn show_window() {
    let existing = with(|c| c.app.as_ref().map(ComponentHandle::clone_strong)).flatten();
    let app = match existing {
        Some(app) => app,
        None => {
            let app = match App::new() {
                Ok(app) => app,
                Err(error) => {
                    eprintln!("the window did not open: {error}");
                    return;
                }
            };
            i18n::sync();
            connect(&app);
            with(|c| c.attach(app.clone_strong()));
            app
        }
    };
    if app.window().is_minimized() {
        app.window().set_minimized(false);
    }
    if let Err(error) = app.show() {
        eprintln!("the window did not open: {error}");
        return;
    }
    #[cfg(windows)]
    with(|c| {
        if let Some(tray) = &c.tray {
            tray.ensure_present();
        }
    });
    bring_to_front(&app);
}

/// Raises the window above other windows, waiting until winit creates it if
/// newly opened.
fn bring_to_front(app: &App) {
    use slint::winit_030::WinitWindowAccessor;

    if app.window().with_winit_window(raise_winit_window).is_some() {
        return;
    }
    let weak = app.as_weak();
    let _ = slint::spawn_local(async move {
        let window = {
            let Some(app) = weak.upgrade() else {
                return;
            };
            match app.window().winit_window().await {
                Ok(window) => window,
                Err(_) => return,
            }
        };
        if weak.upgrade().is_some() && with(|c| c.app.is_some()).unwrap_or(false) {
            raise_winit_window(&window);
        }
        // Release the Arc immediately: holding a winit::Window keeps it visible
        // if Slint hides it while a reference still exists.
        drop(window);
    });
}

fn raise_winit_window(window: &slint::winit_030::winit::window::Window) {
    if window.is_minimized().unwrap_or(false) {
        window.set_minimized(false);
    }
    #[cfg(windows)]
    {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        if let Ok(handle) = window.window_handle()
            && let RawWindowHandle::Win32(win32) = handle.as_raw()
        {
            crate::desktop::window::bring_to_front(win32.hwnd.get() as _);
            return;
        }
        window.focus_window();
    }
    #[cfg(target_os = "linux")]
    {
        window.focus_window();
        crate::desktop::window::bring_to_front();
    }
}

/// Hides the window from the tray menu, as if it was closed.
fn hide_window() {
    if let Some(Some(app)) = with(|c| c.app.as_ref().map(ComponentHandle::clone_strong)) {
        let _ = app.hide();
    }
    close_window();
}

/// The window was closed: the app goes on in the tray, and the window is
/// dropped once Slint is done closing it.
fn close_window() {
    if let Some(Some(app)) = with(Controller::detach) {
        Timer::single_shot(Duration::ZERO, move || drop(app));
    }
    #[cfg(windows)]
    with(|c| {
        if let Some(tray) = &c.tray {
            tray.ensure_present();
        }
    });
}

thread_local! {
    static CONTROLLER: RefCell<Option<Controller>> = const { RefCell::new(None) };
}

/// Runs `f` on the controller. Never hold this across a file dialog: some
/// platforms run the event loop inside it.
fn with<R>(f: impl FnOnce(&mut Controller) -> R) -> Option<R> {
    CONTROLLER.with(|c| c.borrow_mut().as_mut().map(f))
}

/// Reads a number the way people type it: `-6,5`, `−6`, `-6 dB`.
fn parse_number(text: &str) -> f32 {
    let text = text
        .trim()
        .trim_end_matches(|c: char| c.is_alphabetic() || c.is_whitespace())
        .replace(',', ".")
        .replace('\u{2212}', "-");
    match text.parse::<f32>() {
        Ok(value) if value.is_finite() => value,
        _ => NOT_A_NUMBER,
    }
}

#[cfg(target_os = "linux")]
fn handler_refresh_pipewire_quantum() {
    with(|c| {
        c.pipewire_quantum = if c.demo {
            None
        } else {
            crate::device::linux_audio::pipewire_quantum()
        };
        c.push();
    });
}

/// Wires a freshly created window to the controller.
fn connect(app: &App) {
    app.global::<Numbers>().on_parse(|text| parse_number(&text));
    let names: Vec<SharedString> = TAB_NAMES.iter().map(|&n| n.into()).collect();
    app.set_mix_names(ModelRc::new(VecModel::from(names)));
    if let Some(sources) = with(|c| c.sources.clone()) {
        app.set_sources(ModelRc::from(sources));
    }
    app.set_version(env!("CARGO_PKG_VERSION").into());
    #[cfg(target_os = "linux")]
    {
        app.set_linux_audio(true);
        app.on_refresh_pipewire_quantum(handler_refresh_pipewire_quantum);
        app.on_pipewire_quantum_selected(|index| {
            with(|c| c.pick_pipewire_quantum(index));
        });
        app.on_fx_buffer_selected(|index| {
            with(|c| {
                let frames = if index == 0 {
                    None
                } else if let Some(&frames) = index
                    .checked_sub(1)
                    .and_then(index_of)
                    .and_then(|i| fx::output::BUFFER_SIZES.get(i))
                {
                    Some(frames)
                } else {
                    return;
                };
                if c.settings.effects.buffer_frames != frames {
                    c.settings.effects.buffer_frames = frames;
                    c.schedule_save();
                    c.push();
                }
            });
        });
    }
    app.window().on_close_requested(|| {
        close_window();
        slint::CloseRequestResponse::HideWindow
    });

    let handler = |f: fn(&mut Controller)| {
        move || {
            with(f);
        }
    };
    app.on_toggle_inst(handler(|c| {
        c.inputs.inst = !c.inputs.inst;
        c.write_input(Param::InputInst, c.inputs.inst);
    }));
    app.on_toggle_phantom(handler(|c| {
        c.inputs.phantom = !c.inputs.phantom;
        c.write_input(Param::Input48V, c.inputs.phantom);
    }));
    app.on_toggle_direct(handler(|c| {
        c.inputs.direct_monitor = !c.inputs.direct_monitor;
        c.write_input(Param::DirectMonitor, c.inputs.direct_monitor);
    }));
    app.on_toggle_loopback(handler(|c| {
        c.mix_control(MixControl::Enabled(!c.mix.enabled))
    }));
    app.on_toggle_to_usb12(handler(|c| {
        c.mix_control(MixControl::ToUsb12(!c.mix.to_usb12))
    }));
    app.on_toggle_to_outputs(handler(|c| {
        c.mix_control(MixControl::ToOutputs(!c.mix.to_outputs))
    }));
    app.on_leave_storage(handler(|c| c.send(Command::LeaveStorageMode)));
    app.on_check_firmware(handler(Controller::check_firmware));
    app.on_toggle_autostart(handler(Controller::toggle_autostart));
    app.on_open_firmware_page(handler(|c| {
        if let Err(error) = firmware::open_page() {
            c.fail(error);
        }
    }));
    app.on_check_app_update(handler(Controller::check_app_update));
    app.on_open_app_update_page(handler(|c| {
        if let Err(error) = update::open_page() {
            c.fail(error);
        }
    }));
    app.on_toggle_asio_safe(handler(|c| {
        if let Some(asio) = c.asio.clone() {
            c.set_asio(asio.size, !asio.safe_mode);
        }
    }));

    app.on_asio_size_selected(|index| {
        with(|c| {
            let asio = c.asio.clone();
            if let Some((asio, &size)) = asio
                .as_ref()
                .and_then(|a| Some((a, a.sizes.get(index_of(index)?)?)))
            {
                c.set_asio(size, asio.safe_mode);
            }
        });
    });
    app.on_mix_selected(|index| {
        with(|c| {
            if let Some(index) = index_of(index).filter(|&i| i < sls::MIXES) {
                c.mix_tab = index;
            }
            c.push();
        });
    });
    app.on_source_level(|source, db| {
        with(|c| {
            if let Some(source) = source_of(source) {
                let mix = c.mix_tab;
                c.sls_control(SlsControl::Level { mix, source, db });
            }
        });
    });
    app.on_source_pan(|source, pan| {
        with(|c| {
            if let Some(source) = source_of(source) {
                let mix = c.mix_tab;
                c.sls_control(SlsControl::Pan { mix, source, pan });
            }
        });
    });
    app.on_source_mono(|source| {
        with(|c| {
            if let Some(source) = source_of(source) {
                let mix = c.mix_tab;
                let mono = !c.sls.mixes[mix].sources[source].mono;
                c.sls_control(SlsControl::Mono { mix, source, mono });
            }
        });
    });
    app.on_source_mute(|source| {
        with(|c| {
            if let Some(source) = source_of(source) {
                let mix = c.mix_tab;
                let muted = !c.sls.mixes[mix].sources[source].muted;
                c.sls_control(SlsControl::Mute { mix, source, muted });
            }
        });
    });
    app.on_renamed(|source, text| {
        with(|c| {
            if let Some(source) = source_of(source) {
                c.rename(source, &text);
            }
        });
    });
    app.on_mix_level_changed(|db| {
        with(|c| {
            let mix = c.mix_tab;
            c.sls_control(SlsControl::Output { mix, db });
        });
    });
    app.on_level_changed(|strip, db| {
        let control = match strip {
            0 => MixControl::Input1Level(db),
            1 => MixControl::Usb12Level(db),
            2 => MixControl::Usb34Level(db),
            _ => MixControl::OutputLevel(db),
        };
        with(|c| c.mix_control(control));
    });
    app.on_pan_changed(|pan| {
        with(|c| c.mix_control(MixControl::Input1Pan(pan)));
    });
    app.on_mute_clicked(|strip| {
        with(|c| {
            let control = match strip {
                0 => MixControl::Input1Mute(!c.mix.input1.muted),
                1 => MixControl::Usb12Mute(!c.mix.usb12.muted),
                _ => MixControl::Usb34Mute(!c.mix.usb34.muted),
            };
            c.mix_control(control);
        });
    });
    app.on_accent_selected(|index| {
        let Some(index) = index_of(index) else { return };
        let accent = Accent::PRESETS
            .get(index)
            .copied()
            .unwrap_or(Accent::Custom);
        with(|c| {
            c.settings.accent = accent;
            c.schedule_save();
            c.push();
        });
    });
    app.on_accent_hex_edited(|text| {
        with(|c| {
            let color = parse_hex_color(&text);
            // Digits on the way to six are fine while typing.
            let digits = text.trim().trim_start_matches('#');
            let typing = digits.len() < 6 && digits.chars().all(|c| c.is_ascii_hexdigit());
            c.accent_hex_valid = color.is_some() || typing;
            if let Some([r, g, b]) = color {
                c.settings.custom_accent = format!("#{r:02x}{g:02x}{b:02x}");
                c.settings.accent = Accent::Custom;
                c.schedule_save();
            }
            c.push();
        });
    });
    app.on_language_selected(|index| {
        if let Some(&language) = index_of(index).and_then(|i| Language::ALL.get(i)) {
            with(|c| c.set_language(language));
        }
    });
    app.on_rate_selected(|index| {
        with(|c| {
            if let Some(&rate) = index_of(index).and_then(|i| c.rates.get(i)) {
                c.send(Command::SetSampleRate(rate));
            }
            c.push();
        });
    });

    app.on_fx_opened(handler(|c| {
        c.load_effects();
        if c.fx_selected.is_none() && !c.effects.slots().is_empty() {
            c.fx_selected = Some(0);
        }
        fx::output::refresh();
        c.pull_fx_output();
        c.push();
    }));
    app.on_fx_toggle(handler(|c| {
        let on = !c.effects.enabled();
        c.effects.set_enabled(on);
        c.schedule_save();
        c.push();
        if !on && c.fx_outputs.is_empty() {
            fx::output::refresh();
            if c.pull_fx_output() {
                c.push();
            }
        }
    }));
    app.on_fx_select(|index| {
        with(|c| {
            c.fx_selected = index_of(index).filter(|&i| i < c.effects.slots().len());
            c.fx_adding = false;
            c.push();
        });
    });
    app.on_fx_bypass(|index| {
        with(|c| {
            if let Some(i) = index_of(index)
                && let Some(slot) = c.effects.slots().get(i)
            {
                let bypassed = !slot.entry.bypassed;
                c.effects.set_bypassed(i, bypassed);
                c.schedule_save();
            }
            c.push();
        });
    });
    app.on_fx_edit(|index| {
        with(|c| {
            if let Some(i) = index_of(index) {
                c.fx_selected = Some(i);
                if let Err(error) = c.effects.open_editor(i) {
                    c.notify(error);
                }
            }
            c.push();
        });
    });
    app.on_fx_move(|index, by| {
        with(|c| {
            if let Some(i) = index_of(index) {
                c.effects.shift(i, by as isize);
                let to = i.saturating_add_signed(by as isize);
                if to < c.effects.slots().len() {
                    c.fx_selected = Some(to);
                }
                c.schedule_save();
            }
            c.push();
        });
    });
    app.on_fx_reorder(|from, to| {
        with(|c| {
            if let (Some(from), Some(to)) = (index_of(from), index_of(to))
                && c.effects.move_slot(from, to)
            {
                c.fx_selected = Some(to);
                c.fx_adding = false;
                c.schedule_save();
                c.push();
            }
        });
    });
    app.on_fx_remove(|index| {
        with(|c| {
            if let Some(i) = index_of(index) {
                c.effects.remove(i);
                let count = c.effects.slots().len();
                c.fx_selected = (count > 0).then(|| i.min(count - 1));
                c.schedule_save();
            }
            c.push();
        });
    });
    app.on_fx_param(|row, value| {
        with(|c| c.set_fx_param(row, value));
    });
    app.on_fx_param_typed(|row, text| {
        with(|c| c.type_fx_param(row, &text));
    });
    app.on_fx_output_selected(|row| {
        with(|c| c.pick_fx_output(row));
    });
    app.on_fx_add(handler(|c| c.show_library(false)));
    app.on_fx_rescan(handler(|c| c.show_library(true)));
    app.on_fx_cancel_add(handler(|c| {
        c.fx_adding = false;
        c.push();
    }));
    app.on_fx_pick(|row| {
        with(|c| c.pick_effect(row));
    });
    app.on_fx_search_changed(|query| {
        with(|c| {
            c.fx_search = query.to_string();
            c.refresh_fx_library();
            c.push();
        });
    });
    app.on_fx_folder_toggle(|folder| {
        with(|c| {
            let folder = folder.to_string();
            let key = fx_library_vendor_key(&folder);
            if c.fx_search_expanded.remove(&key) {
                c.fx_library_expanded.remove(&key);
            } else if !c.fx_library_expanded.remove(&key) {
                c.fx_library_expanded.insert(key);
            }
            c.push();
        });
    });
    app.on_fx_add_folder(|| {
        let Some(folder) = rfd::FileDialog::new()
            .set_title(tr!("Folder with plug-ins"))
            .pick_folder()
        else {
            return;
        };
        with(|c| c.add_fx_folder(folder));
    });
    app.on_fx_import(|| {
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr!("Import effects"))
            .add_filter(tr!("Effects chain"), &[fx::CHAIN_EXTENSION])
            .pick_file()
        else {
            return;
        };
        with(|c| c.import_effects(path));
    });
    app.on_fx_export(|| {
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr!("Export effects"))
            .add_filter(tr!("Effects chain"), &[fx::CHAIN_EXTENSION])
            .set_file_name(format!("{}.{}", tr!("Effects"), fx::CHAIN_EXTENSION))
            .save_file()
        else {
            return;
        };
        with(|c| c.export_effects(path));
    });

    app.on_import_settings(|| {
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr!("Import settings"))
            .add_filter(tr!("MiniFuse preset"), &[presets::EXTENSION])
            .add_filter(tr!("MiniFuse Control Center settings"), &["xml"])
            .pick_file()
        else {
            return;
        };
        with(|c| c.import(path));
    });
    app.on_export_settings(|| {
        let name = with(|c| c.suggested_name()).unwrap_or_default();
        let Some(path) = rfd::FileDialog::new()
            .set_title(tr!("Export settings"))
            .add_filter(tr!("MiniFuse preset"), &[presets::EXTENSION])
            .set_file_name(name)
            .save_file()
        else {
            return;
        };
        with(|c| c.export(path));
    });
}

fn index_of(index: i32) -> Option<usize> {
    usize::try_from(index).ok()
}

fn source_of(index: i32) -> Option<usize> {
    index_of(index).filter(|&i| i < sls::SOURCES)
}

enum UpdateState {
    Unknown,
    Checking,
    Known(Version),
    Failed(String),
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// Peak meter ballistics: instant attack, steady fall.

const FLOOR_DB: f32 = -60.0;
const FALL_DB_PER_SECOND: f32 = 26.0;
/// Displayed values move in these steps, so a steady signal causes no
/// redraws at all.
const STEP_DB: f32 = 0.5;

#[derive(Debug, Clone, Copy)]
struct Meter {
    level_db: f32,
    updated_at: Instant,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            level_db: FLOOR_DB,
            updated_at: Instant::now(),
        }
    }
}

fn amplitude_to_db(amplitude: f32) -> f32 {
    if amplitude <= 0.0 {
        FLOOR_DB
    } else {
        (20.0 * amplitude.log10()).max(FLOOR_DB)
    }
}

impl Meter {
    fn feed(&mut self, amplitude: f32, now: Instant) {
        let db = amplitude_to_db(amplitude);
        let dt = now.duration_since(self.updated_at).as_secs_f32();
        self.updated_at = now;
        self.level_db = if db >= self.level_db {
            db
        } else {
            (self.level_db - FALL_DB_PER_SECOND * dt).max(db)
        };
    }

    /// Level for display, quantized to `STEP_DB`.
    fn display_db(&self) -> f32 {
        (self.level_db / STEP_DB).round() * STEP_DB
    }
}

/// Meter value as shown: the bar ends at -60 dB and moves in 0.5 dB steps,
/// so quiet channels cause no redraws.
fn meter_display(db: f32) -> f32 {
    (db.max(FLOOR_DB) * 2.0).round() / 2.0
}

/// What a source's meter shows: the driver measures it before the mixer, the
/// meter is after the fader of the selected mix, as in OBS. A channel then
/// never shows louder than its knob.
fn after_fader(db: f32, source: &sls::Source) -> f32 {
    meter_display(db + source.level_db)
}

struct Controller {
    /// The window, while it is open.
    app: Option<App>,
    tray: Option<TrayHandle>,
    commands: Sender<Command>,
    demo: bool,
    settings: Settings,
    status: i32,
    status_text: String,
    device: Option<DeviceInfo>,
    live: bool,
    inputs: Inputs,
    inputs_edited: Option<Instant>,
    mix: Mix,
    mix_edited: Option<Instant>,
    raw: Option<RawState>,
    meters: [Meter; 3],
    meters_paused: bool,
    rate: Option<SampleRate>,
    rates: Vec<u32>,
    /// The Windows driver's software mixer is available.
    mixer: bool,
    sls: Sls,
    mix_tab: usize,
    sls_meters: sls::Meters,
    sources: Rc<VecModel<SourceView>>,
    names: Names,
    autostart: bool,
    /// The device thread has reported at least once.
    heard_from_worker: bool,
    /// The last text typed as the accent color was one.
    accent_hex_valid: bool,
    asio: Option<Asio>,
    asio_sizes: Vec<u32>,
    #[cfg(target_os = "linux")]
    pipewire_quantum: Option<(u32, u32)>,
    effects: Effects,
    /// The plug-in whose parameters the effects page shows.
    fx_selected: Option<usize>,
    /// The page lists the installed plug-ins to add one.
    fx_adding: bool,
    /// The installed plug-ins, once looked for.
    fx_library: Vec<fx::Descriptor>,
    /// The installed list after searching, grouped alphabetically by vendor.
    fx_library_visible: Vec<fx::Descriptor>,
    fx_search: String,
    /// Groups the user opened in the plug-in picker.
    fx_library_expanded: HashSet<String>,
    /// Groups the search opened that the user has not closed.
    fx_search_expanded: HashSet<String>,
    /// Said above that list, e.g. while scanning.
    fx_library_text: String,
    /// Parameter ids of the rows the page shows.
    fx_param_ids: Vec<u32>,
    /// The saved chain is loaded: until then the settings keep it.
    fx_loaded: bool,
    fx_ticks: u32,
    /// Editors open at the last look, to notice one closing.
    fx_editors: usize,
    /// Keeps editors alive and follows the rate.
    fx_timer: Timer,
    fx_timer_period: Duration,
    /// The outputs to pick from, and how the stream does, as last shown.
    fx_outputs: Vec<fx::output::Output>,
    fx_status: fx::output::Status,
    firmware: UpdateState,
    app_update: UpdateState,
    message: Option<(String, Instant)>,
    unsaved: bool,
    save_timer: Timer,
    /// Takes the message away again.
    message_timer: Timer,
}

fn recent(at: Option<Instant>, now: Instant) -> bool {
    at.is_some_and(|at| now.duration_since(at) < EDIT_GRACE)
}

fn format_rate(rate: u32) -> SharedString {
    if rate.is_multiple_of(1000) {
        tr!("{} kHz", rate / 1000).into()
    } else {
        tr!(
            "{} kHz",
            i18n::decimal(format!("{:.1}", f64::from(rate) / 1000.0))
        )
        .into()
    }
}

/// `#rgb`, `rgb`, `#rrggbb` or `rrggbb` as red, green and blue.
fn parse_hex_color(text: &str) -> Option<[u8; 3]> {
    let text = text.trim();
    let digits: Vec<u8> = text
        .strip_prefix('#')
        .unwrap_or(text)
        .chars()
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    match digits[..] {
        [r, g, b] => Some([r * 17, g * 17, b * 17]),
        [r1, r2, g1, g2, b1, b2] => Some([r1 * 16 + r2, g1 * 16 + g2, b1 * 16 + b2]),
        _ => None,
    }
}

/// Text on a light accent is dark, on a dark one white.
fn ink_on(rgb: [u8; 3]) -> slint::Color {
    let linear = |c: u8| {
        let c = f32::from(c) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(rgb[0]) + 0.7152 * linear(rgb[1]) + 0.0722 * linear(rgb[2]);
    // Where black and white contrast equally with the color.
    if luminance > 0.179 {
        slint::Color::from_rgb_u8(0x1d, 0x1d, 0x1f)
    } else {
        slint::Color::from_rgb_u8(0xff, 0xff, 0xff)
    }
}

fn pan_label(pan: f32) -> SharedString {
    match ((pan - 0.5) * 200.0).round() as i32 {
        0 => "C".into(),
        v if v < 0 => format!("L{}", -v).into(),
        v => format!("R{v}").into(),
    }
}

impl Controller {
    fn new(commands: Sender<Command>, demo: bool) -> Self {
        Self {
            app: None,
            tray: None,
            commands,
            demo,
            settings: Settings::load(),
            status: STATUS_SEARCHING,
            status_text: String::new(),
            device: None,
            live: true,
            inputs: Inputs::default(),
            inputs_edited: None,
            mix: Mix::default(),
            mix_edited: None,
            raw: None,
            meters: [Meter::default(); 3],
            meters_paused: false,
            rate: None,
            rates: Vec::new(),
            mixer: false,
            sls: Sls::default(),
            mix_tab: 0,
            sls_meters: sls::Meters::default(),
            sources: Rc::new(VecModel::default()),
            names: Names::default(),
            autostart: autostart::is_enabled(),
            heard_from_worker: false,
            accent_hex_valid: true,
            asio: None,
            asio_sizes: Vec::new(),
            #[cfg(target_os = "linux")]
            pipewire_quantum: None,
            effects: Effects::new(),
            fx_selected: None,
            fx_adding: false,
            fx_library: Vec::new(),
            fx_library_visible: Vec::new(),
            fx_search: String::new(),
            fx_library_expanded: HashSet::new(),
            fx_search_expanded: HashSet::new(),
            fx_library_text: String::new(),
            fx_param_ids: Vec::new(),
            fx_loaded: false,
            fx_ticks: 0,
            fx_editors: 0,
            fx_timer: Timer::default(),
            fx_timer_period: Duration::ZERO,
            fx_outputs: Vec::new(),
            fx_status: fx::output::Status::default(),
            firmware: UpdateState::Unknown,
            app_update: UpdateState::Unknown,
            message: None,
            unsaved: false,
            save_timer: Timer::default(),
            message_timer: Timer::default(),
        }
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// Takes over a freshly opened window.
    fn attach(&mut self, app: App) {
        self.app = Some(app);
        if let Some(tray) = &self.tray {
            tray.set_window_open(true);
        }
        // Models the old window had are pushed to the new one.
        self.rates.clear();
        self.asio_sizes.clear();
        self.meters_paused = false;
        self.send(Command::Pace(Pace::Visible));
        if self.status == STATUS_CONNECTED {
            self.firmware_on_connect();
        }
        self.push();
    }

    /// Lets go of the closed window and follows the device at the slowest
    /// pace. Returns the window, to be dropped once it is closed.
    fn detach(&mut self) -> Option<App> {
        self.effects.close_editors();
        self.flush();
        self.send(Command::Pace(Pace::Background));
        if let Some(tray) = &self.tray {
            tray.set_window_open(false);
        }
        self.app.take()
    }

    fn serial(&self) -> Option<String> {
        self.device.as_ref().map(|info| info.serial.clone())
    }

    fn notify(&mut self, message: impl Into<String>) {
        self.message = Some((message.into(), Instant::now()));
        self.message_timer
            .start(TimerMode::SingleShot, MESSAGE_TTL, || {
                with(|c| {
                    c.message = None;
                    c.push();
                });
            });
    }

    fn on_event(&mut self, event: Event) {
        let now = Instant::now();
        if !self.heard_from_worker && self.status == STATUS_UNAVAILABLE {
            // Was waiting for a hung audio server.
            self.status = STATUS_SEARCHING;
        }
        self.heard_from_worker = true;
        match event {
            Event::Searching => self.status = STATUS_SEARCHING,
            Event::Storage => self.status = STATUS_STORAGE,
            Event::Unavailable(reason) => {
                self.status = STATUS_UNAVAILABLE;
                self.status_text = reason;
            }
            Event::Connected {
                info,
                state,
                live,
                mixer,
            } => {
                self.status = STATUS_CONNECTED;
                self.live = live;
                self.mixer = mixer;
                self.raw = Some(state);
                self.inputs = state.inputs();
                self.mix = state.mix();
                // The same mixer the worker has just loaded into the driver.
                let saved = if self.demo {
                    Snapshot::default()
                } else {
                    self.settings.snapshot_for(&info, &state)
                };
                self.sls = saved.sls;
                self.names = saved.names;
                self.meters = [Meter::default(); 3];
                self.sls_meters = sls::Meters::default();
                self.message = None;
                self.device = Some(info);
                self.remember_mix();
                if self.app.is_some() {
                    self.firmware_on_connect();
                }
            }
            Event::MixerMeters(meters) => {
                self.sls_meters = meters;
                return self.push_meters();
            }
            Event::Asio(asio) => self.asio = asio,
            Event::State(state) => {
                self.raw = Some(state);
                self.sync_from_device(now);
            }
            Event::Meters(values) => {
                let changed = self.sync_from_device(now);
                self.meters[0].feed(values[slot::INPUT_1], now);
                self.meters[1].feed(values[slot::LOOPBACK_LEFT], now);
                self.meters[2].feed(values[slot::LOOPBACK_RIGHT], now);
                // Nobody looks at a minimized window: poll slowly until it is
                // restored.
                let minimized = self
                    .app
                    .as_ref()
                    .is_some_and(|app| app.window().is_minimized());
                if self.app.is_some() && minimized != self.meters_paused {
                    self.meters_paused = minimized;
                    self.send(Command::Pace(if minimized {
                        Pace::Hidden
                    } else {
                        Pace::Visible
                    }));
                }
                if !changed {
                    return self.push_meters();
                }
            }
            Event::SampleRate(rate) => self.rate = rate,
            Event::Disconnected => {
                self.status = STATUS_SEARCHING;
                self.device = None;
                self.raw = None;
                self.rate = None;
                self.asio = None;
                self.flush();
            }
            Event::Error(message) => self.notify(message),
        }
        self.push();
    }

    /// Adopts the device state for controls the user is not touching.
    /// Says whether anything changed.
    fn sync_from_device(&mut self, now: Instant) -> bool {
        let Some(raw) = self.raw else { return false };
        let mut changed = false;
        if !recent(self.inputs_edited, now) {
            changed |= raw.inputs() != self.inputs;
            self.inputs = raw.inputs();
        }
        if !recent(self.mix_edited, now) {
            let mix = raw.mix();
            if !mix.approx_eq(&self.mix) {
                self.mix = mix;
                self.remember_mix();
                changed = true;
            }
        }
        changed
    }

    fn write_input(&mut self, param: Param, on: bool) {
        self.inputs_edited = Some(Instant::now());
        self.send(Command::Write(vec![(param, 0, u16::from(on))]));
        self.push();
    }

    fn mix_control(&mut self, control: MixControl) {
        let writes = self.mix.apply(control);
        self.mix_edited = Some(Instant::now());
        self.send(Command::Write(writes));
        self.remember_mix();
        self.push();
    }

    fn sls_control(&mut self, control: SlsControl) {
        let gains = self.sls.apply(control);
        if self.mixer {
            self.send(Command::Mixer(gains));
        }
        self.remember_sls();
        self.push();
    }

    fn remember_sls(&mut self) {
        let Some(serial) = self.serial() else { return };
        if self.settings.mixers.get(&serial) != Some(&self.sls) {
            self.settings.mixers.insert(serial, self.sls);
            self.schedule_save();
        }
    }

    fn set_asio(&mut self, size: u32, safe_mode: bool) {
        self.send(Command::SetAsio { size, safe_mode });
        if let Some(asio) = &mut self.asio {
            asio.size = size;
            asio.safe_mode = safe_mode;
        }
        self.push();
    }

    fn installed_firmware(&self) -> Option<Version> {
        Version::parse(&self.device.as_ref()?.firmware)
    }

    /// Uses the last check, or asks Arturia again once a day.
    fn firmware_on_connect(&mut self) {
        if matches!(self.firmware, UpdateState::Checking) {
            return;
        }
        let cached = self.settings.firmware.as_ref().and_then(|check| {
            let fresh = unix_now().saturating_sub(check.checked_at) < FIRMWARE_CHECK_PERIOD;
            fresh.then(|| Version::parse(&check.latest)).flatten()
        });
        match cached {
            Some(latest) => self.firmware = UpdateState::Known(latest),
            // The demo never goes online by itself.
            None if !self.demo => self.check_firmware(),
            None => {}
        }
    }

    fn check_firmware(&mut self) {
        if matches!(self.firmware, UpdateState::Checking) {
            return;
        }
        self.firmware = UpdateState::Checking;
        std::thread::spawn(move || {
            let result = firmware::fetch_latest();
            let _ = slint::invoke_from_event_loop(move || {
                with(|c| c.on_firmware(result));
            });
        });
        self.push();
    }

    fn on_firmware(&mut self, result: Result<Version, String>) {
        match result {
            Ok(latest) => {
                self.firmware = UpdateState::Known(latest);
                self.settings.firmware = Some(FirmwareCheck {
                    checked_at: unix_now(),
                    latest: latest.to_string(),
                });
                self.schedule_save();
                if self
                    .installed_firmware()
                    .is_some_and(|installed| latest > installed)
                {
                    self.notify(tr!("Firmware {} is available. See Settings.", latest));
                }
            }
            Err(error) => self.firmware = UpdateState::Failed(error),
        }
        self.push();
    }

    /// Status line of the firmware check and whether an update is out.
    fn firmware_text(&self) -> (String, bool) {
        let installed = self.installed_firmware();
        match (&self.firmware, installed) {
            (UpdateState::Checking, _) => (tr!("Checking Arturia's website…"), false),
            (UpdateState::Failed(error), _) => (tr!("Couldn't check: {}", error), false),
            (UpdateState::Known(latest), Some(installed)) if *latest > installed => (
                tr!(
                    "Version {} is available, you have {}. Update it with Arturia's software.",
                    latest,
                    installed
                ),
                true,
            ),
            (UpdateState::Known(_), Some(installed)) => {
                (tr!("Version {} is up to date.", installed), false)
            }
            (UpdateState::Known(latest), None) => (tr!("Latest version: {}.", latest), false),
            (UpdateState::Unknown, Some(installed)) => (tr!("Version {}.", installed), false),
            (UpdateState::Unknown, None) => (tr!("Not checked yet."), false),
        }
    }

    fn check_app_update(&mut self) {
        if matches!(self.app_update, UpdateState::Checking) {
            return;
        }
        self.app_update = UpdateState::Checking;
        std::thread::spawn(move || {
            let result = update::fetch_latest();
            let _ = slint::invoke_from_event_loop(move || {
                with(|c| c.on_app_update(result));
            });
        });
        self.push();
    }

    fn on_app_update(&mut self, result: Result<Version, String>) {
        match result {
            Ok(latest) => {
                self.app_update = UpdateState::Known(latest);
                if update::current().is_some_and(|installed| latest > installed) {
                    self.notify(tr!("VibeFuse {} is available. See Settings.", latest));
                }
            }
            Err(error) => self.app_update = UpdateState::Failed(error),
        }
        self.push();
    }

    /// Status line of the VibeFuse update check and whether a newer release is out.
    fn app_update_text(&self) -> (String, bool) {
        let installed = update::current();
        match (&self.app_update, installed) {
            (UpdateState::Checking, _) => (tr!("Checking GitHub…"), false),
            (UpdateState::Failed(error), _) => (tr!("Couldn't check: {}", error), false),
            (UpdateState::Known(latest), Some(installed)) if *latest > installed => {
                (tr!("Version {} is available.", latest), true)
            }
            (UpdateState::Known(_), Some(installed)) => {
                (tr!("Version {} is up to date.", installed), false)
            }
            (UpdateState::Known(latest), None) => (tr!("Latest version: {}.", latest), false),
            (UpdateState::Unknown, _) => (
                tr!("Free software under the GPL 3.0. Not affiliated with Arturia."),
                false,
            ),
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            inputs: self.inputs,
            mix: self.mix,
            sls: self.sls,
            names: self.names.clone(),
        }
    }

    fn rename(&mut self, source: usize, text: &str) {
        let text = if is_default_name(source, text) {
            ""
        } else {
            text
        };
        self.names.set(source, text);
        self.remember_names();
        self.push();
    }

    fn remember_names(&mut self) {
        let Some(serial) = self.serial() else { return };
        if self.settings.names.get(&serial) != Some(&self.names) {
            self.settings.names.insert(serial, self.names.clone());
            self.schedule_save();
        }
    }

    /// How a source is labelled where its own name would be `channel`.
    fn label(&self, source: usize, channel: &str) -> Label {
        let channel = channel_name(channel);
        match self.names.get(source) {
            Some(name) => Label {
                text: name.into(),
                channel: channel.into(),
                custom: true,
            },
            None => Label {
                text: channel.as_str().into(),
                channel: channel.into(),
                custom: false,
            },
        }
    }

    fn set_language(&mut self, language: Language) {
        if self.settings.language != language {
            self.settings.language = language;
            self.schedule_save();
        }
        i18n::set(language);
        if let Some(tray) = &self.tray {
            tray.refresh();
        }
        // Texts made here are made again in the new language.
        self.rates.clear();
        self.push();
    }

    fn toggle_autostart(&mut self) {
        let result = if self.autostart {
            autostart::disable()
        } else {
            autostart::enable()
        };
        if let Err(error) = result {
            self.notify(tr!("Couldn't change the login item: {}", error));
        }
        self.autostart = autostart::is_enabled();
        self.push();
    }

    fn remember_mix(&mut self) {
        // With the driver's mixer the device's own loopback mixer is left alone.
        if self.mixer {
            return;
        }
        let Some(serial) = self.serial() else { return };
        if self.settings.mixes.get(&serial) != Some(&self.mix) {
            self.settings.mixes.insert(serial, self.mix);
            self.schedule_save();
        }
    }

    /// Saves shortly after the last change, so a dragged fader writes the
    /// file once.
    fn schedule_save(&mut self) {
        self.unsaved = true;
        self.save_timer
            .start(TimerMode::SingleShot, SAVE_DELAY, || {
                with(Controller::flush);
            });
    }

    fn flush(&mut self) {
        self.save_timer.stop();
        self.remember_effects();
        if !std::mem::take(&mut self.unsaved) || self.demo {
            return;
        }
        if let Err(error) = self.settings.save() {
            self.notify(tr!("Couldn't save the settings: {}", error));
        }
    }

    fn suggested_name(&self) -> String {
        format!("MiniFuse 1.{}", presets::EXTENSION)
    }

    fn import(&mut self, path: PathBuf) {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => return self.fail(tr!("Couldn't read the file: {}", error)),
        };
        let is_prefs = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"));
        let preset = if is_prefs {
            let serial = self.serial().unwrap_or_default();
            presets::parse_official_prefs(&text, &serial, self.snapshot())
                .ok_or_else(|| tr!("The file has no settings for this device"))
        } else {
            presets::parse_mfp(&text, self.snapshot()).map_err(|error| error.to_string())
        };
        let preset = match preset {
            Ok(preset) => preset,
            Err(error) => return self.fail(error),
        };
        if let Some(serial) = self.serial()
            && !preset.other.is_empty()
        {
            self.settings
                .preset_extras
                .insert(serial, preset.other.clone());
            self.schedule_save();
        }
        if preset.hardware + preset.mixer + preset.names == 0 {
            return self.fail(tr!("The file has no MiniFuse 1 settings"));
        }
        let snapshot = preset.snapshot;
        if preset.names > 0 {
            self.names = snapshot.names.clone();
            self.remember_names();
        }
        if preset.hardware > 0 {
            let now = Instant::now();
            self.inputs = snapshot.inputs;
            self.inputs_edited = Some(now);
            let mut writes = self.inputs.writes();
            if !self.mixer {
                self.mix = snapshot.mix;
                self.mix_edited = Some(now);
                writes.extend(self.mix.all_writes());
            }
            self.send(Command::Write(writes));
            self.remember_mix();
        }
        if preset.mixer > 0 {
            self.sls = snapshot.sls;
            if self.mixer {
                self.send(Command::Mixer(self.sls.all_gains()));
            }
            self.remember_sls();
        }
        self.flush();
        self.notify(if preset.hardware == 0 && preset.mixer > 0 && !self.mixer {
            tr!("Mixer settings saved. They take effect once the virtual outputs are installed.")
        } else {
            tr!("Settings imported")
        });
        self.push();
    }

    fn export(&mut self, path: PathBuf) {
        let other = self
            .serial()
            .and_then(|serial| self.settings.preset_extras.get(&serial).cloned())
            .unwrap_or_default();
        let text = presets::to_mfp(&self.snapshot(), &other);
        match std::fs::write(&path, text) {
            Ok(()) => self.notify(tr!("Settings exported")),
            Err(error) => self.notify(tr!("Couldn't save the file: {}", error)),
        }
        self.push();
    }

    /// Updates the mixer rows of the selected mix; unchanged rows are left
    /// alone so they do not redraw.
    fn push_sources(&self) {
        let mix = &self.sls.mixes[self.mix_tab];
        let rows = mix.sources.iter().enumerate().map(|(i, source)| {
            let [left, right] = self.sls_meters.sources[i];
            let label = self.label(i, sls::SOURCE_NAMES[i]);
            let stereo = i != sls::INPUT_1;
            let pan = source.pan(stereo);
            SourceView {
                name: label.text,
                channel: label.channel,
                custom: label.custom,
                level: source.level_db,
                pan,
                pan_label: pan_label(pan),
                stereo,
                mono: stereo && source.mono,
                muted: source.muted,
                meter_left: after_fader(left, source),
                meter_right: after_fader(right, source),
            }
        });
        for (i, row) in rows.enumerate() {
            if i >= self.sources.row_count() {
                self.sources.push(row);
            } else if self.sources.row_data(i).as_ref() != Some(&row) {
                self.sources.set_row_data(i, row);
            }
        }
    }

    /// The part of [`Self::push`] that meter readings change, up to 20 times
    /// a second while the window is open: nothing else is touched.
    fn push_meters(&self) {
        let Some(app) = &self.app else { return };
        app.set_meter_in(self.meters[0].display_db());
        app.set_meter_left(self.meters[1].display_db());
        app.set_meter_right(self.meters[2].display_db());
        let [left, right] = self.sls_meters.mixes[self.mix_tab];
        app.set_mix_meter_left(meter_display(left));
        app.set_mix_meter_right(meter_display(right));
        let mix = &self.sls.mixes[self.mix_tab];
        for (i, [left, right]) in self.sls_meters.sources.into_iter().enumerate() {
            let Some(mut row) = self.sources.row_data(i) else {
                continue;
            };
            let source = &mix.sources[i];
            let (left, right) = (after_fader(left, source), after_fader(right, source));
            if row.meter_left != left || row.meter_right != right {
                row.meter_left = left;
                row.meter_right = right;
                self.sources.set_row_data(i, row);
            }
        }
    }

    fn fail(&mut self, message: String) {
        self.notify(message);
        self.push();
    }

    /// Pushes the model into the window, if it is open. Unchanged values
    /// cost nothing.
    fn push(&mut self) {
        self.sync_effects();
        let Some(app) = self.app.as_ref().map(ComponentHandle::clone_strong) else {
            return;
        };
        app.set_status(self.status);
        app.set_status_text(self.status_text.as_str().into());
        let (firmware_text, update) = self.firmware_text();
        if let Some(info) = &self.device {
            app.set_device_name(info.product.as_str().into());
            let mut detail = if info.serial.is_empty() {
                tr!("Firmware {}", info.firmware)
            } else {
                tr!("SN {} · firmware {}", info.serial, info.firmware)
            };
            if let (true, UpdateState::Known(latest)) = (update, &self.firmware) {
                detail = format!("{detail} · {}", tr!("{} available", latest));
            }
            app.set_device_detail(detail.into());
        }
        app.set_live(self.live);
        app.set_firmware_text(firmware_text.into());
        app.set_firmware_update(update);
        app.set_firmware_busy(matches!(self.firmware, UpdateState::Checking));
        let (app_update_text, app_update) = self.app_update_text();
        app.set_app_update_text(app_update_text.into());
        app.set_app_update(app_update);
        app.set_app_update_busy(matches!(self.app_update, UpdateState::Checking));

        app.set_inst(self.inputs.inst);
        app.set_phantom(self.inputs.phantom);
        app.set_direct(self.inputs.direct_monitor);
        let input = self.label(sls::INPUT_1, sls::SOURCE_NAMES[sls::INPUT_1]);
        if app.get_input_label() != input {
            app.set_input_label(input);
        }
        let labels: Vec<Label> = LOOPBACK_NAMES
            .iter()
            .enumerate()
            .map(|(source, name)| self.label(source, name))
            .collect();
        if app.get_loopback_labels().iter().ne(labels.iter().cloned()) {
            app.set_loopback_labels(ModelRc::new(VecModel::from(labels)));
        }
        app.set_autostart(self.autostart);
        app.set_autostart_text(autostart::description().into());
        let languages: Vec<SharedString> = Language::ALL.iter().map(|l| l.name().into()).collect();
        if app.get_languages().iter().ne(languages.iter().cloned()) {
            app.set_languages(ModelRc::new(VecModel::from(languages)));
        }
        let language = Language::ALL
            .iter()
            .position(|&l| l == self.settings.language);
        app.set_language_index(language.map_or(0, |i| i as i32));
        let accents: Vec<SharedString> = Accent::PRESETS.iter().map(|a| a.name().into()).collect();
        if app.get_accent_names().iter().ne(accents.iter().cloned()) {
            app.set_accent_names(ModelRc::new(VecModel::from(accents)));
        }
        let theme = app.global::<Theme>();
        let preset = Accent::PRESETS
            .iter()
            .position(|&a| a == self.settings.accent);
        theme.set_accent_index(preset.unwrap_or(Accent::PRESETS.len()) as i32);
        let custom = parse_hex_color(&self.settings.custom_accent).unwrap_or([0xff, 0x8a, 0x3d]);
        theme.set_custom_accent(slint::Color::from_rgb_u8(custom[0], custom[1], custom[2]));
        theme.set_on_accent(if preset.is_some() {
            slint::Color::from_rgb_u8(0xff, 0xff, 0xff)
        } else {
            ink_on(custom)
        });
        app.set_accent_hex(self.settings.custom_accent.trim_start_matches('#').into());
        app.set_accent_hex_valid(self.accent_hex_valid);

        let mix = &self.mix;
        app.set_loopback(mix.enabled);
        app.set_in_level(mix.input1.level_db);
        app.set_in_pan(mix.input1.pan);
        app.set_in_pan_label(pan_label(mix.input1.pan));
        app.set_in_muted(mix.input1.muted);
        app.set_usb12_level(mix.usb12.level_db);
        app.set_usb12_muted(mix.usb12.muted);
        app.set_usb34_level(mix.usb34.level_db);
        app.set_usb34_muted(mix.usb34.muted);
        app.set_out_level(mix.output_db);
        app.set_to_usb12(mix.to_usb12);
        app.set_to_outputs(mix.to_outputs);

        app.set_mixer(self.mixer);
        app.set_mix_index(self.mix_tab as i32);
        app.set_mix_level(self.sls.mixes[self.mix_tab].output_db);
        self.push_sources();
        self.push_meters();

        #[cfg(target_os = "linux")]
        {
            let mut sizes = vec![SharedString::from(tr!(
                "Default ({})",
                fx::output::buffer_frames(None)
            ))];
            sizes.extend(fx::output::BUFFER_SIZES.map(|size| SharedString::from(size.to_string())));
            if app.get_fx_buffer_sizes().iter().ne(sizes.iter().cloned()) {
                app.set_fx_buffer_sizes(ModelRc::new(VecModel::from(sizes)));
            }
            let index = fx::output::BUFFER_SIZES
                .iter()
                .position(|&size| Some(size) == self.settings.effects.buffer_frames);
            app.set_fx_buffer_index(index.map_or(0, |i| i as i32 + 1));
            self.push_pipewire_quantum(&app);
        }

        app.set_asio(self.asio.is_some());
        if let Some(asio) = &self.asio {
            if asio.sizes != self.asio_sizes {
                let names: Vec<SharedString> =
                    asio.sizes.iter().map(|s| s.to_string().into()).collect();
                app.set_asio_sizes(ModelRc::new(VecModel::from(names)));
                self.asio_sizes = asio.sizes.clone();
            }
            let index = asio.sizes.iter().position(|&s| s == asio.size);
            app.set_asio_index(index.map_or(-1, |i| i as i32));
            app.set_asio_safe(asio.safe_mode);
        }

        let rates = self
            .rate
            .as_ref()
            .map(|r| r.available.clone())
            .unwrap_or_default();
        if rates != self.rates {
            let names: Vec<SharedString> = rates.iter().map(|&r| format_rate(r)).collect();
            app.set_rates(ModelRc::new(VecModel::from(names)));
            self.rates = rates;
        }
        let current = self.rate.as_ref().and_then(|r| r.current);
        let index = current
            .and_then(|current| self.rates.iter().position(|&r| r == current))
            .map_or(-1, |i| i as i32);
        app.set_rate_index(index);
        app.set_rate_settable(self.rate.as_ref().is_some_and(|r| r.settable));

        let message = self
            .message
            .as_ref()
            .map(|(text, _)| text.as_str())
            .unwrap_or_default();
        app.set_message(message.into());
        self.push_effects(&app);
    }
}

/// How often open plug-in windows are kept alive, and how often the stream
/// and the outputs are looked at otherwise.
const FX_EDITOR_PERIOD: Duration = Duration::from_millis(40);
const FX_IDLE_PERIOD: Duration = Duration::from_millis(500);
/// The parameter list follows the plug-in's own window this often.
const FX_FOLLOW_TICKS: u32 = 10;
/// The outputs are looked for again this often while the page is open.
const FX_OUTPUT_TICKS: u32 = 10;

/// The effects on Input 1.
impl Controller {
    #[cfg(target_os = "linux")]
    fn push_pipewire_quantum(&self, app: &App) {
        use crate::device::linux_audio::QUANTUM_SIZES;

        let mut sizes = Vec::<SharedString>::new();
        let mut index = -1;
        let status = if let Some((configured, forced)) = self.pipewire_quantum {
            sizes.push(tr!("Default").into());
            sizes.extend(QUANTUM_SIZES.map(|size| size.to_string().into()));
            index = if forced == 0 {
                0
            } else if let Some(i) = QUANTUM_SIZES.iter().position(|&size| size == forced) {
                i as i32 + 1
            } else {
                sizes.push(forced.to_string().into());
                sizes.len() as i32 - 1
            };
            tr!("Configured default: {} samples.", configured)
        } else {
            tr!("PipeWire settings are unavailable.")
        };
        if app
            .get_pipewire_quantum_sizes()
            .iter()
            .ne(sizes.iter().cloned())
        {
            app.set_pipewire_quantum_sizes(ModelRc::new(VecModel::from(sizes)));
        }
        app.set_pipewire_quantum_index(index);
        app.set_pipewire_quantum_status(status.into());
    }

    #[cfg(target_os = "linux")]
    fn pick_pipewire_quantum(&mut self, index: i32) {
        use crate::device::linux_audio::{QUANTUM_SIZES, pipewire_quantum, set_pipewire_quantum};

        let Some((_, forced)) = self.pipewire_quantum else {
            return;
        };
        if self.demo {
            return;
        }
        let frames = if index == 0 {
            0
        } else if let Some(&frames) = index
            .checked_sub(1)
            .and_then(index_of)
            .and_then(|i| QUANTUM_SIZES.get(i))
        {
            frames
        } else {
            return;
        };
        if frames != forced {
            if let Err(error) = set_pipewire_quantum(frames) {
                self.notify(tr!("Could not set the PipeWire quantum: {}", error));
            }
            self.pipewire_quantum = pipewire_quantum();
            self.push();
        }
    }

    fn effects_needed_at_start(&self) -> bool {
        let saved = &self.settings.effects;
        saved.enabled && saved.chain.iter().any(|entry| !entry.bypassed)
    }

    fn load_effects(&mut self) {
        if self.fx_loaded {
            return;
        }
        let saved = self.settings.effects.clone();
        self.effects.folders = saved.folders;
        self.effects.load(&saved.chain);
        self.effects.set_enabled(saved.enabled);
        self.fx_selected = (!self.effects.slots().is_empty()).then_some(0);
        self.fx_loaded = true;
        self.push();
    }

    /// Takes the chain, with the plug-ins' values and states, into the
    /// settings.
    fn remember_effects(&mut self) {
        if !self.fx_loaded {
            return;
        }
        let chain = self.effects.entries();
        let saved = &mut self.settings.effects;
        if chain != saved.chain
            || saved.enabled != self.effects.enabled()
            || saved.folders != self.effects.folders
        {
            saved.chain = chain;
            saved.enabled = self.effects.enabled();
            saved.folders = self.effects.folders.clone();
            self.unsaved = true;
        }
    }

    /// Takes the latest output list and stream status from `fx::output`.
    /// Returns whether either changed.
    fn pull_fx_output(&mut self) -> bool {
        let (outputs, status) = (fx::output::outputs(), fx::output::status());
        if outputs == self.fx_outputs && status == self.fx_status {
            return false;
        }
        self.fx_outputs = outputs;
        self.fx_status = status;
        true
    }

    /// Runs the effects' stream on the chosen output while they change the
    /// sound.
    fn sync_effects(&mut self) {
        let running = self.effects.active() && self.status == STATUS_CONNECTED && !self.demo;
        let output = self.settings.effects.output.as_deref().filter(|_| running);
        #[cfg(target_os = "linux")]
        fx::output::set(
            output,
            fx::output::buffer_frames(self.settings.effects.buffer_frames),
        );
        #[cfg(windows)]
        fx::output::set(output);
        if !self.demo {
            self.pull_fx_output();
        }
        self.follow_stream();
        self.update_fx_timer();
    }

    /// Sets the chain up for the rate the stream runs at.
    fn follow_stream(&mut self) {
        if let Some(rate) = fx::output::status().rate {
            self.effects.set_rate(rate);
        }
    }

    fn effects_page_open(&self) -> bool {
        self.app.as_ref().is_some_and(|app| app.get_effects_open())
    }

    fn update_fx_timer(&mut self) {
        let period = if self.effects.any_editor_open() {
            FX_EDITOR_PERIOD
        } else if self.effects.slots().is_empty() && !self.effects_page_open() {
            Duration::ZERO
        } else {
            FX_IDLE_PERIOD
        };
        if period == self.fx_timer_period {
            return;
        }
        self.fx_timer_period = period;
        if period.is_zero() {
            self.fx_timer.stop();
        } else {
            self.fx_timer.start(TimerMode::Repeated, period, || {
                with(Controller::fx_tick);
            });
        }
    }

    fn fx_tick(&mut self) {
        let edited = self.effects.poll();
        let open = self
            .effects
            .slots()
            .iter()
            .filter(|s| s.editor_open())
            .count();
        let closed = open < self.fx_editors;
        self.fx_editors = open;
        fx::output::tick();
        self.follow_stream();
        self.fx_ticks = self.fx_ticks.wrapping_add(1);
        if self.effects_page_open()
            && self.fx_ticks.is_multiple_of(FX_OUTPUT_TICKS)
            && (cfg!(target_os = "linux") || self.fx_outputs.is_empty())
        {
            fx::output::refresh();
        }
        if edited || closed {
            self.schedule_save();
        }
        if self.pull_fx_output() {
            self.push();
        } else if (edited || open > 0 && self.fx_ticks.is_multiple_of(FX_FOLLOW_TICKS))
            && let Some(app) = self.app.as_ref().map(ComponentHandle::clone_strong)
        {
            self.push_fx_params(&app);
        }
        self.update_fx_timer();
    }

    /// The outputs to pick from; the chosen one stays there while it is not
    /// connected.
    fn fx_output_choices(&self) -> Vec<fx::output::Output> {
        let mut choices = self.fx_outputs.clone();
        let saved = &self.settings.effects;
        if let Some(id) = &saved.output
            && !choices.iter().any(|o| &o.id == id)
        {
            choices.push(fx::output::Output {
                id: id.clone(),
                name: tr!("{} (not connected)", saved.output_name),
            });
        }
        choices
    }

    fn pick_fx_output(&mut self, row: i32) {
        let Some(output) = index_of(row).and_then(|row| self.fx_output_choices().get(row).cloned())
        else {
            return;
        };
        if self.settings.effects.output.as_ref() != Some(&output.id) {
            self.settings.effects.output = Some(output.id);
            self.settings.effects.output_name = output.name;
            self.schedule_save();
        }
        self.push();
        #[cfg(target_os = "linux")]
        fx::output::restart();
    }

    /// Where the effects play, or why they do not.
    fn fx_note(&self) -> String {
        if let Some(problem) = &self.fx_status.problem {
            if self.effects.active() {
                return tr!("The effects did not start: {}", problem);
            }
            if self.fx_outputs.is_empty() {
                return problem.clone();
            }
        }
        if cfg!(target_os = "linux") {
            if self.settings.effects.output.is_some() {
                tr!(
                    "Input 1 plays on the chosen output with these effects. A VibeFuse output brings it into the mixer as a strip of its own."
                )
            } else {
                tr!(
                    "Choose where the effects play: the MiniFuse to hear yourself, or a VibeFuse virtual output to have them in the mixer."
                )
            }
        } else if self.settings.effects.output.is_some() {
            tr!(
                "While the effects are on, VibeFuse holds the ASIO driver: other programs cannot use it. Out 3/4 come back in the mixer as Virtual 3/4."
            )
        } else {
            tr!("Choose where the effects play. Out 3/4 come back in the mixer as Virtual 3/4.")
        }
    }

    fn push_effects(&mut self, app: &App) {
        app.set_fx_enabled(self.effects.enabled());
        app.set_fx_active(self.effects.active());
        app.set_fx_note(self.fx_note().into());
        let choices = self.fx_output_choices();
        let names: Vec<SharedString> = choices.iter().map(|o| o.name.as_str().into()).collect();
        if app.get_fx_outputs().iter().ne(names.iter().cloned()) {
            app.set_fx_outputs(ModelRc::new(VecModel::from(names)));
        }
        let chosen = choices
            .iter()
            .position(|o| Some(&o.id) == self.settings.effects.output.as_ref());
        app.set_fx_output_index(chosen.map_or(-1, |i| i as i32));
        let slots: Vec<FxSlot> = self
            .effects
            .slots()
            .iter()
            .map(|slot| FxSlot {
                name: slot.entry.name.as_str().into(),
                detail: slot
                    .error
                    .clone()
                    .unwrap_or_else(|| slot.entry.format.label().to_owned())
                    .into(),
                error: slot.error.is_some(),
                bypassed: slot.entry.bypassed,
                editor: slot.has_editor(),
            })
            .collect();
        if app.get_fx_slots().iter().ne(slots.iter().cloned()) {
            app.set_fx_slots(ModelRc::new(VecModel::from(slots)));
        }
        app.set_fx_selected(self.fx_selected.map_or(-1, |i| i as i32));
        app.set_fx_adding(self.fx_adding);
        let mut library = Vec::new();
        let mut start = 0;
        while start < self.fx_library_visible.len() {
            let first = &self.fx_library_visible[start];
            let vendor_key = fx_library_vendor_key(&first.vendor);
            let folder_name = fx_folder_name(&first.vendor);
            let mut end = start + 1;
            while end < self.fx_library_visible.len()
                && fx_library_vendor_key(&self.fx_library_visible[end].vendor) == vendor_key
            {
                end += 1;
            }
            let expanded = self.fx_library_expanded.contains(&vendor_key)
                || self.fx_search_expanded.contains(&vendor_key);
            library.push(FxPlugin {
                name: folder_name.into(),
                detail: String::new().into(),
                folder: true,
                group_key: vendor_key.into(),
                plugin_index: -1,
                expanded,
            });
            if expanded {
                for (plugin_index, descriptor) in self
                    .fx_library_visible
                    .iter()
                    .enumerate()
                    .take(end)
                    .skip(start)
                {
                    library.push(FxPlugin {
                        name: descriptor.name.as_str().into(),
                        detail: descriptor.format.label().into(),
                        folder: false,
                        group_key: "".into(),
                        plugin_index: plugin_index as i32,
                        expanded: false,
                    });
                }
            }
            start = end;
        }
        if app.get_fx_library().iter().ne(library.iter().cloned()) {
            app.set_fx_library(ModelRc::new(VecModel::from(library)));
        }
        let library_text = if !self.fx_library.is_empty() && self.fx_library_visible.is_empty() {
            tr!("No plugins match this search.")
        } else {
            self.fx_library_text.clone()
        };
        app.set_fx_library_text(library_text.as_str().into());
        app.set_fx_search(self.fx_search.as_str().into());
        self.push_fx_params(app);
    }

    /// The selected plug-in's parameters, while the page shows them.
    fn push_fx_params(&mut self, app: &App) {
        let params = match self.fx_selected {
            Some(index) if app.get_effects_open() && !self.fx_adding => self.effects.params(index),
            _ => Vec::new(),
        };
        let rows: Vec<FxParam> = params.iter().map(fx_row).collect();
        self.fx_param_ids = params.iter().map(|p| p.id).collect();
        let model = app.get_fx_params();
        if model.row_count() != rows.len() {
            app.set_fx_params(ModelRc::new(VecModel::from(rows)));
            return;
        }
        for (i, row) in rows.into_iter().enumerate() {
            if model.row_data(i).as_ref() != Some(&row) {
                model.set_row_data(i, row);
            }
        }
    }

    /// A value typed into the parameter list.
    fn type_fx_param(&mut self, row: i32, text: &str) {
        let (Some(slot), Some(&id)) = (
            self.fx_selected,
            index_of(row).and_then(|row| self.fx_param_ids.get(row)),
        ) else {
            return;
        };
        if self.effects.type_param(slot, id, text) {
            self.schedule_save();
        } else {
            self.notify(tr!("“{}” is not a value of this setting", text.trim()));
        }
        self.push();
    }

    fn set_fx_param(&mut self, row: i32, value: f32) {
        let (Some(slot), Some(&id)) = (
            self.fx_selected,
            index_of(row).and_then(|row| self.fx_param_ids.get(row)),
        ) else {
            return;
        };
        self.effects.set_param(slot, id, f64::from(value));
        self.schedule_save();
        // Only this row: a plug-in may have a thousand.
        if let (Some(app), Some(param), Some(row)) = (
            self.app.as_ref(),
            self.effects.param(slot, id),
            index_of(row),
        ) && row < app.get_fx_params().row_count()
        {
            app.get_fx_params().set_row_data(row, fx_row(&param));
        }
    }

    /// Shows the installed plug-ins, looking for them the first time (or
    /// again, `fresh`).
    fn show_library(&mut self, fresh: bool) {
        self.fx_adding = true;
        if self.effects.scanned() && !fresh {
            return self.push();
        }
        self.fx_library_text = tr!("Looking for plug-ins…");
        self.push();
        // Scanning loads plug-ins on this thread; the text shows first.
        Timer::single_shot(Duration::from_millis(50), move || {
            with(|c| c.scan_effects(fresh));
        });
    }

    fn scan_effects(&mut self, fresh: bool) {
        self.effects.scan(fresh);
        self.fx_library = self.effects.installed().to_vec();
        self.refresh_fx_library();
        self.fx_library_text = match self.effects.crashed() {
            Some(path) => tr!(
                "{} crashed VibeFuse while it was looked at, and is skipped until it changes.",
                path.display()
            ),
            None if self.fx_library.is_empty() => {
                tr!("No effects found. Add the folder you keep plug-ins in.")
            }
            None => String::new(),
        };
        self.push();
    }

    fn refresh_fx_library(&mut self) {
        let query = self.fx_search.trim().to_lowercase();
        self.fx_library_visible = self
            .fx_library
            .iter()
            .filter(|plugin| {
                query.is_empty()
                    || plugin.name.to_lowercase().contains(&query)
                    || plugin.vendor.to_lowercase().contains(&query)
                    || fx_folder_name(&plugin.vendor)
                        .to_lowercase()
                        .contains(&query)
                    || plugin.format.label().to_lowercase().contains(&query)
            })
            .cloned()
            .collect();
        self.fx_library_visible.sort_by(|a, b| {
            let a_vendor = fx_library_vendor_key(&a.vendor);
            let b_vendor = fx_library_vendor_key(&b.vendor);
            a_vendor
                .is_empty()
                .cmp(&b_vendor.is_empty())
                .then(a_vendor.cmp(&b_vendor))
                .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then(a.format.label().cmp(b.format.label()))
        });
        self.fx_search_expanded = if query.is_empty() {
            HashSet::new()
        } else {
            self.fx_library_visible
                .iter()
                .map(|plugin| fx_library_vendor_key(&plugin.vendor))
                .collect()
        };
    }

    fn pick_effect(&mut self, row: i32) {
        let Some(descriptor) = index_of(row)
            .and_then(|row| self.fx_library_visible.get(row))
            .cloned()
        else {
            return;
        };
        let index = self.effects.add(&descriptor);
        if let Some(error) = self.effects.slots()[index].error.clone() {
            self.notify(error);
        }
        // The first effect switches them on.
        if self.effects.slots().len() == 1 && !self.effects.enabled() {
            self.effects.set_enabled(true);
        }
        self.fx_selected = Some(index);
        self.fx_adding = false;
        self.schedule_save();
        self.push();
    }

    fn add_fx_folder(&mut self, folder: PathBuf) {
        if !self.effects.folders.contains(&folder) {
            self.effects.folders.push(folder);
            self.schedule_save();
        }
        self.fx_library_text = tr!("Looking for plug-ins…");
        self.push();
        Timer::single_shot(Duration::from_millis(50), || {
            with(|c| c.scan_effects(false));
        });
    }

    fn import_effects(&mut self, path: PathBuf) {
        let chain = std::fs::read_to_string(&path)
            .map_err(|error| tr!("Couldn't read the file: {}", error))
            .and_then(|text| Effects::parse(&text));
        match chain {
            Ok(mut chain) => {
                self.effects.resolve(&mut chain);
                self.effects.load(&chain);
                self.fx_selected = (!chain.is_empty()).then_some(0);
                self.fx_adding = false;
                let missing = self
                    .effects
                    .slots()
                    .iter()
                    .filter(|s| s.error.is_some())
                    .count();
                self.notify(if missing == 0 {
                    tr!("Effects imported")
                } else {
                    tr!("Effects imported; {} of them did not load", missing)
                });
                self.schedule_save();
            }
            Err(error) => self.notify(error),
        }
        self.push();
    }

    fn export_effects(&mut self, path: PathBuf) {
        match std::fs::write(&path, self.effects.export()) {
            Ok(()) => self.notify(tr!("Effects exported")),
            Err(error) => self.notify(tr!("Couldn't save the file: {}", error)),
        }
        self.push();
    }
}

fn fx_library_vendor_key(vendor: &str) -> String {
    vendor.trim().to_lowercase()
}

fn fx_folder_name(vendor: &str) -> String {
    if vendor.trim().is_empty() {
        tr!("Other").to_string()
    } else {
        vendor.trim().to_owned()
    }
}

fn fx_row(param: &fx::Param) -> FxParam {
    FxParam {
        title: param.title.as_str().into(),
        value: param.value as f32,
        text: param.text.as_str().into(),
        read_only: param.read_only,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot};

    use super::*;
    use crate::device::protocol::{STATE_WORDS, Write};

    fn setup() -> (App, mpsc::Receiver<Command>) {
        setup_with(false)
    }

    /// A connected device; `mixer`: with the Windows driver's software mixer.
    fn setup_with(mixer: bool) -> (App, mpsc::Receiver<Command>) {
        i_slint_backend_testing::init_no_event_loop();
        let app = App::new().unwrap();
        crate::i18n::set(Language::English);
        let (tx, rx) = mpsc::channel();
        CONTROLLER.with(|c| *c.borrow_mut() = Some(Controller::new(tx, true)));
        connect(&app);
        with(|c| c.attach(app.clone_strong()));
        let mut state = RawState([0; STATE_WORDS]);
        Mix {
            enabled: true,
            ..Mix::default()
        }
        .all_writes()
        .into_iter()
        .for_each(|w| state.apply(w));
        let info = DeviceInfo {
            product: "MiniFuse 1".into(),
            serial: "TEST".into(),
            firmware: "1.5.0".into(),
        };
        with(|c| {
            c.on_event(Event::Connected {
                info,
                state,
                live: true,
                mixer,
            })
        });
        (app, rx)
    }

    /// The interactive element with this label (texts share their label).
    fn control(app: &App, label: &str) -> Option<ElementHandle> {
        app.root_element()
            .query_descendants()
            .match_predicate({
                let label = label.to_owned();
                move |e| {
                    e.accessible_label().is_some_and(|l| l == label)
                        && e.accessible_role() != Some(AccessibleRole::Text)
                }
            })
            .find_first()
    }

    fn writes(rx: &mpsc::Receiver<Command>) -> Vec<Write> {
        rx.try_iter()
            .flat_map(|command| match command {
                Command::Write(writes) => writes,
                _ => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn buttons_send_writes_and_light_up() {
        let (app, rx) = setup();
        let inst = control(&app, "INST").unwrap();
        assert_eq!(inst.accessible_checked(), Some(false));
        inst.invoke_accessible_default_action();
        assert_eq!(writes(&rx), vec![(Param::InputInst, 0, 1)]);
        assert_eq!(inst.accessible_checked(), Some(true));

        let mute = control(&app, "Mute USB 1-2").unwrap();
        assert_eq!(mute.accessible_checked(), Some(false));
        mute.invoke_accessible_default_action();
        assert_eq!(mute.accessible_checked(), Some(true));
        assert_eq!(
            writes(&rx),
            vec![(Param::MixMute, 2, 1), (Param::MixMute, 3, 1)]
        );
        control(&app, "Mix → outputs")
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(writes(&rx), vec![(Param::MixToOutputs, 0, 1)]);
    }

    #[test]
    fn faders_send_levels() {
        let (app, rx) = setup();
        let mix = control(&app, "Mix").unwrap();
        mix.set_accessible_value("-6");
        assert_eq!(
            writes(&rx),
            vec![(Param::MixOutputLevel, 0, (-6i16 * 256) as u16)]
        );
        assert_eq!(mix.accessible_value().as_deref(), Some("-6.0"));
        mix.invoke_accessible_increment_action();
        assert_eq!(mix.accessible_value().as_deref(), Some("-5.5"));
        mix.set_accessible_value("20");
        assert_eq!(
            mix.accessible_value().as_deref(),
            Some("0.0"),
            "clamped to the range"
        );

        let usb = control(&app, "USB 3-4").unwrap();
        usb.set_accessible_value("0");
        let raw = (crate::device::protocol::stereo_to_raw(0.0)) as u16;
        assert_eq!(writes(&rx).last(), Some(&(Param::MixLevelRight, 5, raw)));

        control(&app, "Pan Input 1")
            .unwrap()
            .set_accessible_value("0");
        let sent = writes(&rx);
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[1],
            (
                Param::MixLevelRight,
                0,
                crate::device::protocol::LEVEL_OFF as u16
            )
        );
    }

    #[test]
    fn loopback_switch_hides_the_mixer() {
        let (app, rx) = setup();
        assert!(control(&app, "USB 1-2").is_some());
        let switch = control(&app, "Loopback").unwrap();
        switch.invoke_accessible_default_action();
        assert_eq!(writes(&rx), vec![(Param::Loopback, 0, 0)]);
        assert_eq!(switch.accessible_checked(), Some(false));
        assert!(control(&app, "USB 1-2").is_none());
    }

    #[test]
    fn device_changes_show_up_and_rates_are_selectable() {
        let (app, rx) = setup();
        let mut state = RawState([0; STATE_WORDS]);
        state.apply((Param::Input48V, 0, 1));
        with(|c| c.on_event(Event::State(state)));
        assert_eq!(
            control(&app, "+48V").unwrap().accessible_checked(),
            Some(true)
        );
        assert!(
            control(&app, "USB 1-2").is_none(),
            "loopback is off in this state"
        );

        let rate = SampleRate {
            current: Some(48_000),
            available: vec![44_100, 48_000, 96_000],
            settable: true,
        };
        with(|c| c.on_event(Event::SampleRate(Some(rate))));
        let combo = control(&app, "Sample rate").unwrap();
        assert_eq!(combo.accessible_value().as_deref(), Some("48 kHz"));
        app.invoke_rate_selected(2);
        assert!(
            rx.try_iter()
                .any(|c| matches!(c, Command::SetSampleRate(96_000)))
        );
    }

    fn mixer_gains(rx: &mpsc::Receiver<Command>) -> sls::Gains {
        let mut gains = sls::Gains::default();
        for command in rx.try_iter() {
            if let Command::Mixer(more) = command {
                gains.extend(more);
            }
        }
        gains
    }

    #[test]
    fn numbers_are_read_as_typed() {
        assert_eq!(parse_number("-6,5"), -6.5);
        assert_eq!(parse_number(" \u{2212}12 dB"), -12.0);
        assert_eq!(parse_number("3 дБ"), 3.0);
        assert_eq!(parse_number("abc"), NOT_A_NUMBER);
        assert_eq!(parse_number(""), NOT_A_NUMBER);
    }

    #[test]
    fn typed_levels_reach_the_device() {
        let (app, rx) = setup();
        let value = control(&app, "USB 1-2, dB").unwrap();
        value.set_accessible_value("-6,5");
        let raw = crate::device::protocol::stereo_to_raw(-6.5) as u16;
        assert_eq!(writes(&rx).last(), Some(&(Param::MixLevelRight, 3, raw)));
        assert_eq!(value.accessible_value().as_deref(), Some("-6.5"));
        value.set_accessible_value("ерунда");
        assert!(writes(&rx).is_empty());
        value.set_accessible_value("40");
        assert_eq!(value.accessible_value().as_deref(), Some("12.0"));
    }

    #[test]
    fn clicking_a_value_lets_you_type_it() {
        use slint::LogicalPosition;
        use slint::platform::{Key, PointerEventButton, WindowEvent};

        let (app, rx) = setup();
        app.window().set_size(slint::LogicalSize::new(700.0, 520.0));
        let value = control(&app, "Mix, dB").unwrap();
        let (p, size) = (value.absolute_position(), value.size());
        let at = LogicalPosition::new(p.x + size.width / 2.0, p.y + size.height / 2.0);
        let window = app.window();
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed {
            position: at,
            button,
        });
        window.dispatch_event(WindowEvent::PointerReleased {
            position: at,
            button,
        });
        let mut keys: Vec<slint::SharedString> =
            ["\u{2212}", "1", "2", ",", "5"].map(Into::into).to_vec();
        keys.push(Key::Return.into());
        for text in keys {
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        }
        assert_eq!(
            writes(&rx),
            vec![(Param::MixOutputLevel, 0, (-12.5f32 * 256.0) as i16 as u16)]
        );
        assert_eq!(value.accessible_value().as_deref(), Some("-12.5"));
    }

    #[test]
    fn software_mixer_sends_gains() {
        let (app, rx) = setup_with(true);
        assert!(
            control(&app, "Loopback").is_none(),
            "the device's loopback mixer stays hidden"
        );
        control(&app, "Main 1/2")
            .unwrap()
            .set_accessible_value("-6");
        let mut expected = Sls::default();
        assert_eq!(
            mixer_gains(&rx),
            expected.apply(SlsControl::Level {
                mix: 0,
                source: 1,
                db: -6.0,
            })
        );

        // One pan moves both channels of a stereo source.
        let pan = control(&app, "Pan Main 1/2").unwrap();
        pan.set_accessible_value("0.25");
        assert_eq!(mixer_gains(&rx).crosspoints.len(), 8);
        let main = with(|c| c.sls.mixes[0].sources[1]).unwrap();
        assert_eq!((main.pan_left, main.pan_right), (0.0, 0.5));
        assert_eq!(pan.accessible_value().as_deref(), Some("0.25"));
        assert_eq!(app.get_sources().row_data(1).unwrap().pan_label, "L50");

        let tab = control(&app, "Mix 5/6").unwrap();
        tab.invoke_accessible_default_action();
        assert_eq!(tab.accessible_checked(), Some(true));
        let mute = control(&app, "Mute Virtual 5/6").unwrap();
        assert_eq!(mute.accessible_checked(), Some(false));
        mute.invoke_accessible_default_action();
        let gains = mixer_gains(&rx);
        assert_eq!(gains.crosspoints.len(), 4);
        assert!(gains.crosspoints.iter().all(|p| p.2 == 0));
        assert_eq!(mute.accessible_checked(), Some(true));

        control(&app, "Output, dB")
            .unwrap()
            .set_accessible_value("-12,5");
        assert_eq!(mixer_gains(&rx).outputs.len(), 2);
        assert_eq!(with(|c| c.sls.mixes[2].output_db), Some(-12.5));

        let meters = sls::Meters {
            sources: [[-20.0, -30.0]; sls::SOURCES],
            mixes: [[-6.0, -7.0]; sls::MIXES],
        };
        with(|c| c.on_event(Event::MixerMeters(meters)));
        assert_eq!(
            control(&app, "Virtual 7/8 R")
                .unwrap()
                .accessible_value()
                .as_deref(),
            Some("-30.0")
        );
        assert_eq!(app.get_mix_meter_left(), -6.0);
        // The meters are after the fader.
        control(&app, "Virtual 7/8, dB")
            .unwrap()
            .set_accessible_value("-10");
        assert_eq!(
            control(&app, "Virtual 7/8 R")
                .unwrap()
                .accessible_value()
                .as_deref(),
            Some("-40.0")
        );
    }

    #[test]
    fn arrow_keys_move_the_focused_control() {
        let (app, rx) = setup_with(true);
        let press = |key: slint::platform::Key| {
            use slint::platform::WindowEvent;
            app.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            app.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        };
        // Tab reaches the fader of Input 1 first, then its pan.
        press(slint::platform::Key::Tab);
        press(slint::platform::Key::DownArrow);
        assert_eq!(with(|c| c.sls.mixes[0].sources[0].level_db), Some(-0.5));
        press(slint::platform::Key::PageDown);
        assert_eq!(with(|c| c.sls.mixes[0].sources[0].level_db), Some(-6.5));
        press(slint::platform::Key::Tab);
        press(slint::platform::Key::RightArrow);
        assert_eq!(with(|c| c.sls.mixes[0].sources[0].pan_left), Some(0.55));
        assert!(!mixer_gains(&rx).crosspoints.is_empty());
    }

    #[test]
    fn mono_sums_a_stereo_source() {
        let (app, rx) = setup_with(true);
        assert!(
            control(&app, "Mono Input 1").is_none(),
            "the input is mono anyway"
        );
        let mono = control(&app, "Mono Main 1/2").unwrap();
        assert_eq!(mono.accessible_checked(), Some(false));
        mono.invoke_accessible_default_action();
        assert_eq!(mono.accessible_checked(), Some(true));
        let main = with(|c| c.sls.mixes[0].sources[1]).unwrap();
        assert_eq!((main.pan_left, main.pan_right), (0.5, 0.5));
        assert_eq!(mixer_gains(&rx).crosspoints.len(), 8);
        control(&app, "Pan Main 1/2")
            .unwrap()
            .set_accessible_value("0.25");
        let main = with(|c| c.sls.mixes[0].sources[1]).unwrap();
        assert_eq!((main.pan_left, main.pan_right), (0.25, 0.25));
    }

    #[test]
    fn the_accent_color_is_a_setting() {
        let (app, _rx) = setup();
        app.set_settings_open(true);
        assert_eq!(app.global::<Theme>().get_accent_index(), 0);
        control(&app, "Teal")
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(with(|c| c.settings.accent), Some(Accent::Teal));
        assert_eq!(app.global::<Theme>().get_accent_index(), 2);

        // A color of one's own, typed as HEX.
        let hex = control(&app, "Accent color, HEX").unwrap();
        hex.set_accessible_value("#12AB34");
        assert_eq!(with(|c| c.settings.accent), Some(Accent::Custom));
        assert_eq!(
            with(|c| c.settings.custom_accent.clone()).as_deref(),
            Some("#12ab34")
        );
        let theme = app.global::<Theme>();
        assert_eq!(theme.get_accent_index(), 5);
        assert_eq!(
            theme.get_accent(),
            slint::Color::from_rgb_u8(0x12, 0xab, 0x34)
        );
        assert_eq!(app.get_accent_hex(), "12ab34");
        assert!(app.get_accent_hex_valid());
        // Typos keep the color and mark the field; unfinished digits do not.
        hex.set_accessible_value("12ab3");
        assert!(app.get_accent_hex_valid());
        hex.set_accessible_value("12ab3x");
        assert!(!app.get_accent_hex_valid());
        assert_eq!(app.get_accent_hex(), "12ab34");
        // A light color gets dark text.
        hex.set_accessible_value("fe0");
        assert_eq!(
            theme.get_on_accent(),
            slint::Color::from_rgb_u8(0x1d, 0x1d, 0x1f)
        );
        // Back to a preset, which keeps the own color for later.
        control(&app, "Orange")
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(theme.get_accent_index(), 0);
        assert_eq!(
            theme.get_on_accent(),
            slint::Color::from_rgb_u8(0xff, 0xff, 0xff)
        );
        control(&app, "Custom")
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(theme.get_accent_index(), 5);
        assert_eq!(
            theme.get_accent(),
            slint::Color::from_rgb_u8(0xff, 0xee, 0x00)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn effects_buffer_is_selectable_and_saved() {
        let (app, _) = setup();
        app.set_settings_open(true);
        assert!(control(&app, "Effects buffer size").is_some());
        assert_eq!(app.get_fx_buffer_sizes().row_count(), 7);
        assert_eq!(app.get_fx_buffer_index(), 0);
        app.invoke_fx_buffer_selected(3);
        assert_eq!(app.get_fx_buffer_index(), 3);
        app.invoke_fx_buffer_selected(-1);
        let saved = with(|c| serde_json::to_string(&c.settings.effects).unwrap()).unwrap();
        let restored: crate::settings::EffectsSettings = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.buffer_frames, Some(128));
        app.invoke_fx_buffer_selected(0);
        assert_eq!(app.get_fx_buffer_index(), 0);
        assert_eq!(with(|c| c.settings.effects.buffer_frames), Some(None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pipewire_setting_distinguishes_default_from_override() {
        let (app, _) = setup();
        app.set_settings_open(true);
        with(|c| {
            c.pipewire_quantum = Some((1024, 128));
            c.push();
        });
        assert!(control(&app, "PipeWire system quantum").is_some());
        assert_eq!(app.get_pipewire_quantum_index(), 3);
        assert!(app.get_pipewire_quantum_status().contains("1024"));
        with(|c| {
            c.pipewire_quantum = Some((1024, 0));
            c.push();
        });
        assert_eq!(app.get_pipewire_quantum_index(), 0);
    }

    #[test]
    fn asio_settings_follow_the_driver() {
        let (app, rx) = setup_with(true);
        app.set_settings_open(true);
        assert!(control(&app, "ASIO buffer size").is_none());
        let asio = Asio {
            sizes: vec![64, 128, 256],
            size: 128,
            safe_mode: true,
        };
        with(|c| c.on_event(Event::Asio(Some(asio))));
        let combo = control(&app, "ASIO buffer size").unwrap();
        assert_eq!(combo.accessible_value().as_deref(), Some("128"));
        app.invoke_asio_size_selected(2);
        control(&app, "Safe Mode")
            .unwrap()
            .invoke_accessible_default_action();
        let sent: Vec<(u32, bool)> = rx
            .try_iter()
            .filter_map(|command| match command {
                Command::SetAsio { size, safe_mode } => Some((size, safe_mode)),
                _ => None,
            })
            .collect();
        assert_eq!(sent, vec![(256, true), (256, false)]);
        assert_eq!(combo.accessible_value().as_deref(), Some("256"));
    }

    #[test]
    fn channels_can_be_renamed() {
        let (app, _rx) = setup_with(true);
        let name = control(&app, "Name of Virtual 5/6").unwrap();
        assert_eq!(name.accessible_value().as_deref(), Some("Virtual 5/6"));
        name.set_accessible_value("  Zoom ");
        assert_eq!(name.accessible_value().as_deref(), Some("Zoom"));
        let row = app.get_sources().row_data(3).unwrap();
        assert!(row.custom);
        assert_eq!(row.channel, "Virtual 5/6");
        assert!(control(&app, "Mute Zoom").is_some());
        assert_eq!(
            with(|c| c
                .settings
                .names
                .get("TEST")
                .and_then(|n| n.get(3).map(str::to_owned))),
            Some(Some("Zoom".to_owned()))
        );
        // The same source in the device's loopback mixer shares the name.
        control(&app, "Name of Input 1")
            .unwrap()
            .set_accessible_value("Голос");
        assert_eq!(app.get_input_label().text, "Голос");
        assert_eq!(app.get_loopback_labels().row_data(0).unwrap().text, "Голос");
        // Typing the channel's own name drops the custom one.
        name.set_accessible_value("virtual 5/6");
        assert_eq!(with(|c| c.names.get(3).map(str::to_owned)), Some(None));
        assert!(!app.get_sources().row_data(3).unwrap().custom);
        let exported = with(|c| presets::to_mfp(&c.snapshot(), &[])).unwrap();
        assert!(exported.contains("SLS_Input_Name_0\nГолос\n"));
        assert!(exported.contains("SLS_VirtualInput_Name_1\n\n"));
    }

    #[test]
    fn autostart_is_offered_in_settings() {
        let (app, _rx) = setup();
        app.set_settings_open(true);
        assert!(control(&app, "Start at login").is_some());
    }

    #[test]
    fn effects_are_added_tuned_and_removed() {
        let _turn = fx::rack::tests::TURN
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(library) = fx::build_amplifier("ui") else {
            eprintln!("no C compiler: skipped");
            return;
        };
        let (app, _rx) = setup();
        with(Controller::load_effects);
        control(&app, "Effects")
            .unwrap()
            .invoke_accessible_default_action();
        assert!(app.get_effects_open());
        assert_eq!(app.get_fx_slots().row_count(), 0);
        with(|c| {
            c.fx_library = vec![fx::Descriptor {
                format: fx::Format::Ladspa,
                path: library,
                uid: "4242".into(),
                name: "Test Amplifier".into(),
                vendor: "VibeFuse".into(),
                is_instrument: false,
            }];
            c.fx_adding = true;
            c.refresh_fx_library();
            c.push();
        });
        control(&app, "VibeFuse")
            .unwrap()
            .invoke_accessible_default_action();
        // Picking the first effect switches the effects on.
        control(&app, "Test Amplifier")
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(app.get_fx_slots().row_count(), 1);
        assert!(app.get_fx_enabled() && app.get_fx_active());
        assert_eq!(app.get_fx_selected(), 0);
        assert_eq!(app.get_fx_params().row_count(), 1);

        control(&app, "Gain").unwrap().set_accessible_value("0.75");
        assert_eq!(app.get_fx_params().row_data(0).unwrap().text, "3.00");
        // Typed as the plug-in writes it, or as a percentage.
        let typed = control(&app, "Value of Gain").unwrap();
        typed.set_accessible_value("2,5");
        assert_eq!(app.get_fx_params().row_data(0).unwrap().text, "2.50");
        typed.set_accessible_value("25%");
        assert_eq!(app.get_fx_params().row_data(0).unwrap().text, "1.00");
        typed.set_accessible_value("loud");
        assert!(app.get_message().contains("loud"), "nonsense is refused");
        typed.set_accessible_value("3");
        let mut samples = vec![0.1; 8];
        assert!(fx::rack::process(&mut samples, 48_000.0));
        assert!((samples[0] - 0.3).abs() < 1e-6, "gain 3: {}", samples[0]);

        let switch = app
            .root_element()
            .query_descendants()
            .match_accessible_role(AccessibleRole::Switch)
            .match_predicate(|e| e.accessible_label().is_some_and(|l| l == "Test Amplifier"))
            .find_first()
            .unwrap();
        switch.invoke_accessible_default_action();
        assert!(app.get_fx_slots().row_data(0).unwrap().bypassed);
        assert!(!app.get_fx_active());

        // When no outputs could be read, the reason is shown even while off.
        with(|c| {
            c.fx_outputs.clear();
            c.fx_status.problem = Some("ASIO busy".into());
            c.push();
        });
        assert_eq!(app.get_fx_note(), "ASIO busy");

        // The output is picked from the list; a missing one stays shown.
        with(|c| {
            c.fx_status.problem = None;
            c.fx_outputs = vec![fx::output::Output {
                id: "phones".into(),
                name: "Phones".into(),
            }];
            c.settings.effects.output = Some("gone".into());
            c.settings.effects.output_name = "Cable".into();
            c.push();
        });
        let outputs: Vec<SharedString> = app.get_fx_outputs().iter().collect();
        assert_eq!(outputs, ["Phones", "Cable (not connected)"]);
        assert_eq!(app.get_fx_output_index(), 1);
        app.invoke_fx_output_selected(0);
        assert_eq!(app.get_fx_output_index(), 0);

        with(Controller::flush);
        let saved = with(|c| c.settings.effects.clone()).unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.output.as_deref(), Some("phones"));
        assert_eq!(saved.chain.len(), 1);
        assert!(saved.chain[0].bypassed);
        assert_eq!(saved.chain[0].params, [(0, 0.75)]);

        control(&app, "Remove")
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(app.get_fx_slots().row_count(), 0);
        assert_eq!(app.get_fx_selected(), -1);
        with(|c| c.effects.set_enabled(false));
    }

    #[test]
    fn effects_can_be_reordered() {
        let _turn = fx::rack::tests::TURN
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (app, _rx) = setup();
        let entry = |name: &str| fx::Entry {
            format: fx::Format::Vst3,
            path: PathBuf::from(format!("/nowhere/{name}.vst3")),
            uid: "00".repeat(16),
            name: name.into(),
            bypassed: false,
            params: Vec::new(),
            state: String::new(),
        };
        with(|c| {
            c.effects
                .load(&[entry("EQ"), entry("Compressor"), entry("Limiter")]);
            c.fx_loaded = true;
            c.fx_selected = Some(0);
            c.push();
        });
        control(&app, "Effects")
            .unwrap()
            .invoke_accessible_default_action();
        let names = |app: &App| -> Vec<String> {
            app.get_fx_slots()
                .iter()
                .map(|slot| slot.name.to_string())
                .collect()
        };
        assert_eq!(names(&app), ["EQ", "Compressor", "Limiter"]);

        app.invoke_fx_reorder(0, 2);
        assert_eq!(names(&app), ["Compressor", "Limiter", "EQ"]);
        assert_eq!(app.get_fx_selected(), 2);

        app.invoke_fx_reorder(2, 0);
        assert_eq!(names(&app), ["EQ", "Compressor", "Limiter"]);
        assert_eq!(app.get_fx_selected(), 0);

        control(&app, "Remove")
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(names(&app), ["Compressor", "Limiter"]);
        with(|c| c.effects.clear());
    }

    #[test]
    fn closing_the_window_keeps_the_app_in_the_tray() {
        let (app, rx) = setup();
        let _ = rx.try_iter().count();
        app.window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        assert_eq!(with(|c| c.app.is_none()), Some(true));
        assert!(
            rx.try_iter()
                .any(|c| matches!(c, Command::Pace(Pace::Background)))
        );
        // Opening it again builds a new window with the current state.
        show_window();
        let reopened = with(|c| c.app.as_ref().map(ComponentHandle::clone_strong))
            .flatten()
            .expect("reopened window");
        assert_eq!(reopened.get_device_name().as_str(), "MiniFuse 1");
        assert!(
            rx.try_iter()
                .any(|c| matches!(c, Command::Pace(Pace::Visible)))
        );
        // Opening again while minimized restores it.
        reopened.window().set_minimized(true);
        assert!(reopened.window().is_minimized());
        show_window();
        assert!(!reopened.window().is_minimized());
        // "Hide VibeFuse" in the tray menu does the same as closing.
        hide_window();
        assert_eq!(with(|c| c.app.is_none()), Some(true));
    }

    #[test]
    fn texts_follow_the_language() {
        let (app, _rx) = setup();
        crate::i18n::set(Language::Russian);
        with(|c| c.push());
        assert_eq!(app.get_input_label().text, "Вход 1");
        assert!(app.get_device_detail().contains("прошивка"));
        assert!(control(&app, "Выключить звук: USB 1-2").is_some());
        crate::i18n::set(Language::English);
        with(|c| c.push());
        assert_eq!(app.get_input_label().text, "Input 1");
        assert!(control(&app, "Mute USB 1-2").is_some());
    }

    #[test]
    fn newer_firmware_is_announced() {
        let (app, _rx) = setup();
        with(|c| c.on_firmware(Ok(Version::parse("1.6.0").unwrap())));
        assert!(app.get_firmware_update());
        assert!(app.get_device_detail().contains("1.6.0 available"));
        assert!(app.get_message().contains("1.6.0"));
        with(|c| c.on_firmware(Ok(Version::parse("1.5.0").unwrap())));
        assert!(!app.get_firmware_update());
        assert!(app.get_firmware_text().contains("up to date"));
    }

    #[test]
    fn newer_app_version_is_announced() {
        let (app, _rx) = setup();
        app.set_settings_open(true);
        assert!(control(&app, "Check for updates").is_some());
        assert!(app.get_app_update_text().contains("GPL 3.0"));
        with(|c| c.on_app_update(Ok(Version::parse("99.0.0").unwrap())));
        assert!(app.get_app_update());
        assert!(app.get_app_update_text().contains("99.0.0"));
        assert!(app.get_message().contains("99.0.0"));
        assert!(control(&app, "Download…").is_some());
        with(|c| c.on_app_update(Ok(update::current().unwrap())));
        assert!(!app.get_app_update());
        assert!(app.get_app_update_text().contains("up to date"));
        with(|c| c.on_app_update(Err("offline".into())));
        assert!(!app.get_app_update());
        assert_eq!(app.get_app_update_text(), "Couldn't check: offline");
    }

    #[test]
    fn effects_only_load_at_start_when_active() {
        let (_app, _rx) = setup();
        assert_eq!(with(|c| c.effects_needed_at_start()), Some(false));

        let entry = fx::Entry {
            format: fx::Format::Ladspa,
            path: PathBuf::from("plugin.so"),
            uid: "1".into(),
            name: "Plugin".into(),
            bypassed: false,
            params: Vec::new(),
            state: String::new(),
        };
        with(|c| {
            c.settings.effects.chain.push(entry);
            c.settings.effects.enabled = false;
        });
        assert_eq!(with(|c| c.effects_needed_at_start()), Some(false));

        with(|c| {
            c.settings.effects.enabled = true;
            c.settings.effects.chain[0].bypassed = true;
        });
        assert_eq!(with(|c| c.effects_needed_at_start()), Some(false));

        with(|c| c.settings.effects.chain[0].bypassed = false);
        assert_eq!(with(|c| c.effects_needed_at_start()), Some(true));
    }

    #[test]
    fn rises_at_once_and_falls_steadily() {
        let start = Instant::now();
        let mut meter = Meter {
            updated_at: start,
            ..Meter::default()
        };
        meter.feed(1.0, start);
        assert_eq!(meter.display_db(), 0.0);
        meter.feed(0.0, start + Duration::from_millis(500));
        assert_eq!(meter.display_db(), -13.0);
        meter.feed(0.0, start + Duration::from_secs(10));
        assert_eq!(meter.display_db(), FLOOR_DB);
    }
}
