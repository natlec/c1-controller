//! The camera's boot stages: finding which one it is in, and moving it from
//! any of them to running firmware.

use std::time::{Duration, Instant};

use super::xlink::Link;
use super::{Error, GRACE, POLL_PAUSE, trace};
use crate::linux::usb::{self, Device};

/// Intel Movidius.
pub(super) const VENDOR: u16 = 0x03e7;
/// DepthAI firmware loaded by a host. Some units also use this ID for the
/// factory app, distinguished by `FACTORY_VERSION`.
const PRODUCT_FIRMWARE: u16 = 0xf63b;
const PRODUCT_BOOTLOADER: u16 = 0xf63c;
/// Firmware booted from flash, which on the C1 is the factory app.
const PRODUCT_FLASH_BOOTED: u16 = 0xf63d;
const PRODUCT_BOOT_ROM: u16 = 0x2485;
/// Every product ID the camera enumerates with.
#[cfg(test)]
pub(super) const PRODUCTS: [u16; 4] = [
    PRODUCT_FIRMWARE,
    PRODUCT_BOOTLOADER,
    PRODUCT_FLASH_BOOTED,
    PRODUCT_BOOT_ROM,
];
/// `bcdDevice` of the factory app. Host-loaded firmware reports 3.20.
const FACTORY_VERSION: u16 = 0x0200;

/// The name of the camera's video device in every stage that has one.
pub const VIDEO_NAME: &str = "Opal C1";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    /// The app in the camera's flash: a UVC webcam with focus and white
    /// balance locked.
    Factory,
    /// DepthAI firmware loaded into RAM by a host.
    Firmware,
    /// Waits about 12 seconds for a host, then starts the factory app.
    Bootloader,
    /// The Myriad X boot ROM, waiting for a firmware image over USB.
    BootRom,
}

/// Returns the connected camera and its stage.
pub fn find() -> Option<(Stage, Device)> {
    pick(stages(), |_| false)
}

/// Like [`find`], ignoring devices that have been sent a reboot request.
pub(super) fn find_next(reboots: &Reboots) -> Option<(Stage, Device)> {
    let now = Instant::now();
    pick(stages(), |device| reboots.sent(device, now))
}

/// Returns every sysfs entry that looks like the camera.
fn stages() -> Vec<(Stage, Device)> {
    let devices = usb::devices(VENDOR).into_iter();
    devices.filter_map(|device| Some((stage(&device)?, device))).collect()
}

/// Returns whether `device` is still listed in sysfs.
pub(super) fn listed(device: &Device) -> bool {
    stages().iter().any(|(_, listed)| listed == device)
}

/// Chooses the entry that is the camera's current stage.
///
/// There can be more than one entry. The kernel does not always notice a
/// USB 3 device disconnecting, so the entry for the factory app or firmware
/// can remain after the camera has restarted as a USB 2 bootloader or boot
/// ROM. One camera is in one stage, so a bootloader or boot ROM entry takes
/// precedence. Entries for which `left` returns true are devices already
/// told to restart.
fn pick(
    mut entries: Vec<(Stage, Device)>,
    left: impl Fn(&Device) -> bool,
) -> Option<(Stage, Device)> {
    entries.retain(|(_, device)| !left(device));
    let position =
        |wanted| entries.iter().position(|(stage, _)| *stage == wanted);
    let chosen = position(Stage::BootRom)
        .or_else(|| position(Stage::Bootloader))
        .unwrap_or(0);
    (chosen < entries.len()).then(|| entries.swap_remove(chosen))
}

fn stage(device: &Device) -> Option<Stage> {
    match device.product {
        PRODUCT_FIRMWARE if device.version == FACTORY_VERSION => {
            Some(Stage::Factory)
        }
        PRODUCT_FIRMWARE => Some(Stage::Firmware),
        PRODUCT_FLASH_BOOTED => Some(Stage::Factory),
        PRODUCT_BOOTLOADER => Some(Stage::Bootloader),
        PRODUCT_BOOT_ROM => Some(Stage::BootRom),
        _ => None,
    }
}

/// The devices recently sent a reboot request, with the time of each
/// request.
///
/// A device stays listed for a moment after it is told to reboot. A second
/// request in that window can reach it part-way through restarting; in
/// testing the camera then dropped off the bus until it was replugged. The
/// kernel can also keep the entry of a device that has gone. The functions
/// here therefore send a device at most one request, and skip it when
/// looking for the camera's next stage.
///
/// The record only covers requests made through it. Whatever drives the
/// camera should keep one value for as long as it does.
#[derive(Default)]
pub struct Reboots(Vec<(Device, Instant)>);

/// How long a request stays on record. Device numbers are not reused this
/// quickly.
const REBOOT_MEMORY: Duration = Duration::from_secs(30);

impl Reboots {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `device` has restarted by itself. It is then treated
    /// like a device that was sent a request: it is not sent one, and its
    /// entry is skipped if it lingers.
    pub fn gone(&mut self, device: &Device) {
        self.note(device, Instant::now());
    }

