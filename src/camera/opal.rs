//! The Opal C1 on its private USB channel: which boot stage it is in, and
//! the requests that move it between stages.
//!
//! The camera is an Intel Movidius Myriad X. It appears under a different
//! product ID at each stage, and with a new device number each time.

use std::io;
use std::time::{Duration, Instant};

use super::pipeline;
use super::rpc::{self, Value};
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

/// Tell the bootloader to hand over to the boot ROM, and stay on the link
/// until the camera leaves the bus. `Ok` means it left; the caller should
/// then look for the boot ROM.
///
/// Staying matters: after acknowledging the command the bootloader asks the
/// host to release the packet, and one that gets no reply restarts itself as
/// a bootloader instead.
pub fn enter_boot_rom(bootloader: &Device) -> io::Result<()> {
    let pipe = usbfs::open(bootloader)?.claim_bulk(0)?;
    let mut link = Link::connect(pipe, Duration::from_secs(3))?;
    // Feeding the watchdog is a courtesy; the command works without.
    let _ = link.open_watchdog(64);
    let commands = link.open_stream("__bootloader", 5 << 20)?;

    let mut result = link.write(commands, &USB_ROM_BOOT, Duration::from_secs(2));
    let deadline = Instant::now() + Duration::from_secs(3);
    while result.is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        result = link.keep_alive();
    }
    match result {
        // The link dying under us is the camera leaving.
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ESHUTDOWN | libc::ENODEV | libc::EPROTO)
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
        Ok(()) => Err(io::ErrorKind::TimedOut.into()),
    }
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

/// The camera running a pipeline on the DepthAI firmware.
pub struct Session {
    link: Link,
    rpc: u32,
    control: u32,
}

impl Session {
    /// Connect to freshly loaded firmware and start the webcam pipeline.
    /// Takes about half a second. The camera streams until the session is
    /// dropped or [`Session::keep_alive`] stops being called.
    pub fn start(firmware: &Device, camera: &pipeline::Camera) -> io::Result<Self> {
        let pipe = usbfs::open(firmware)?.claim_bulk(0)?;
        let mut link = Link::connect(pipe, Duration::from_secs(3))?;
        link.open_watchdog(128)?;
        let rpc = link.open_stream("__rpc_main", 5 << 20)?;
        let control = link.open_stream("control", 5 << 20)?;
        let mut session = Self { link, rpc, control };

        session.send(pipeline::schema_request(camera), "setPipelineSchema")?;
        // The reply is `[1, 2, 1, [built, message]]`.
        let built = session.call("buildPipeline", Vec::new())?;
        if built.get(4..6) != Some(&[0x92, 0xc3]) {
            return Err(failure("buildPipeline", built.get(6..).unwrap_or_default()));
        }
        session.call("startPipeline", Vec::new())?;
        Ok(session)
    }

    /// Call a firmware function and return its reply, which is msgpack.
    pub fn call(&mut self, name: &str, arguments: Vec<Value>) -> io::Result<Vec<u8>> {
        self.send(rpc::request(name, arguments), name)
    }

    fn send(&mut self, request: Vec<u8>, name: &str) -> io::Result<Vec<u8>> {
        self.link.write(self.rpc, &request, Duration::from_secs(3))?;
        let reply = self.link.read(self.rpc, Duration::from_secs(15))?;
        if !rpc::succeeded(&reply) {
            return Err(failure(name, reply.get(4..).unwrap_or_default()));
        }
        Ok(reply)
    }

    /// Feed the camera's watchdog. Call this about twice a second.
    pub fn keep_alive(&mut self) -> io::Result<()> {
        self.link.keep_alive()
    }

    /// The oldest line of the firmware's log not yet taken.
    pub fn take_log(&mut self) -> Option<String> {
        self.link.take_log()
    }
}

