//! Raw USB access through the kernel's usbfs (`/dev/bus/usb`), for the
//! camera's private channel.
//!
//! Like `v4l2`, this file holds all the `unsafe` for its interface. Devices
//! are found through sysfs, and the identity of a node is checked again on
//! the open file, because device numbers are reused when hardware
//! re-enumerates.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// One USB device as sysfs lists it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Device {
    pub vendor: u16,
    pub product: u16,
    /// `bcdDevice`, the device's own version number (0x0200 is 2.00).
    pub version: u16,
    pub bus: u32,
    /// Number on its bus. A device gets a new one each time it re-enumerates.
    pub number: u32,
}

impl Device {
    pub fn node(&self) -> PathBuf {
        PathBuf::from(format!("/dev/bus/usb/{:03}/{:03}", self.bus, self.number))
    }
}

/// Every connected device from this vendor.
pub fn devices(vendor: u16) -> Vec<Device> {
    let Ok(dir) = fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|entry| {
            // Devices are "1-2.3"; interfaces ("1-2.3:1.0") and root hubs
            // ("usb1") are not what we are looking for.
            let name = entry.file_name();
            let name = name.to_str()?;
            if name.contains(':') || name.starts_with("usb") {
                return None;
            }
            let path = entry.path();
            let hex = |file| u16::from_str_radix(&attribute(&path, file)?, 16).ok();
            let decimal = |file| attribute(&path, file)?.parse::<u32>().ok();
            Some(Device {
                vendor: hex("idVendor")?,
                product: hex("idProduct")?,
                version: hex("bcdDevice")?,
                bus: decimal("busnum")?,
                number: decimal("devnum")?,
            })
        })
        .filter(|device| device.vendor == vendor)
        .collect()
}

fn attribute(device: &Path, file: &str) -> Option<String> {
    Some(fs::read_to_string(device.join(file)).ok()?.trim().to_string())
}

/// An open device node.
pub struct Handle {
    file: File,
}

/// Open the device's node, refusing it if the node now belongs to different
/// hardware than sysfs described.
pub fn open(device: &Device) -> io::Result<Handle> {
    let mut file = OpenOptions::new().read(true).write(true).open(device.node())?;
    // The node reads as the device descriptor: idVendor at byte 8, idProduct
    // at 10, both little-endian.
    let mut descriptor = [0u8; 18];
    file.read_exact(&mut descriptor)?;
    let vendor = u16::from_le_bytes([descriptor[8], descriptor[9]]);
    let product = u16::from_le_bytes([descriptor[10], descriptor[11]]);
    if (vendor, product) != (device.vendor, device.product) {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    Ok(Handle { file })
}

impl Handle {
    /// Send a control request that has no data stage.
    pub fn control(&self, request_type: u8, request: u8, value: u16, index: u16) -> io::Result<()> {
        let mut transfer = ControlTransfer {
            request_type,
            request,
            value,
            index,
            length: 0,
            timeout_ms: 1000,
            data: std::ptr::null_mut(),
        };
        // SAFETY: CONTROL is the request number for exactly this struct, and
        // with a length of zero the kernel never follows `data`.
        let r = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                CONTROL as _,
                &mut transfer as *mut ControlTransfer,
            )
        };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }
}

/// `struct usbdevfs_ctrltransfer` from <linux/usbdevice_fs.h>.
#[repr(C)]
struct ControlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout_ms: u32,
    data: *mut libc::c_void,
}

/// `USBDEVFS_CONTROL`: `_IOWR('U', 0, struct usbdevfs_ctrltransfer)`.
const CONTROL: u32 = (3 << 30) | ((std::mem::size_of::<ControlTransfer>() as u32) << 16) | ((b'U' as u32) << 8);

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;

    /// Value printed by a C program built against <linux/usbdevice_fs.h>.
    #[test]
    fn request_number_matches_kernel_headers() {
        assert_eq!(CONTROL, 0xc018_5500);
    }

    #[test]
    fn node_path_is_zero_padded() {
        let device = Device {
            vendor: 0x03e7,
            product: 0xf63d,
            version: 0x0200,
            bus: 8,
            number: 2,
        };
        assert_eq!(device.node(), PathBuf::from("/dev/bus/usb/008/002"));
    }
}