    /// Returns whether a request to `device` is on record at `now`.
    fn sent(&self, device: &Device, now: Instant) -> bool {
        self.0.iter().any(|(known, when)| {
            known == device && now.duration_since(*when) < REBOOT_MEMORY
        })
    }

    /// Records a request to `device` at `now`. Returns false if one was
    /// already on record.
    pub(super) fn note(&mut self, device: &Device, now: Instant) -> bool {
        self.0.retain(|(_, when)| now.duration_since(*when) < REBOOT_MEMORY);
        let first = !self.sent(device, now);
        if first {
            self.0.push((device.clone(), now));
        }
        first
    }
}

/// Asks the factory app or the firmware to reboot into the bootloader.
///
/// The device often disconnects before acknowledging, so an error does not
/// mean the request was ignored. Does nothing if `reboots` has a request to
/// `device` on record. A request is recorded once the device's node has
/// been opened, whether or not the transfer then succeeds.
pub fn reboot_to_bootloader(
    reboots: &mut Reboots,
    device: &Device,
) -> Result<(), Error> {
    // Vendor request understood by DepthAI firmware and the factory app.
    const REQUEST_TYPE: u8 = 0x00;
    const REQUEST: u8 = 0xf5;
    const VALUE: u16 = 0x0da1;

    let handle = usb::open(device)?;
    if !reboots.note(device, Instant::now()) {
        return Ok(());
    }
    Ok(handle.control(REQUEST_TYPE, REQUEST, VALUE, 0)?)
}

/// The bootloader command to reboot into the USB boot ROM.
///
/// The same stream accepts commands that write to the camera's flash. This
/// is the only command the application sends on it.
const USB_ROM_BOOT: [u8; 4] = 0u32.to_le_bytes();

/// Tells the bootloader to reboot into the boot ROM, and services the link
/// until the device disconnects.
///
/// Returns `Ok` once the device has gone. The link has to be serviced after
/// the command is acknowledged: the bootloader then asks the host to release
/// the packet, and if that request goes unanswered it restarts as a
/// bootloader instead of entering the boot ROM.
pub fn enter_boot_rom(bootloader: &Device) -> Result<(), Error> {
    let pipe = usb::open(bootloader)?.claim_bulk(0)?;
    let mut link = Link::connect(pipe, Duration::from_secs(3))?;
    // The bootloader accepts the command whether or not its watchdog is
    // fed, so a failure here is ignored.
    let _ = link.open_watchdog(64);
    let commands = link.open_stream("__bootloader", 5 << 20)?;

    let mut result =
        link.write(commands, &USB_ROM_BOOT, Duration::from_secs(2));
    let deadline = Instant::now() + Duration::from_secs(3);
    while result.is_ok() && Instant::now() < deadline {
        result = link.idle(Duration::from_millis(100));
    }
    match result.map_err(Error::from) {
        Err(error) if error.disconnected() => Ok(()),
        Err(error) => Err(error),
        Ok(()) => Err(Error::StillBootloader),
    }
}

/// Uploads a boot image to the boot ROM, which runs it once the transfer
/// ends.
pub fn upload(rom: &Device, image: &[u8]) -> Result<(), Error> {
    const CHUNK: usize = 1 << 20;
    const TIMEOUT: Duration = Duration::from_secs(2);
    // The boot ROM enumerates at high speed, where bulk packets are 512
    // bytes.
    const PACKET: usize = 512;

    let pipe = usb::open(rom)?.claim_bulk(0)?;
    for chunk in image.chunks(CHUNK) {
        pipe.write(chunk, TIMEOUT)?;
    }
    // A transfer whose length is a multiple of the packet size has to be
    // terminated with a zero-length packet.
    if image.len().is_multiple_of(PACKET) {
        pipe.write(&[], TIMEOUT)?;
    }
    Ok(())
}

