//! Linux USB transport for Arturia MiniFuse 1.
//!
//! Prefers `/dev/vibefuseN` (exposed by `driver/linux/vibefuse_usb.c`, bound to
//! unused DFU interface 3 so `snd-usb-audio` keeps streaming uninterrupted).
//! Falls back to `rusb` for mass-storage mode switching and helpful error
//! messages when the kernel module or udev rule is missing.

use std::ffi::{CString, c_char, c_int, c_ulong, c_void};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusb::UsbContext;

use super::linux_mixer::PipeWireMixer;
use super::{Bus, Device, DeviceInfo, Error, Found, Link, Result, SampleRate, protocol};

const TIMEOUT: Duration = Duration::from_millis(1000);
const MAX_MINORS: usize = 8;
const MAX_CTRL_DATA: usize = 64;
const O_RDWR: c_int = 2;

const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EPERM: i32 = 1;
const EACCES: i32 = 13;
const ENODEV: i32 = 19;
const EPIPE: i32 = 32;
const ESHUTDOWN: i32 = 108;

const fn ioc(dir: u64, ty: u8, nr: u8, size: usize) -> c_ulong {
    ((dir << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64)) as c_ulong
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VibefuseInfo {
    vendor_id: u16,
    product_id: u16,
    bcd_device: u16,
    reserved: u16,
    product: [u8; 64],
    serial: [u8; 64],
}

impl Default for VibefuseInfo {
    fn default() -> Self {
        Self {
            vendor_id: 0,
            product_id: 0,
            bcd_device: 0,
            reserved: 0,
            product: [0; 64],
            serial: [0; 64],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VibefuseCtrl {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    data: [u8; MAX_CTRL_DATA],
}

const VIBEFUSE_IOC_INFO: c_ulong = ioc(2, b'V', 1, size_of::<VibefuseInfo>());
const VIBEFUSE_IOC_CTRL: c_ulong = ioc(3, b'V', 2, size_of::<VibefuseCtrl>());

unsafe extern "C" {
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

fn c_buf_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

fn io_error(prefix: &str, err: std::io::Error) -> Error {
    match err.raw_os_error() {
        Some(ENODEV | EIO | ESHUTDOWN | EPIPE) => Error::gone(format!("{prefix}: {err}")),
        Some(EACCES | EPERM) => Error::new(crate::tr!("No access to the USB device")),
        _ => Error::new(format!("{prefix}: {err}")),
    }
}

fn usb_error(error: rusb::Error) -> Error {
    match error {
        rusb::Error::NoDevice | rusb::Error::NotFound | rusb::Error::Io => {
            Error::gone(format!("USB: {error}"))
        }
        rusb::Error::Access => Error::new(crate::tr!("No access to the USB device")),
        _ => Error::new(format!("USB: {error}")),
    }
}

struct KernelUsbLink {
    fd: c_int,
}

impl Drop for KernelUsbLink {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: `self.fd` is an owned file descriptor closed once.
            unsafe {
                close(self.fd);
            }
        }
    }
}

impl KernelUsbLink {
    fn open(path: &Path) -> std::result::Result<(Self, DeviceInfo), std::io::Error> {
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| std::io::Error::from_raw_os_error(ENOENT))?;
        // SAFETY: NUL-terminated path string.
        let fd = unsafe { open(c_path.as_ptr(), O_RDWR) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let link = Self { fd };
        let mut raw = VibefuseInfo::default();
        // SAFETY: `fd` is valid and `raw` matches `struct vibefuse_info`.
        let rc = unsafe { ioctl(link.fd, VIBEFUSE_IOC_INFO, (&raw mut raw).cast::<c_void>()) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let product = Some(c_buf_string(&raw.product))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "MiniFuse 1".to_owned());
        let serial = c_buf_string(&raw.serial);
        let info = DeviceInfo {
            product,
            serial,
            firmware: protocol::firmware_version(raw.bcd_device),
        };
        Ok((link, info))
    }

    fn control(&self, ctrl: &mut VibefuseCtrl) -> Result<usize> {
        // SAFETY: `self.fd` is valid and `ctrl` matches `struct vibefuse_ctrl`.
        let rc = unsafe {
            ioctl(
                self.fd,
                VIBEFUSE_IOC_CTRL,
                (ctrl as *mut VibefuseCtrl).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error("USB", std::io::Error::last_os_error()));
        }
        Ok(usize::from(ctrl.length).min(MAX_CTRL_DATA))
    }
}

impl Link for KernelUsbLink {
    fn get(&self, request: u8, value: u16, buf: &mut [u8]) -> Result<usize> {
        if buf.len() > MAX_CTRL_DATA {
            return Err(Error::new("USB control read too large"));
        }
        let mut ctrl = VibefuseCtrl {
            request_type: protocol::REQUEST_TYPE_IN,
            request,
            value,
            index: 0,
            length: buf.len() as u16,
            data: [0; MAX_CTRL_DATA],
        };
        let read = self.control(&mut ctrl)?;
        let count = read.min(buf.len());
        buf[..count].copy_from_slice(&ctrl.data[..count]);
        Ok(count)
    }

    fn set(&self, request: u8, value: u16, data: &[u8]) -> Result<()> {
        if data.len() > MAX_CTRL_DATA {
            return Err(Error::new("USB control write too large"));
        }
        let mut ctrl = VibefuseCtrl {
            request_type: protocol::REQUEST_TYPE_OUT,
            request,
            value,
            index: 0,
            length: data.len() as u16,
            data: [0; MAX_CTRL_DATA],
        };
        ctrl.data[..data.len()].copy_from_slice(data);
        let written = self.control(&mut ctrl)?;
        if written != data.len() {
            return Err(Error::new("short write"));
        }
        Ok(())
    }
}

struct MixerSupervisor {
    mixer: Option<PipeWireMixer>,
    failures: u32,
    next_probe: Instant,
    last_error: Option<String>,
}

impl MixerSupervisor {
    fn backoff(failures: u32) -> Duration {
        const STEPS: [u64; 5] = [5, 10, 20, 40, 60];
        let idx = failures.saturating_sub(1) as usize;
        Duration::from_secs(STEPS[idx.min(STEPS.len() - 1)])
    }

    fn start(serial: &str) -> Self {
        if !super::linux_mixer::hardware_endpoints_ready(serial) {
            return Self {
                mixer: None,
                failures: 0,
                next_probe: Instant::now() + Duration::from_secs(2),
                last_error: None,
            };
        }
        match PipeWireMixer::start(serial) {
            Ok(mixer) => Self {
                mixer: Some(mixer),
                failures: 0,
                next_probe: Instant::now(),
                last_error: None,
            },
            Err(err) => {
                eprintln!("PipeWire mixer disabled: {err}");
                Self {
                    mixer: None,
                    failures: 1,
                    next_probe: Instant::now() + Self::backoff(1),
                    last_error: Some(err),
                }
            }
        }
    }

    fn has_mixer(&self) -> bool {
        self.mixer.is_some()
    }

    fn set(&mut self, property: &[u8]) -> Result<()> {
        match &mut self.mixer {
            Some(mixer) => mixer.set(property),
            None => Err(Error::new("no software mixer")),
        }
    }

    fn get(&mut self, property: &mut [u8]) -> Result<()> {
        match &mut self.mixer {
            Some(mixer) => mixer.get(property),
            None => Err(Error::new("no software mixer")),
        }
    }

    fn poll(&mut self, serial: &str) -> Option<bool> {
        if let Some(mixer) = &mut self.mixer {
            mixer.sync_buffer_frames();
            if mixer.is_healthy() {
                return None;
            }
            return match mixer.recover_in_place(serial) {
                Ok(()) => {
                    self.failures = 0;
                    self.last_error = None;
                    None
                }
                Err(err) => {
                    if self.last_error.as_deref() != Some(err.as_str()) {
                        eprintln!("PipeWire mixer disabled: {err}");
                        self.last_error = Some(err);
                    }
                    self.mixer = None;
                    self.failures = self.failures.saturating_add(1);
                    self.next_probe = Instant::now() + Self::backoff(self.failures);
                    Some(false)
                }
            };
        }
        if Instant::now() < self.next_probe {
            return None;
        }
        if !super::linux_mixer::hardware_endpoints_ready(serial) {
            self.next_probe = Instant::now() + Duration::from_secs(2);
            return None;
        }
        match PipeWireMixer::start(serial) {
            Ok(mixer) => {
                self.mixer = Some(mixer);
                self.failures = 0;
                self.last_error = None;
                Some(true)
            }
            Err(err) => {
                if self.last_error.as_deref() != Some(err.as_str()) {
                    eprintln!("PipeWire mixer disabled: {err}");
                    self.last_error = Some(err);
                }
                self.failures = self.failures.saturating_add(1);
                self.next_probe = Instant::now() + Self::backoff(self.failures);
                None
            }
        }
    }
}

pub struct KernelUsbDevice {
    path: PathBuf,
    link: KernelUsbLink,
    info: DeviceInfo,
    mixer: MixerSupervisor,
}

impl Device for KernelUsbDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn is_live(&self) -> bool {
        true
    }

    fn is_attached(&mut self) -> bool {
        self.path.exists()
    }

    fn poll_mixer(&mut self) -> Option<bool> {
        self.mixer.poll(&self.info.serial)
    }

    fn session(&mut self, f: &mut dyn FnMut(&dyn Link) -> Result<()>) -> Result<()> {
        f(&self.link)
    }

    fn sample_rate(&mut self) -> Option<SampleRate> {
        super::linux_audio::sample_rate(&self.info.serial)
    }

    fn set_sample_rate(&mut self, rate: u32) -> Result<()> {
        super::linux_audio::set_sample_rate(rate).map_err(Error::new)
    }

    fn has_mixer(&self) -> bool {
        self.mixer.has_mixer()
    }

    fn mixer_set(&mut self, property: &[u8]) -> Result<()> {
        self.mixer.set(property)
    }

    fn mixer_get(&mut self, property: &mut [u8]) -> Result<()> {
        self.mixer.get(property)
    }
}

impl Link for rusb::DeviceHandle<rusb::Context> {
    fn get(&self, request: u8, value: u16, buf: &mut [u8]) -> Result<usize> {
        self.read_control(protocol::REQUEST_TYPE_IN, request, value, 0, buf, TIMEOUT)
            .map_err(usb_error)
    }

    fn set(&self, request: u8, value: u16, data: &[u8]) -> Result<()> {
        let written = self
            .write_control(protocol::REQUEST_TYPE_OUT, request, value, 0, data, TIMEOUT)
            .map_err(usb_error)?;
        if written != data.len() {
            return Err(Error::new("short write"));
        }
        Ok(())
    }
}

pub struct LibusbBus {
    context: Option<rusb::Context>,
}

impl LibusbBus {
    pub fn new() -> Self {
        Self { context: None }
    }

    fn context(&mut self) -> Result<rusb::Context> {
        if self.context.is_none() {
            let context = rusb::Context::new().map_err(|e| Error::new(format!("libusb: {e}")))?;
            self.context = Some(context);
        }
        Ok(self.context.clone().expect("context was just set"))
    }

    fn devices(&mut self, product: u16) -> Result<Vec<rusb::Device<rusb::Context>>> {
        let devices = self.context()?.devices().map_err(usb_error)?;
        Ok(devices
            .iter()
            .filter(|device| {
                device.device_descriptor().is_ok_and(|d| {
                    d.vendor_id() == protocol::VENDOR_ID && d.product_id() == product
                })
            })
            .collect())
    }
}

impl Bus for LibusbBus {
    fn scan(&mut self) -> Result<Found> {
        let mut saw_access_denied = false;
        for minor in 0..MAX_MINORS {
            let path = PathBuf::from(format!("/dev/vibefuse{minor}"));
            if !path.exists() {
                continue;
            }
            match KernelUsbLink::open(&path) {
                Ok((link, info)) => {
                    let mixer = MixerSupervisor::start(&info.serial);
                    return Ok(Found::Audio(Box::new(KernelUsbDevice {
                        path,
                        link,
                        info,
                        mixer,
                    })));
                }
                Err(err) if matches!(err.raw_os_error(), Some(EACCES | EPERM)) => {
                    saw_access_denied = true;
                }
                Err(err) if err.raw_os_error() == Some(ENOENT) => {}
                Err(err) => return Err(io_error("USB", err)),
            }
        }
        if saw_access_denied {
            return Ok(Found::Unavailable(crate::tr!(
                "No access to the USB device. Install the udev rule and reconnect your MiniFuse 1."
            )));
        }

        if let Some(device) = self.devices(protocol::PRODUCT_ID)?.into_iter().next() {
            return match LibusbDevice::open(&device) {
                Ok(mut dev) => {
                    let mut probe = [0u8; protocol::STATE_BYTES];
                    match dev.handle.get(protocol::REQ_GET_STATE, 0, &mut probe) {
                        Ok(_) => {
                            dev.mixer = MixerSupervisor::start(&dev.info.serial);
                            Ok(Found::Audio(Box::new(dev)))
                        }
                        Err(err)
                            if err.message.contains("Busy") || err.message.contains("busy") =>
                        {
                            Ok(Found::Unavailable(crate::tr!(
                                "Install the VibeFuse USB kernel module (driver/linux) so MiniFuse 1 can be controlled without interrupting audio."
                            )))
                        }
                        Err(err) => Err(err),
                    }
                }
                Err(_) if matches!(device.open(), Err(rusb::Error::Access)) => {
                    Ok(Found::Unavailable(crate::tr!(
                        "No access to the USB device. Install the udev rule and reconnect your MiniFuse 1."
                    )))
                }
                Err(_) if matches!(device.open(), Err(rusb::Error::Busy)) => {
                    Ok(Found::Unavailable(crate::tr!(
                        "Install the VibeFuse USB kernel module (driver/linux) so MiniFuse 1 can be controlled without interrupting audio."
                    )))
                }
                Err(error) => Err(error),
            };
        }
        if !self.devices(protocol::PRODUCT_ID_MSD)?.is_empty() {
            return Ok(Found::Storage);
        }
        Ok(Found::Nothing)
    }

    fn leave_storage_mode(&mut self) -> Result<()> {
        for device in self.devices(protocol::PRODUCT_ID_MSD)? {
            let handle = device.open().map_err(usb_error)?;
            let _ = handle.set_auto_detach_kernel_driver(true);
            let _ = handle.claim_interface(0);
            handle.set(
                protocol::REQ_SET_MODE,
                protocol::MODE_SELECTOR,
                &[protocol::MODE_AUDIO],
            )?;
        }
        Ok(())
    }
}

/// rusb decodes `bcdDevice`; the official app formats the raw value.
fn bcd(version: rusb::Version) -> u16 {
    let major = u16::from(version.major());
    (major / 10) << 12
        | (major % 10) << 8
        | u16::from(version.minor()) << 4
        | u16::from(version.sub_minor())
}

pub struct LibusbDevice {
    handle: rusb::DeviceHandle<rusb::Context>,
    info: DeviceInfo,
    mixer: MixerSupervisor,
}

impl LibusbDevice {
    fn open(device: &rusb::Device<rusb::Context>) -> Result<Self> {
        let descriptor = device.device_descriptor().map_err(usb_error)?;
        let handle = device.open().map_err(usb_error)?;
        let read = |index: Option<u8>| {
            index
                .and_then(|index| handle.read_string_descriptor_ascii(index).ok())
                .unwrap_or_default()
        };
        let product = Some(read(descriptor.product_string_index()))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "MiniFuse 1".to_owned());
        let serial = read(descriptor.serial_number_string_index());
        let info = DeviceInfo {
            product,
            serial,
            firmware: protocol::firmware_version(bcd(descriptor.device_version())),
        };
        Ok(Self {
            handle,
            info,
            mixer: MixerSupervisor {
                mixer: None,
                failures: 0,
                next_probe: Instant::now(),
                last_error: None,
            },
        })
    }
}

impl Device for LibusbDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn is_live(&self) -> bool {
        true
    }

    fn is_attached(&mut self) -> bool {
        let ours = self.handle.device();
        self.handle.context().devices().is_ok_and(|devices| {
            devices
                .iter()
                .any(|d| d.bus_number() == ours.bus_number() && d.address() == ours.address())
        })
    }

    fn poll_mixer(&mut self) -> Option<bool> {
        self.mixer.poll(&self.info.serial)
    }

    fn session(&mut self, f: &mut dyn FnMut(&dyn Link) -> Result<()>) -> Result<()> {
        f(&self.handle)
    }

    fn sample_rate(&mut self) -> Option<SampleRate> {
        super::linux_audio::sample_rate(&self.info.serial)
    }

    fn set_sample_rate(&mut self, rate: u32) -> Result<()> {
        super::linux_audio::set_sample_rate(rate).map_err(Error::new)
    }

    fn has_mixer(&self) -> bool {
        self.mixer.has_mixer()
    }

    fn mixer_set(&mut self, property: &[u8]) -> Result<()> {
        self.mixer.set(property)
    }

    fn mixer_get(&mut self, property: &mut [u8]) -> Result<()> {
        self.mixer.get(property)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn kernel_usb_ioctl_abi_matches_c_header() {
        assert_eq!(size_of::<VibefuseInfo>(), 136);
        assert_eq!(offset_of!(VibefuseInfo, vendor_id), 0);
        assert_eq!(offset_of!(VibefuseInfo, product_id), 2);
        assert_eq!(offset_of!(VibefuseInfo, bcd_device), 4);
        assert_eq!(offset_of!(VibefuseInfo, product), 8);
        assert_eq!(offset_of!(VibefuseInfo, serial), 72);

        assert_eq!(size_of::<VibefuseCtrl>(), 72);
        assert_eq!(offset_of!(VibefuseCtrl, request_type), 0);
        assert_eq!(offset_of!(VibefuseCtrl, request), 1);
        assert_eq!(offset_of!(VibefuseCtrl, value), 2);
        assert_eq!(offset_of!(VibefuseCtrl, index), 4);
        assert_eq!(offset_of!(VibefuseCtrl, length), 6);
        assert_eq!(offset_of!(VibefuseCtrl, data), 8);

        assert_eq!(VIBEFUSE_IOC_INFO, 0x8088_5601);
        assert_eq!(VIBEFUSE_IOC_CTRL, 0xC048_5602);
    }

    #[test]
    fn parses_nul_terminated_c_strings() {
        let mut buf = [0u8; 16];
        buf[..10].copy_from_slice(b"MiniFuse 1");
        assert_eq!(c_buf_string(&buf), "MiniFuse 1");
    }
}
