//! The Opal C1 on its private USB channel: which boot stage it is in, and
//! the requests that move it between stages.
//!
//! The camera is an Intel Movidius Myriad X. It appears under a different
//! product ID at each stage, and with a new device number each time.

use std::io;

use crate::usbfs::{self, Device};

const VENDOR: u16 = 0x03e7;

/// bcdDevice of Opal's own app. The DepthAI firmware reports 3.20.
const FACTORY_VERSION: u16 = 0x0200;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    /// Opal's app from the camera's flash: a plain webcam that ignores focus
    /// and white balance.
    Factory,
    /// DepthAI firmware loaded into RAM by a host.
    Firmware,
    /// Waiting a few seconds for a host before starting the factory app.
    Bootloader,
    /// The chip's USB boot ROM, waiting for firmware.
    BootRom,
}

/// The connected camera and its stage. With two cameras, or while the kernel
/// still lists a stage the camera has left, this is whichever comes first.
pub fn find() -> Option<(Stage, Device)> {
    usbfs::devices(VENDOR)
        .into_iter()
        .find_map(|device| Some((stage(&device)?, device)))
}

fn stage(device: &Device) -> Option<Stage> {
    match device.product {
        // Some units run the factory app under the firmware's ID.
        0xf63b if device.version == FACTORY_VERSION => Some(Stage::Factory),
        0xf63b => Some(Stage::Firmware),
        0xf63d => Some(Stage::Factory),
        0xf63c => Some(Stage::Bootloader),
        0x2485 => Some(Stage::BootRom),
        _ => None,
    }
}

/// Ask the factory app or the firmware to restart into the bootloader. The
/// camera often leaves the bus before it acknowledges, so an error here does
/// not mean the request was ignored.
pub fn reboot_to_bootloader(device: &Device) -> io::Result<()> {
    usbfs::open(device)?.control(0x00, 0xf5, 0x0da1, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn device(product: u16, version: u16) -> Device {
        Device {
            vendor: VENDOR,
            product,
            version,
            bus: 1,
            number: 1,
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

    /// Needs a camera, and interrupts its video for about 20 seconds:
    /// `cargo test -- --ignored --nocapture reboots`.
    ///
    /// Sends only the reboot request. A bootloader nobody talks to starts
    /// the factory app again, so the camera ends up where it began.
    #[test]
    #[ignore = "reboots a connected Opal C1"]
    fn factory_app_reboots_to_bootloader_and_back() {
        let (first, camera) = find().expect("no Opal C1 connected");
        eprintln!("+0.00 s: {first:?} {camera:x?}");
        assert_eq!(first, Stage::Factory, "start with the camera in its factory state");

        let start = Instant::now();
        let request = reboot_to_bootloader(&camera);
        eprintln!("+{:.2} s: reboot request: {request:?}", start.elapsed().as_secs_f32());

        let mut last = Some((first, camera.clone()));
        let mut bootloader = false;
        let mut returned = false;
        while start.elapsed() < Duration::from_secs(40) && !returned {
            std::thread::sleep(Duration::from_millis(50));
            let now = find();
            if now == last {
                continue;
            }
            let elapsed = start.elapsed().as_secs_f32();
            match &now {
                Some((stage, device)) => {
                    let access = usbfs::open(device).map(|_| "opens read-write");
                    eprintln!("+{elapsed:.2} s: {stage:?} {device:x?} {access:?}");
                    bootloader |= *stage == Stage::Bootloader;
                    returned = bootloader && *stage == Stage::Factory && *device != camera;
                }
                None => eprintln!("+{elapsed:.2} s: off the bus"),
            }
            last = now;
        }
        assert!(bootloader, "the camera never showed up as a bootloader");
        assert!(returned, "the camera did not return to its factory app");
    }
}
