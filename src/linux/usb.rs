//! USB access for the camera's vendor interface, through libusb.
//!
//! Devices are enumerated from sysfs, not by libusb. libusb learns of new
//! devices from udev, which is missing in a Flatpak sandbox, so its own
//! list never shows a device that appeared after start-up. The camera
//! appears as a new device at every boot stage. [`open`] therefore takes a
//! sysfs [`Device`], finds it in a fresh libusb scan by bus and address,
//! and re-checks its vendor and product ID, since addresses are reused.

use std::fs;
use std::path::Path;
use std::time::Duration;

use rusb::UsbContext;

/// Why a USB operation failed. `Timeout` means a transfer did not complete
/// in time; `NoDevice` and often `Io` mean the device has disconnected.
pub use rusb::Error;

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

/// Returns whether the user lacks permission to open `device` for writing,
/// which every transfer needs.
///
/// A device that has gone, or any other failure, is not a denial.
pub fn denied(device: &Device) -> bool {
    let node = format!("/dev/bus/usb/{:03}/{:03}", device.bus, device.number);
    let opened = fs::OpenOptions::new().read(true).write(true).open(node);
    opened.is_err_and(|error| {
        error.kind() == std::io::ErrorKind::PermissionDenied
    })
}

/// An open device.
pub struct Handle {
    handle: rusb::DeviceHandle<rusb::Context>,
}

/// Opens a device listed by [`devices`].
///
/// Fails with `NoDevice` if no device with that bus, address and ID is
/// connected any more.
pub fn open(device: &Device) -> Result<Handle, Error> {
    // A new context, because an existing one would not list a device that
    // has appeared since it was created (see the module documentation).
    let context = rusb::Context::new()?;
    let found = context.devices()?.iter().find(|candidate| {
        let ids = candidate.device_descriptor().map(|descriptor| {
            (descriptor.vendor_id(), descriptor.product_id())
        });
        u32::from(candidate.bus_number()) == device.bus
            && u32::from(candidate.address()) == device.number
            && ids == Ok((device.vendor, device.product))
    });
    let handle = found.ok_or(Error::NoDevice)?.open()?;
    Ok(Handle { handle })
}

impl Handle {
    /// Sends a control request with no data stage.
    pub fn control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
    ) -> Result<(), Error> {
        const TIMEOUT: Duration = Duration::from_secs(1);
        self.handle
            .write_control(request_type, request, value, index, &[], TIMEOUT)
            .map(drop)
    }

    /// Claims an interface and returns a pipe over its bulk endpoints.
    ///
    /// Fails with `Busy` if another process holds the interface and with
    /// `NotFound` if it has no bulk OUT endpoint. Dropping the pipe
    /// releases the interface.
    pub fn claim_bulk(self, interface: u8) -> Result<Pipe, Error> {
        let (output, input) = self.bulk_endpoints(interface)?;
        let output = output.ok_or(Error::NotFound)?;
        self.handle.claim_interface(interface)?;
        Ok(Pipe { handle: self.handle, output, input })
    }

    /// Returns the addresses of the first bulk OUT and bulk IN endpoints of
    /// an interface in the active configuration.
    fn bulk_endpoints(
        &self,
        interface: u8,
    ) -> Result<(Option<u8>, Option<u8>), Error> {
        let configuration = self.handle.device().active_config_descriptor()?;
        let endpoints = configuration
            .interfaces()
            .filter(|candidate| candidate.number() == interface)
            .flat_map(|interface| interface.descriptors())
            .filter(|setting| setting.setting_number() == 0)
            .flat_map(|setting| setting.endpoint_descriptors())
            .filter(|endpoint| {
                endpoint.transfer_type() == rusb::TransferType::Bulk
            });
        let (mut output, mut input) = (None, None);
        for endpoint in endpoints {
            let slot = match endpoint.direction() {
                rusb::Direction::Out => &mut output,
                rusb::Direction::In => &mut input,
            };
            slot.get_or_insert(endpoint.address());
        }
        Ok((output, input))
    }
}

/// A claimed interface with a bulk OUT endpoint and, usually, a bulk IN
/// endpoint.
pub struct Pipe {
    handle: rusb::DeviceHandle<rusb::Context>,
    /// Bulk OUT endpoint address.
    output: u8,
    /// Bulk IN endpoint address, if the interface has one.
    input: Option<u8>,
}

/// Returns `timeout` raised to at least a millisecond. libusb counts in
/// milliseconds and takes zero to mean no timeout.
fn bounded(timeout: Duration) -> Duration {
    timeout.max(Duration::from_millis(1))
}

impl Pipe {
    /// Writes all of `data` in one transfer. An empty slice sends a
    /// zero-length packet.
    pub fn write(&self, data: &[u8], timeout: Duration) -> Result<(), Error> {
        let sent =
            self.handle.write_bulk(self.output, data, bounded(timeout))?;
        // A transfer cut short by the timeout cannot be resumed: the device
        // has already seen it end.
        if sent == data.len() { Ok(()) } else { Err(Error::Timeout) }
    }

    /// Reads one transfer of at most `buffer.len()` bytes and returns its
    /// length, or `Timeout` if none arrives in time.
    ///
    /// Data that arrives as the timeout expires is returned, not dropped.
    pub fn read(
        &self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, Error> {
        let input = self.input.ok_or(Error::NotFound)?;
        self.handle.read_bulk(input, buffer, bounded(timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_is_never_zero() {
        assert_eq!(bounded(Duration::ZERO), Duration::from_millis(1));
        assert_eq!(
            bounded(Duration::from_micros(300)),
            Duration::from_millis(1)
        );
        assert_eq!(bounded(Duration::from_secs(2)), Duration::from_secs(2));
    }
}
