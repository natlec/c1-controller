//! The Opal C1 on its private USB channel: which boot stage it is in, and
//! the requests that move it between stages.
//!
//! The camera is an Intel Movidius Myriad X. It appears under a different
//! product ID at each stage, and with a new device number each time.

use std::io;
use std::time::Duration;

use super::xlink::Link;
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

/// The bootloader's "restart into the USB boot ROM" command. The same stream
/// also takes commands that rewrite the camera's flash, so this is the only
/// one this program ever sends.
const USB_ROM_BOOT: [u8; 4] = 0u32.to_le_bytes();
const KEEPALIVE: [u8; 4] = [0; 4];

/// Tell the bootloader to hand over to the boot ROM. Keep the returned link
/// open until the camera has left the bus: a bootloader whose host hangs up
/// straight away ignores the command.
pub fn enter_boot_rom(bootloader: &Device) -> io::Result<Link> {
    let pipe = usbfs::open(bootloader)?.claim_bulk(0)?;
    let mut link = Link::connect(pipe, Duration::from_secs(3))?;
    // Feeding the watchdog once is a courtesy; the command works without.
    if let Ok(watchdog) = link.open_stream("__watchdog", 64) {
        let _ = link.write(watchdog, &KEEPALIVE, Duration::from_secs(1));
    }
    let commands = link.open_stream("__bootloader", 5 << 20)?;
    link.write(commands, &USB_ROM_BOOT, Duration::from_secs(2))?;
    Ok(link)
}

/// Send a boot image to the boot ROM, which starts it once the last byte
/// has arrived.
pub fn upload(rom: &Device, image: &[u8]) -> io::Result<()> {
    let pipe = usbfs::open(rom)?.claim_bulk(0)?;
    let patience = Duration::from_secs(2);
    for chunk in image.chunks(1 << 20) {
        pipe.write(chunk, patience)?;
    }
    // A transfer that fills its last packet needs an empty one to end it.
    if image.len().is_multiple_of(512) {
        pipe.write(&[], patience)?;
    }
    Ok(())
}

/// Check that the DepthAI firmware answers on its link.
pub fn connect(firmware: &Device) -> io::Result<Link> {
    let pipe = usbfs::open(firmware)?.claim_bulk(0)?;
    Link::connect(pipe, Duration::from_secs(3))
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

    /// Needs a camera and the firmware file (see `firmware::path`):
    /// `cargo test -- --ignored --nocapture loads_firmware`.
    ///
    /// Takes the camera through every stage, checks that the firmware
    /// answers, and then sends it back to its factory app. Interrupts its
    /// video for about 20 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn loads_firmware_and_returns_to_factory() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let wait_for = |wanted: Stage, seconds: u64| {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            loop {
                match find() {
                    Some((stage, device)) if stage == wanted => return Some(device),
                    _ if Instant::now() > deadline => return None,
                    _ => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        };

        let path = crate::firmware::path().expect("no home directory");
        let firmware = crate::firmware::load(&path).expect("firmware file missing or not the pinned build");
        let image = super::super::depthai::boot_image(&firmware);
        eprintln!("+{:.2} s: firmware verified, image is {} bytes", at(), image.len());

        let (first, camera) = find().expect("no Opal C1 connected");
        assert_eq!(first, Stage::Factory, "start with the camera in its factory state");
        eprintln!("+{:.2} s: reboot request: {:?}", at(), reboot_to_bootloader(&camera));
        let bootloader = wait_for(Stage::Bootloader, 6).expect("no bootloader appeared");
        eprintln!("+{:.2} s: {bootloader:x?}", at());

        // The device takes a moment to register its interfaces. Stop asking
        // once it has left: it may act on the command without answering.
        let mut link = None;
        while link.is_none() && find().is_some_and(|(_, device)| device == bootloader) {
            match enter_boot_rom(&bootloader) {
                Ok(open) => link = Some(open),
                Err(error) => {
                    eprintln!("+{:.2} s: no answer yet: {error:?}", at());
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
        if let Some(link) = &mut link {
            eprintln!("+{:.2} s: command acknowledged", at());
            while let Some((stream, data)) = link.take_received() {
                eprintln!("  bootloader wrote on {:?}: {data:02x?}", link.stream_name(stream));
            }
        }
        let rom = wait_for(Stage::BootRom, 6);
        drop(link);
        let rom = rom.expect("the camera did not enter its boot ROM");
        eprintln!("+{:.2} s: {rom:x?}", at());

        let mut sent = upload(&rom, &image);
        for _ in 0..12 {
            if sent.is_ok() || find().is_none_or(|(_, device)| device != rom) {
                break;
            }
            eprintln!("+{:.2} s: upload: {sent:?}", at());
            std::thread::sleep(Duration::from_millis(250));
            sent = upload(&rom, &image);
        }
        eprintln!("+{:.2} s: upload: {sent:?}", at());

        let running = wait_for(Stage::Firmware, 10).expect("the camera did not start the firmware");
        eprintln!("+{:.2} s: {running:x?}", at());
        let mut link = connect(&running);
        for _ in 0..20 {
            if link.is_ok() {
                break;
            }
            eprintln!("+{:.2} s: firmware link: {:?}", at(), link.as_ref().err());
            std::thread::sleep(Duration::from_millis(250));
            link = connect(&running);
        }
        match &mut link {
            Ok(link) => {
                eprintln!("+{:.2} s: firmware answered the ping", at());
                while let Some((stream, data)) = link.take_received() {
                    let name = link.stream_name(stream).map(str::to_string);
                    eprintln!("  firmware wrote on {name:?}: {}", String::from_utf8_lossy(&data));
                }
            }
            Err(error) => eprintln!("+{:.2} s: firmware never answered: {error:?}", at()),
        }
        let answered = link.is_ok();
        drop(link);

        eprintln!("+{:.2} s: reboot request: {:?}", at(), reboot_to_bootloader(&running));
        match wait_for(Stage::Factory, 45) {
            Some(factory) => eprintln!("+{:.2} s: back in the factory app: {factory:x?}", at()),
            None => panic!("still {:?}; unplug the camera to restore it", find()),
        }
        assert!(answered, "the firmware did not answer on its link");
    }
}
