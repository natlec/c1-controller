//! USB access through usbfs (`/dev/bus/usb`), used for the camera's vendor
//! interface.
//!
//! All `unsafe` code for usbfs is in this file. Devices are enumerated from
//! sysfs. Device numbers are reused when hardware re-enumerates, so [`open`]
//! re-checks the vendor and product ID on the open file descriptor.

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A USB device as listed in sysfs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Device {
    pub vendor: u16,
    pub product: u16,
    /// `bcdDevice`: the device's release number (0x0200 is 2.00).
    pub version: u16,
    pub bus: u32,
    /// Address on the bus. Changes each time the device re-enumerates.
    pub number: u32,
    /// Link speed in Mbit/s: 480 for USB 2, 5000 or more for USB 3.
    pub speed: u32,
}

impl Device {
    /// The usbfs node for this device.
    pub fn node(&self) -> PathBuf {
        PathBuf::from(format!(
            "/dev/bus/usb/{:03}/{:03}",
            self.bus, self.number
        ))
    }
}

/// Lists connected devices with the given vendor ID.
pub fn devices(vendor: u16) -> Vec<Device> {
    let Ok(dir) = fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|entry| {
            // Device entries look like "1-2.3". Skip interfaces
            // ("1-2.3:1.0") and root hubs ("usb1").
            let name = entry.file_name();
            let name = name.to_str()?;
            if name.contains(':') || name.starts_with("usb") {
                return None;
            }
            let path = entry.path();
            let hex =
                |file| u16::from_str_radix(&attribute(&path, file)?, 16).ok();
            let decimal = |file| attribute(&path, file)?.parse::<u32>().ok();
            // `speed` is "1.5" for low-speed devices and an integer
            // otherwise. Truncation is fine: only USB 2 vs. USB 3 matters.
            let speed = attribute(&path, "speed")?.parse::<f32>().ok()?;
            Some(Device {
                vendor: hex("idVendor")?,
                product: hex("idProduct")?,
                version: hex("bcdDevice")?,
                bus: decimal("busnum")?,
                number: decimal("devnum")?,
                speed: speed as u32,
            })
        })
        .filter(|device| device.vendor == vendor)
        .collect()
}

fn attribute(device: &Path, file: &str) -> Option<String> {
    Some(fs::read_to_string(device.join(file)).ok()?.trim().to_string())
}

/// An open usbfs node.
pub struct Handle {
    file: File,
    /// The device descriptor followed by the configuration descriptors, as
    /// read from the node.
    descriptors: Vec<u8>,
}

/// Opens the device's usbfs node.
///
/// Fails with `ENODEV` if the node no longer belongs to the device sysfs
/// described.
pub fn open(device: &Device) -> io::Result<Handle> {
    let file = OpenOptions::new().read(true).write(true).open(device.node())?;
    let mut descriptors = Vec::new();
    (&file).take(4096).read_to_end(&mut descriptors)?;
    // In the device descriptor, idVendor is at offset 8 and idProduct at
    // offset 10, both little-endian.
    let id = |at| {
        Some(u16::from_le_bytes([
            *descriptors.get(at)?,
            *descriptors.get(at + 1)?,
        ]))
    };
    if (id(8), id(10)) != (Some(device.vendor), Some(device.product)) {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    Ok(Handle { file, descriptors })
}

impl Handle {
    /// Sends a control request with no data stage.
    pub fn control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
    ) -> io::Result<()> {
        let mut transfer = ControlTransfer {
            request_type,
            request,
            value,
            index,
            length: 0,
            timeout_ms: 1000,
            data: std::ptr::null_mut(),
        };
        // SAFETY: `CONTROL` is the request number for `ControlTransfer`. With
        // `length` zero the kernel does not dereference `data`.
        unsafe { ioctl(&self.file, CONTROL, &mut transfer) }.map(drop)
    }

    /// Claims an interface and returns a pipe over its bulk endpoints.
    ///
    /// Fails with `EBUSY` if another process holds the interface and with
    /// `ENXIO` if it has no bulk OUT endpoint. Dropping the pipe releases
    /// the interface.
    pub fn claim_bulk(self, interface: u8) -> io::Result<Pipe> {
        let (output, input) = bulk_endpoints(&self.descriptors, interface);
        let output =
            output.ok_or_else(|| io::Error::from_raw_os_error(libc::ENXIO))?;
        let mut number = libc::c_uint::from(interface);
        // SAFETY: `CLAIM_INTERFACE` takes a pointer to one `c_uint`.
        unsafe { ioctl(&self.file, CLAIM_INTERFACE, &mut number) }?;
        Ok(Pipe { file: self.file, output, input, pending: RefCell::new(None) })
    }
}