/// An error carrying whatever text the firmware's reply holds.
fn failure(name: &str, reply: &[u8]) -> io::Error {
    let text: String = reply
        .iter()
        .filter(|byte| byte.is_ascii_graphic() || **byte == b' ')
        .map(|&byte| char::from(byte))
        .collect();
    io::Error::other(format!("the camera refused {name}: {text}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::{control, depthai, uvc};
    use crate::v4l2::{self, Pod};
    use std::os::fd::AsRawFd;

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

    fn wait_for(wanted: Stage, seconds: u64) -> Option<Device> {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            match find() {
                Some((stage, device)) if stage == wanted => return Some(device),
                _ if Instant::now() > deadline => return None,
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    /// Sends a camera that is running the firmware back to its factory app
    /// when a hardware test ends, however it ends.
    struct Restore;

    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some((Stage::Firmware, device)) = find() {
                let _ = reboot_to_bootloader(&device);
            }
        }
    }

    /// Take a camera in its factory state through every stage until it runs
    /// the firmware.
    fn boot_firmware(start: Instant) -> Device {
        let at = || start.elapsed().as_secs_f32();
        let path = crate::firmware::path().expect("no home directory");
        let mut firmware = crate::firmware::load(&path).expect("firmware file missing or not the pinned build");
        let patched = depthai::patch_frame_sizes(&mut firmware);
        let image = depthai::boot_image(&firmware);
        eprintln!("+{:.2} s: firmware verified, {patched} frame sizes patched", at());

        let (first, camera) = find().expect("no Opal C1 connected");
        assert_eq!(first, Stage::Factory, "start with the camera in its factory state");
        eprintln!("+{:.2} s: reboot request: {:?}", at(), reboot_to_bootloader(&camera));
        let bootloader = wait_for(Stage::Bootloader, 6).expect("no bootloader appeared");
        eprintln!("+{:.2} s: {bootloader:x?}", at());

        // Ask again for as long as the same bootloader is still there.
        while find().is_some_and(|(_, device)| device == bootloader) {
            match enter_boot_rom(&bootloader) {
                Ok(()) => break,
                Err(error) => {
                    eprintln!("+{:.2} s: bootloader: {error:?}", at());
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
        eprintln!("+{:.2} s: bootloader left the bus", at());
        let rom = wait_for(Stage::BootRom, 6);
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
        running
    }

    /// Needs a camera and the firmware file (see `firmware::path`):
    /// `cargo test -- --ignored --nocapture streams_video`.
    ///
    /// Loads the firmware, starts the pipeline, reads five seconds of video
    /// and sends the camera back to its factory app. Set `C1_FRAME_DUMP` to
    /// a path to keep one frame's brightness plane (1920 × 1080 bytes).
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn starts_pipeline_and_streams_video() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let running = boot_firmware(start);
        let _restore = Restore;

        let settings = crate::settings::Settings::default();
        let camera = pipeline::Camera::opal(control::initial(&settings));
        let mut session = Session::start(&running, &camera).expect("the pipeline did not start");
        eprintln!("+{:.2} s: pipeline started", at());
        let sensors = session.call("getCameraSensorNames", Vec::new());
        eprintln!(
            "+{:.2} s: sensors: {:?}",
            at(),
            sensors.map(|reply| String::from_utf8_lossy(&reply).into_owned())
        );

        let mut nodes = Vec::new();
        for _ in 0..20 {
            nodes = uvc::discover();
            if !nodes.is_empty() {
                break;
            }
            session
                .keep_alive()
                .expect("link lost while waiting for the video node");
            std::thread::sleep(Duration::from_millis(250));
        }
        eprintln!("+{:.2} s: video nodes: {nodes:?}", at());
        let (_, node) = nodes.first().expect("no video node appeared");

        let file = v4l2::open(node).expect("could not open the video node");
        let fd = file.as_raw_fd();
        let mut pix = v4l2::PixFormat::zeroed();
        (pix.width, pix.height, pix.pixelformat) = (1920, 1080, v4l2::PIX_FMT_NV12);
        let mut format = v4l2::Format::capture(pix);
        v4l2::ioctl(fd, &v4l2::S_FMT, &mut format).expect("format refused");
        let pix = format.pix();
        eprintln!(
            "+{:.2} s: format {} x {}, stride {}",
            at(),
            pix.width,
            pix.height,
            pix.bytesperline
        );
        let mut request = v4l2::RequestBuffers::zeroed();
        (request.count, request.type_, request.memory) = (3, v4l2::BUF_TYPE_VIDEO_CAPTURE, v4l2::MEMORY_MMAP);
        v4l2::ioctl(fd, &v4l2::REQBUFS, &mut request).expect("no buffers");
        let mut buffers = Vec::new();
        for index in 0..request.count {
            let mut buffer = v4l2::Buffer::mmap_capture(index);
            v4l2::ioctl(fd, &v4l2::QUERYBUF, &mut buffer).unwrap();
            buffers.push(v4l2::Mapping::new(&file, buffer.offset(), buffer.length as usize).unwrap());
            v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).unwrap();
        }
        let mut stream = v4l2::BUF_TYPE_VIDEO_CAPTURE as i32;
        v4l2::ioctl(fd, &v4l2::STREAMON, &mut stream).expect("stream did not start");
        eprintln!("+{:.2} s: stream on", at());

        let (mut frames, mut bad, mut first_frame, mut brightness) = (0, 0, None, 0.0);
        let capture = Instant::now();
        let mut fed = Instant::now();
        while capture.elapsed() < Duration::from_secs(5) {
            if fed.elapsed() > Duration::from_millis(400) {
                session.keep_alive().expect("link lost while streaming");
                fed = Instant::now();
                while let Some(line) = session.take_log() {
                    eprintln!("  firmware: {line}");
                }
            }
            if !v4l2::wait_readable(fd, 100).expect("video node failed") {
                continue;
            }
            let mut buffer = v4l2::Buffer::mmap_capture(0);
            if v4l2::ioctl(fd, &v4l2::DQBUF, &mut buffer).is_err() {
                continue;
            }
            if buffer.flags & v4l2::BUF_FLAG_ERROR != 0 {
                bad += 1;
            } else {
                frames += 1;
                first_frame.get_or_insert(at());
                // Keep a frame from after exposure has settled.
                if frames == 90 {
                    let data = buffers[buffer.index as usize].bytes(buffer.bytesused as usize);
                    let rows = data.chunks(pix.bytesperline as usize).take(1080);
                    let luma: Vec<u8> = rows.flat_map(|row| &row[..1920]).copied().collect();
                    brightness = luma.iter().map(|&y| f64::from(y)).sum::<f64>() / luma.len() as f64;
                    if let Some(path) = std::env::var_os("C1_FRAME_DUMP") {
                        std::fs::write(path, &luma).unwrap();
                    }
                }
            }
            v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).unwrap();
        }
        let _ = v4l2::ioctl(fd, &v4l2::STREAMOFF, &mut stream);
        drop(buffers);
        drop(file);
        eprintln!(
            "+{:.2} s: {frames} good frames and {bad} bad in 5 s, first at {first_frame:?}, mean brightness {brightness:.0}",
            at()
        );

        drop(session);
        eprintln!("+{:.2} s: reboot request: {:?}", at(), reboot_to_bootloader(&running));
        match wait_for(Stage::Factory, 45) {
            Some(factory) => eprintln!("+{:.2} s: back in the factory app: {factory:x?}", at()),
            None => panic!("still {:?}; unplug the camera to restore it", find()),
        }
        assert!(frames > 100, "expected about 150 frames, got {frames}");
    }
}