/// Takes the camera from its current stage to running the firmware in
/// `image`, and returns the firmware's device. Takes about three seconds.
///
/// Transient errors from a stage are retried by going round the loop again.
/// A permission error is fatal once a device has been present for longer
/// than `GRACE`.
pub fn load_firmware(
    reboots: &mut Reboots,
    image: &[u8],
) -> Result<Device, Error> {
    let deadline = Instant::now() + Duration::from_secs(25);
    // The device currently being handled and when it was first seen.
    let mut current: Option<(Device, Instant)> = None;
    loop {
        let found = find_next(reboots);
        if let Some((_, device)) = &found
            && current.as_ref().is_none_or(|(known, _)| known != device)
        {
            current = Some((device.clone(), Instant::now()));
        }
        let within_grace =
            current.as_ref().is_some_and(|(_, since)| since.elapsed() < GRACE);

        // `Ok(true)` once the image has been uploaded.
        let step = match &found {
            Some((Stage::Factory | Stage::Firmware, device)) => {
                match reboot_to_bootloader(reboots, device) {
                    Err(error) if error.permission_denied() => Err(error),
                    // Either the request was sent or the device was already
                    // disconnecting. Do not send it another.
                    result => {
                        trace(|| {
                            format!("reboot request to {device:x?}: {result:?}")
                        });
                        reboots.note(device, Instant::now());
                        Ok(false)
                    }
                }
            }
            Some((Stage::Bootloader, device)) => {
                enter_boot_rom(device).map(|()| false)
            }
            Some((Stage::BootRom, device)) => {
                upload(device, image).map(|()| true)
            }
            None => Ok(false),
        };
        if found.is_some() || step.is_err() {
            let seen = found
                .as_ref()
                .map(|(stage, device)| (stage, device.bus, device.number));
            trace(|| format!("{seen:x?}: {step:?}"));
        }
        match step {
            Ok(true) => break,
            Err(error) if error.permission_denied() && !within_grace => {
                return Err(error);
            }
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(Error::NoBootRom);
        }
        std::thread::sleep(POLL_PAUSE);
    }
    loop {
        match find_next(reboots) {
            Some((Stage::Firmware, device)) => return Ok(device),
            _ if Instant::now() > deadline => return Err(Error::NoFirmware),
            _ => std::thread::sleep(POLL_PAUSE),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(product: u16, version: u16) -> Device {
        Device {
            vendor: VENDOR,
            product,
            version,
            bus: 1,
            number: 1,
            speed: 5000,
        }
    }

    #[test]
    fn stages_by_product_and_version() {
        assert_eq!(stage(&device(0xf63d, 0x0200)), Some(Stage::Factory));
        assert_eq!(stage(&device(0xf63b, 0x0200)), Some(Stage::Factory));
        assert_eq!(stage(&device(0xf63b, 0x0320)), Some(Stage::Firmware));
        assert_eq!(stage(&device(0xf63c, 0x0100)), Some(Stage::Bootloader));
        assert_eq!(stage(&device(0x2485, 0x0001)), Some(Stage::BootRom));
        assert_eq!(stage(&device(0x1234, 0x0200)), None);
    }

    fn entry(stage: Stage, bus: u32, number: u32) -> (Stage, Device) {
        let product = match stage {
            Stage::Factory => 0xf63d,
            Stage::Firmware => 0xf63b,
            Stage::Bootloader => 0xf63c,
            Stage::BootRom => 0x2485,
        };
        let device = Device { bus, number, ..device(product, 0x0320) };
        (stage, device)
    }

    /// The kernel can keep listing a device after the camera has restarted as
    /// another. `pick` has to choose the current one.
    #[test]
    fn a_stale_entry_is_not_mistaken_for_the_camera() {
        let factory = entry(Stage::Factory, 8, 5);
        let bootloader = entry(Stage::Bootloader, 7, 9);
        let rom = entry(Stage::BootRom, 7, 10);
        let firmware = entry(Stage::Firmware, 8, 6);
        let old_firmware = entry(Stage::Firmware, 8, 4);

        let none = |_: &Device| false;
        assert_eq!(pick(vec![], none), None);
        assert_eq!(pick(vec![factory.clone()], none), Some(factory.clone()));
        // A bootloader or boot ROM entry wins over a factory or firmware entry.
        for order in [
            vec![factory.clone(), bootloader.clone()],
            vec![bootloader.clone(), factory.clone()],
        ] {
            assert_eq!(pick(order, none), Some(bootloader.clone()));
        }
        assert_eq!(
            pick(
                vec![old_firmware.clone(), bootloader.clone(), rom.clone()],
                none
            ),
            Some(rom.clone())
        );
        // New firmware next to the stale entry of the device it replaced.
        for order in [
            vec![old_firmware.clone(), firmware.clone()],
            vec![firmware.clone(), old_firmware.clone()],
        ] {
            assert_eq!(
                pick(order, |device| *device == old_firmware.1),
                Some(firmware.clone())
            );
        }
        // The factory app next to the stale entry of the firmware it was handed
        // back from.
        assert_eq!(
            pick(vec![firmware.clone(), factory.clone()], |device| {
                *device == firmware.1
            }),
            Some(factory.clone())
        );
        // Only entries the caller has already dealt with.
        assert_eq!(
            pick(vec![factory.clone()], |device| *device == factory.1),
            None
        );
    }

    /// A device is sent one request and then skipped, until the record expires.
    #[test]
    fn a_device_is_told_to_restart_only_once() {
        let start = Instant::now();
        let later = |seconds| start + Duration::from_secs(seconds);
        let (first, second) =
            (entry(Stage::Firmware, 8, 6).1, entry(Stage::Firmware, 8, 7).1);
        let mut reboots = Reboots::new();
        assert!(!reboots.sent(&first, start));
        assert!(reboots.note(&first, start));
        assert!(reboots.sent(&first, later(1)));
        assert!(
            !reboots.note(&first, later(1)),
            "the same device a second later"
        );
        assert!(!reboots.sent(&second, later(1)));
        assert!(reboots.note(&second, later(1)), "another device");
        // Entries expire, because device numbers are eventually reused.
        assert!(!reboots.sent(&first, later(31)));
        assert!(reboots.note(&first, later(31)));
        assert_eq!(reboots.0.len(), 1);
    }
}