/// Returns the addresses of the first bulk OUT and bulk IN endpoints of an
/// interface in the first configuration.
///
/// `descriptors` comes from the device and is not trusted: parsing stops at
/// the first malformed descriptor.
fn bulk_endpoints(
    descriptors: &[u8],
    interface: u8,
) -> (Option<u8>, Option<u8>) {
    const DEVICE_DESCRIPTOR_LENGTH: usize = 18;
    const CONFIGURATION: u8 = 2;
    const INTERFACE: u8 = 4;
    const ENDPOINT: u8 = 5;
    const TRANSFER_TYPE_MASK: u8 = 0x03;
    const TRANSFER_TYPE_BULK: u8 = 0x02;
    const DIRECTION_IN: u8 = 0x80;

    let (mut output, mut input) = (None, None);
    let mut in_interface = false;
    let mut first = true;
    // Each descriptor starts with its length and type.
    let mut rest =
        descriptors.get(DEVICE_DESCRIPTOR_LENGTH..).unwrap_or_default();
    while let [length, kind, ..] = *rest {
        let Some((descriptor, after)) =
            rest.split_at_checked(length.into()).filter(|_| length >= 2)
        else {
            break;
        };
        match (kind, descriptor) {
            // A second configuration descriptor ends the first.
            (CONFIGURATION, _) if !first => break,
            // Bytes 2 and 3 are bInterfaceNumber and bAlternateSetting.
            (INTERFACE, [_, _, number, alternate, ..]) => {
                in_interface = (*number, *alternate) == (interface, 0);
            }
            // Bytes 2 and 3 are bEndpointAddress and bmAttributes.
            (ENDPOINT, [_, _, address, attributes, ..])
                if in_interface
                    && attributes & TRANSFER_TYPE_MASK
                        == TRANSFER_TYPE_BULK =>
            {
                let slot = if address & DIRECTION_IN == 0 {
                    &mut output
                } else {
                    &mut input
                };
                slot.get_or_insert(*address);
            }
            _ => {}
        }
        first = false;
        rest = after;
    }
    (output, input)
}

/// A claimed interface with a bulk OUT endpoint and, usually, a bulk IN
/// endpoint.
pub struct Pipe {
    // `file` is declared before `pending` so that it is dropped first.
    // Closing the node cancels any URB the kernel still holds, after which
    // the URB's memory can be freed.
    file: File,
    /// Bulk OUT endpoint address.
    output: u8,
    /// Bulk IN endpoint address, if the interface has one.
    input: Option<u8>,
    /// The read URB submitted to the kernel and not yet reaped.
    pending: RefCell<Option<Box<PendingRead>>>,
}

/// A submitted read URB and the buffer it reads into.
struct PendingRead {
    urb: Urb,
    data: Vec<u8>,
}

// SAFETY: the only pointer in `urb` points into `data`, which is owned by
// the same value and has a stable heap address.
unsafe impl Send for PendingRead {}

impl Pipe {
    /// Writes all of `data` in one transfer. An empty slice sends a
    /// zero-length packet.
    pub fn write(&self, data: &[u8], timeout: Duration) -> io::Result<()> {
        let too_long = |_| io::Error::from_raw_os_error(libc::EINVAL);
        let mut transfer = BulkTransfer {
            endpoint: self.output.into(),
            length: u32::try_from(data.len()).map_err(too_long)?,
            // A timeout of zero means no timeout.
            timeout_ms: u32::try_from(timeout.as_millis())
                .map_err(too_long)?
                .max(1),
            data: data.as_ptr().cast_mut().cast(),
        };
        // SAFETY: `BULK` is the request number for `BulkTransfer`.
        // `self.output` is an OUT endpoint, so the kernel only reads the
        // `data.len()` bytes behind the pointer and never writes to them.
        let sent = unsafe { ioctl(&self.file, BULK, &mut transfer) }?;
        if usize::try_from(sent).ok() == Some(data.len()) {
            Ok(())
        } else {
            Err(io::ErrorKind::WriteZero.into())
        }
    }

    /// Reads one transfer of at most `buffer.len()` bytes and returns its
    /// length, or `ErrorKind::TimedOut` if none arrives in time.
    ///
    /// A read that times out is left pending and completed by a later call.
    /// Cancelling a URB as its packet arrives can drop the packet, which
    /// would desynchronize the caller from the device. Consecutive calls
    /// must therefore pass buffers of the same length until one succeeds.
    pub fn read(
        &self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<usize> {
        let input = self
            .input
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENXIO))?;
        let mut pending = self.pending.borrow_mut();
        if pending.is_none() {
            let length = i32::try_from(buffer.len())
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            let mut read = Box::new(PendingRead {
                urb: Urb::zeroed(),
                data: vec![0; buffer.len()],
            });
            read.urb.kind = URB_TYPE_BULK;
            read.urb.endpoint = input;
            read.urb.buffer = read.data.as_mut_ptr().cast();
            read.urb.buffer_length = length;
            // SAFETY: `SUBMIT_URB` is the request number for `Urb`. The
            // kernel keeps the addresses of the URB and of its buffer until
            // the URB is reaped or the node is closed. Both are heap
            // allocations owned by `self.pending`, which outlives both
            // events (see the field order of `Pipe`).
            unsafe { ioctl(&self.file, SUBMIT_URB, &mut read.urb) }?;
            *pending = Some(read);
        }

