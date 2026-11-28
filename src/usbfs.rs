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
use std::time::Duration;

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
    /// Link speed in megabits a second: 480 for USB 2, 5000 and up for
    /// USB 3.
    pub speed: u32,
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
                // "1.5" for the slowest devices; the rest are whole numbers.
                speed: attribute(&path, "speed")?.parse::<f32>().ok()? as u32,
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
    /// The device descriptor followed by its configuration descriptors.
    descriptors: Vec<u8>,
}

/// Open the device's node, refusing it if the node now belongs to different
/// hardware than sysfs described.
pub fn open(device: &Device) -> io::Result<Handle> {
    let file = OpenOptions::new().read(true).write(true).open(device.node())?;
    let mut descriptors = Vec::new();
    (&file).take(4096).read_to_end(&mut descriptors)?;
    // idVendor is at byte 8 of the device descriptor and idProduct at 10,
    // both little-endian.
    let id = |at| Some(u16::from_le_bytes([*descriptors.get(at)?, *descriptors.get(at + 1)?]));
    if (id(8), id(10)) != (Some(device.vendor), Some(device.product)) {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    Ok(Handle { file, descriptors })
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

    /// Take exclusive use of an interface and its bulk endpoints.
    /// `EBUSY` means another program holds it. Closing the pipe releases it.
    pub fn claim_bulk(self, interface: u8) -> io::Result<Pipe> {
        let (output, input) = bulk_endpoints(&self.descriptors, interface);
        let missing = || io::Error::from_raw_os_error(libc::ENXIO);
        let output = output.ok_or_else(missing)?;
        let mut number = libc::c_uint::from(interface);
        // SAFETY: CLAIM_INTERFACE reads one unsigned int.
        let r = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                CLAIM_INTERFACE as _,
                &mut number as *mut libc::c_uint,
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Pipe {
            file: self.file,
            output,
            input,
        })
    }
}

/// The first bulk OUT and bulk IN endpoint addresses of an interface, from
/// the first configuration.
fn bulk_endpoints(descriptors: &[u8], interface: u8) -> (Option<u8>, Option<u8>) {
    const CONFIGURATION: u8 = 2;
    const INTERFACE: u8 = 4;
    const ENDPOINT: u8 = 5;
    let (mut output, mut input) = (None, None);
    let mut inside = false;
    // Skip the 18-byte device descriptor. Each descriptor after it starts
    // with its own length and type.
    let mut rest = descriptors.get(18..).unwrap_or_default();
    let mut first = true;
    while let [length, kind, ..] = *rest {
        // A length that is too short or runs past the end is damage: stop.
        let Some((descriptor, after)) = rest.split_at_checked(length.into()).filter(|_| length >= 2) else {
            break;
        };
        match (kind, descriptor) {
            (CONFIGURATION, _) if !first => break,
            // bInterfaceNumber, bAlternateSetting
            (INTERFACE, [_, _, number, alternate, ..]) => inside = (*number, *alternate) == (interface, 0),
            // bEndpointAddress, bmAttributes: transfer type 2 is bulk, and
            // the top address bit is set for IN.
            (ENDPOINT, [_, _, address, attributes, ..]) if inside && attributes & 3 == 2 => {
                let slot = if address & 0x80 == 0 { &mut output } else { &mut input };
                slot.get_or_insert(*address);
            }
            _ => {}
        }
        first = false;
        rest = after;
    }
    (output, input)
}

/// A claimed interface with a bulk endpoint to write to and, usually, one to
/// read from.
pub struct Pipe {
    file: File,
    /// Endpoint address with the direction bit clear.
    output: u8,
    /// Endpoint address with the direction bit set.
    input: Option<u8>,
}

impl Pipe {
    /// Send all of `data`. Empty data sends a zero-length packet.
    pub fn write(&self, data: &[u8], timeout: Duration) -> io::Result<()> {
        // SAFETY: `output` is an OUT endpoint, so the kernel only reads the
        // `data.len()` bytes behind the pointer.
        let sent = unsafe { self.bulk(self.output, data.as_ptr().cast_mut(), data.len(), timeout)? };
        if sent == data.len() {
            Ok(())
        } else {
            Err(io::ErrorKind::WriteZero.into())
        }
    }