        // usbfs reports a completed URB as the node becoming writable.
        let mut poll = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let timeout_ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `poll` points to one valid `pollfd` and the count is one.
        if unsafe { libc::poll(&mut poll, 1, timeout_ms) } <= 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }

        let mut reaped: *mut Urb = std::ptr::null_mut();
        // SAFETY: `REAP_URB` writes one pointer through its argument, and
        // writes the result into the URB and buffer submitted above, which
        // `pending` still owns.
        if let Err(error) = unsafe { ioctl(&self.file, REAP_URB, &mut reaped) }
        {
            // The kernel still holds the URB, so `pending` keeps its memory.
            return Err(match error.kind() {
                io::ErrorKind::WouldBlock => io::ErrorKind::TimedOut.into(),
                _ => error,
            });
        }
        let Some(read) = pending.take() else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        if !std::ptr::eq(reaped, &read.urb) {
            // Not the URB submitted here. Keep the memory: the kernel may
            // still refer to it.
            *pending = Some(read);
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        if read.urb.status != 0 {
            return Err(io::Error::from_raw_os_error(-read.urb.status));
        }
        let received = usize::try_from(read.urb.actual_length)
            .unwrap_or(0)
            .min(read.data.len());
        // The pending read was submitted with a larger buffer than this
        // call provides.
        let Some(target) = buffer.get_mut(..received) else {
            return Err(io::Error::from_raw_os_error(libc::EOVERFLOW));
        };
        target.copy_from_slice(&read.data[..received]);
        Ok(received)
    }
}

/// Issues a usbfs ioctl.
///
/// # Safety
///
/// `request` must be the request number for `T`, and the kernel's use of
/// `argument` (including any pointers inside it) must be valid for that
/// request.
unsafe fn ioctl<T>(
    file: &File,
    request: u32,
    argument: &mut T,
) -> io::Result<libc::c_int> {
    // SAFETY: upheld by the caller.
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            libc::c_ulong::from(request),
            std::ptr::from_mut(argument),
        )
    };
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

/// `struct usbdevfs_ctrltransfer` from `<linux/usbdevice_fs.h>`.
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

/// `struct usbdevfs_urb`, without the trailing isochronous packet array.
#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: libc::c_int,
    flags: libc::c_uint,
    buffer: *mut libc::c_void,
    buffer_length: libc::c_int,
    actual_length: libc::c_int,
    start_frame: libc::c_int,
    packets_or_stream: libc::c_int,
    error_count: libc::c_int,
    signal: libc::c_uint,
    context: *mut libc::c_void,
}

impl Urb {
    fn zeroed() -> Self {
        // SAFETY: every field is an integer or a raw pointer, for which the
        // all-zero bit pattern is valid.
        unsafe { std::mem::zeroed() }
    }
}

const URB_TYPE_BULK: u8 = 3;

// ioctl direction bits (`_IOC_WRITE`, `_IOC_READ`) on x86, ARM and RISC-V.
const WRITE: u32 = 1;
const READ: u32 = 2;

/// Computes `_IOC(direction, 'U', number, sizeof(T))`.
const fn request<T>(direction: u32, number: u32) -> u32 {
    // The size field is 14 bits wide; every `T` used here is far smaller.
    (direction << 30)
        | ((std::mem::size_of::<T>() as u32) << 16)
        | ((b'U' as u32) << 8)
        | number
}

const CONTROL: u32 = request::<ControlTransfer>(READ | WRITE, 0);
const BULK: u32 = request::<BulkTransfer>(READ | WRITE, 2);
const CLAIM_INTERFACE: u32 = request::<libc::c_uint>(READ, 15);
const SUBMIT_URB: u32 = request::<Urb>(READ, 10);
/// `USBDEVFS_REAPURBNDELAY`: returns `EAGAIN` if no URB has completed.
const REAP_URB: u32 = request::<*mut Urb>(WRITE, 13);

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;

    /// Values printed by a C program built against <linux/usbdevice_fs.h>.
    #[test]
    fn request_numbers_match_kernel_headers() {
        assert_eq!(CONTROL, 0xc018_5500);
        assert_eq!(BULK, 0xc018_5502);
        assert_eq!(CLAIM_INTERFACE, 0x8004_550f);
        assert_eq!(SUBMIT_URB, 0x8038_550a);
        assert_eq!(REAP_URB, 0x4008_550d);
        // Offsets printed by the same program.
        assert_eq!(std::mem::size_of::<Urb>(), 56);
        assert_eq!(std::mem::offset_of!(Urb, status), 4);
        assert_eq!(std::mem::offset_of!(Urb, buffer), 16);
        assert_eq!(std::mem::offset_of!(Urb, buffer_length), 24);
        assert_eq!(std::mem::offset_of!(Urb, actual_length), 28);
        assert_eq!(std::mem::offset_of!(Urb, context), 48);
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