    /// Receive one transfer of at most `buffer.len()` bytes. Returns how many
    /// arrived; `ErrorKind::TimedOut` if nothing did.
    pub fn read(&self, buffer: &mut [u8], timeout: Duration) -> io::Result<usize> {
        // SAFETY: the kernel writes at most `buffer.len()` bytes into an
        // exclusively borrowed buffer.
        let input = self.input.ok_or_else(|| io::Error::from_raw_os_error(libc::ENXIO))?;
        let received = unsafe { self.bulk(input, buffer.as_mut_ptr(), buffer.len(), timeout)? };
        Ok(received.min(buffer.len()))
    }

    /// # Safety
    /// `data` must be valid for `length` bytes: for reads if the endpoint is
    /// OUT, for writes if it is IN.
    unsafe fn bulk(&self, endpoint: u8, data: *mut u8, length: usize, timeout: Duration) -> io::Result<usize> {
        let too_long = |_| io::Error::from_raw_os_error(libc::EINVAL);
        let mut transfer = BulkTransfer {
            endpoint: endpoint.into(),
            length: u32::try_from(length).map_err(too_long)?,
            // Zero would mean "wait for ever".
            timeout_ms: u32::try_from(timeout.as_millis()).map_err(too_long)?.max(1),
            data: data.cast(),
        };
        // SAFETY: BULK is the request number for exactly this struct, and the
        // caller vouches for `data`.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), BULK as _, &mut transfer as *mut BulkTransfer) };
        usize::try_from(r).map_err(|_| io::Error::last_os_error())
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

/// `struct usbdevfs_bulktransfer`.
#[repr(C)]
struct BulkTransfer {
    endpoint: libc::c_uint,
    length: libc::c_uint,
    timeout_ms: libc::c_uint,
    data: *mut libc::c_void,
}

// Direction bits as used on x86, ARM and RISC-V.
const WRITE: u32 = 1;
const READ: u32 = 2;

const fn request<T>(direction: u32, number: u32) -> u32 {
    (direction << 30) | ((std::mem::size_of::<T>() as u32) << 16) | ((b'U' as u32) << 8) | number
}

const CONTROL: u32 = request::<ControlTransfer>(READ | WRITE, 0);
const BULK: u32 = request::<BulkTransfer>(READ | WRITE, 2);
const CLAIM_INTERFACE: u32 = request::<libc::c_uint>(READ, 15);

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;

    /// Values printed by a C program built against <linux/usbdevice_fs.h>.
    #[test]
    fn request_numbers_match_kernel_headers() {
        assert_eq!(CONTROL, 0xc018_5500);
        assert_eq!(BULK, 0xc018_5502);
        assert_eq!(CLAIM_INTERFACE, 0x8004_550f);
    }

    #[test]
    fn node_path_is_zero_padded() {
        let device = Device {
            vendor: 0x03e7,
            product: 0xf63d,
            version: 0x0200,
            bus: 8,
            number: 2,
            speed: 5000,
        };
        assert_eq!(device.node(), PathBuf::from("/dev/bus/usb/008/002"));
    }

    /// A device descriptor, then a configuration with a video interface
    /// (interrupt endpoint) and a vendor interface with two bulk endpoints.
    fn descriptors() -> Vec<u8> {
        let mut d = vec![0u8; 18];
        d.extend([9, 2, 0, 0, 2, 1, 0, 0x80, 20]);
        d.extend([9, 4, 1, 0, 1, 0x0e, 1, 0, 0]);
        d.extend([7, 5, 0x83, 3, 16, 0, 8]);
        d.extend([9, 4, 0, 0, 2, 0xff, 0, 0, 0]);
        d.extend([7, 5, 0x01, 2, 0, 4, 0]);
        d.extend([6, 0x30, 0, 0, 0, 0]); // SuperSpeed companion
        d.extend([7, 5, 0x81, 2, 0, 4, 0]);
        d
    }

    #[test]
    fn bulk_endpoints_come_from_the_requested_interface() {
        assert_eq!(bulk_endpoints(&descriptors(), 0), (Some(0x01), Some(0x81)));
        assert_eq!(bulk_endpoints(&descriptors(), 1), (None, None));
    }

    #[test]
    fn damaged_descriptors_are_survived() {
        let good = descriptors();
        for end in 0..good.len() {
            bulk_endpoints(&good[..end], 0);
        }
        let mut zero_length = good.clone();
        zero_length[18] = 0;
        assert_eq!(bulk_endpoints(&zero_length, 0), (None, None));
        let mut overlong = good;
        overlong[18 + 9] = 200;
        assert_eq!(bulk_endpoints(&overlong, 0), (None, None));
    }
}
