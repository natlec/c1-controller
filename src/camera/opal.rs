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
        result = link.idle(Duration::from_millis(100));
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

/// Take the camera from whatever stage it is in to running the firmware in
/// `image`, which takes about three seconds. Returns the running device.
pub fn load_firmware(image: &[u8]) -> io::Result<Device> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let pause = || std::thread::sleep(Duration::from_millis(50));
    // The device that was told to reboot. The one that runs the new
    // firmware has a different number.
    let mut left = None;
    loop {
        match find() {
            Some((Stage::Factory | Stage::Firmware, device)) if left.as_ref() != Some(&device) => {
                reboot_to_bootloader(&device)?;
                left = Some(device);
            }
            // A stage that has only just appeared can refuse its first
            // transfers; the loop comes round again.
            Some((Stage::Bootloader, device)) => drop(enter_boot_rom(&device)),
            Some((Stage::BootRom, device)) => match upload(&device, image) {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Err(error),
                Err(_) => {}
            },
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(io::Error::other(
                "the camera did not reach its boot ROM; unplug it and plug it back in",
            ));
        }
        pause();
    }
    loop {
        match find() {
            Some((Stage::Firmware, device)) if left.as_ref() != Some(&device) => return Ok(device),
            _ if Instant::now() > deadline => return Err(io::Error::other("the camera did not start the firmware")),
            _ => pause(),
        }
    }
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
    /// dropped or [`Session::idle`] stops being called.
    pub fn start(firmware: &Device, camera: &pipeline::Camera) -> io::Result<Self> {
        let pipe = usbfs::open(firmware)?.claim_bulk(0)?;
        let mut link = Link::connect(pipe, Duration::from_secs(3))?;
        link.open_watchdog(128)?;
        let rpc = link.open_stream("__rpc_main", 5 << 20)?;
        let control = link.open_stream("control", 5 << 20)?;
        let mut session = Self { link, rpc, control };

        session.request(pipeline::schema_request(camera), "setPipelineSchema")?;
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
        self.request(rpc::request(name, arguments), name)
    }

    fn request(&mut self, request: Vec<u8>, name: &str) -> io::Result<Vec<u8>> {
        self.link.write(self.rpc, &request, Duration::from_secs(3))?;
        let reply = self.link.read(self.rpc, Duration::from_secs(15))?;
        if !rpc::succeeded(&reply) {
            return Err(failure(name, reply.get(4..).unwrap_or_default()));
        }
        Ok(reply)
    }

    /// Send a message built by [`control`](super::control). The camera
    /// acknowledges it either way, but only acts on it while an application
    /// is reading video.
    pub fn control(&mut self, message: &[u8]) -> io::Result<()> {
        self.link.write(self.control, message, Duration::from_secs(2))
    }

    /// Spend `duration` attending to the camera: feeding its watchdog and
    /// answering its requests. A session should spend all its spare time
    /// here.
    pub fn idle(&mut self, duration: Duration) -> io::Result<()> {
        self.link.idle(duration)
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
    use std::sync::mpsc;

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

    /// Take a camera in its factory state to running the firmware.
    fn boot_firmware(start: Instant) -> Device {
        let at = || start.elapsed().as_secs_f32();
        let path = crate::firmware::path().expect("no home directory");
        let mut firmware = crate::firmware::load(&path).expect("firmware file missing or not the pinned build");
        let patched = depthai::patch_frame_sizes(&mut firmware);
        let image = depthai::boot_image(&firmware);
        eprintln!("+{:.2} s: firmware verified, {patched} frame sizes patched", at());
        let (first, _) = find().expect("no Opal C1 connected");
        assert_eq!(first, Stage::Factory, "start with the camera in its factory state");
        let running = load_firmware(&image).expect("the firmware did not load");
        eprintln!("+{:.2} s: {running:x?}", at());
        running
    }

    /// The camera's video node, streaming NV12 at 1080p or the nearest
    /// size it offers.
    struct Video {
        file: std::fs::File,
        buffers: Vec<v4l2::Mapping>,
        width: usize,
        height: usize,
        stride: usize,
    }

    impl Video {
        fn open() -> Self {
            let nodes = uvc::discover();
            let (name, node) = nodes.first().expect("no video node");
            let file = v4l2::open(node).expect("could not open the video node");
            let fd = file.as_raw_fd();
            let mut pix = v4l2::PixFormat::zeroed();
            (pix.width, pix.height, pix.pixelformat) = (1920, 1080, v4l2::PIX_FMT_NV12);
            let mut format = v4l2::Format::capture(pix);
            v4l2::ioctl(fd, &v4l2::S_FMT, &mut format).expect("format refused");
            let pix = format.pix();
            assert_eq!(pix.pixelformat, v4l2::PIX_FMT_NV12);
            eprintln!("  {name} at {}: {} x {}", node.display(), pix.width, pix.height);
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
            Self {
                file,
                buffers,
                width: pix.width as usize,
                height: pix.height as usize,
                stride: pix.bytesperline as usize,
            }
        }

        /// The next good frame, if one arrives within a tenth of a second.
        fn frame(&mut self) -> Option<Picture> {
            let fd = self.file.as_raw_fd();
            if !v4l2::wait_readable(fd, 100).expect("video node failed") {
                return None;
            }
            let mut buffer = v4l2::Buffer::mmap_capture(0);
            v4l2::ioctl(fd, &v4l2::DQBUF, &mut buffer).ok()?;
            let data = self.buffers[buffer.index as usize].bytes(buffer.bytesused as usize);
            let complete = data.len() >= self.stride * self.height * 3 / 2;
            let picture = (buffer.flags & v4l2::BUF_FLAG_ERROR == 0 && complete).then(|| {
                let rows = data.chunks(self.stride).take(self.height * 3 / 2);
                let nv12 = rows.flat_map(|row| &row[..self.width]).copied().collect();
                Picture {
                    nv12,
                    width: self.width,
                    height: self.height,
                }
            });
            v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).unwrap();
            picture
        }
    }

    impl Drop for Video {
        fn drop(&mut self) {
            let mut stream = v4l2::BUF_TYPE_VIDEO_CAPTURE as i32;
            let _ = v4l2::ioctl(self.file.as_raw_fd(), &v4l2::STREAMOFF, &mut stream);
        }
    }

    /// One frame: the brightness plane, then half-height rows of blue and
    /// red colour differences in turn.
    struct Picture {
        nv12: Vec<u8>,
        width: usize,
        height: usize,
    }

    impl Picture {
        fn mean(values: impl Iterator<Item = u8>) -> f64 {
            let (sum, count) = values.fold((0.0, 0.0), |(sum, count), value| (sum + f64::from(value), count + 1.0));
            sum / count
        }

        fn brightness(&self) -> f64 {
            Self::mean(self.nv12[..self.width * self.height].iter().copied())
        }

        /// Mean blue and red colour difference; 128 each is grey.
        fn colour(&self) -> (f64, f64) {
            let chroma = &self.nv12[self.width * self.height..];
            (
                Self::mean(chroma.iter().copied().step_by(2)),
                Self::mean(chroma.iter().copied().skip(1).step_by(2)),
            )
        }

        /// Mean brightness step between neighbouring pixels in the middle of
        /// the frame: higher when the picture is in focus.
        fn detail(&self) -> f64 {
            let rows = self
                .nv12
                .chunks(self.width)
                .take(self.height * 3 / 4)
                .skip(self.height / 4);
            let middle = rows.flat_map(|row| row[self.width / 4..self.width * 3 / 4].windows(2));
            Self::mean(middle.map(|pair| pair[0].abs_diff(pair[1])))
        }

        fn describe(&self, label: &str) -> String {
            if let Some(directory) = std::env::var_os("C1_FRAME_DUMP") {
                let name = format!("{label}-{}x{}.nv12", self.width, self.height);
                std::fs::write(std::path::Path::new(&directory).join(name), &self.nv12).unwrap();
            }
            let (blue, red) = self.colour();
            format!(
                "brightness {:.1}, blue {blue:.1}, red {red:.1}, detail {:.2}",
                self.brightness(),
                self.detail()
            )
        }
    }

    /// A session on its own thread, where it can attend to the camera
    /// without pause, as the application will run it.
    struct Worker {
        messages: mpsc::Sender<Vec<u8>>,
        log: mpsc::Receiver<String>,
        thread: std::thread::JoinHandle<io::Result<()>>,
    }

    impl Worker {
        fn start(mut session: Session) -> Self {
            let (messages, inbox) = mpsc::channel::<Vec<u8>>();
            let (outbox, log) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                loop {
                    session.idle(Duration::from_millis(50))?;
                    while let Some(line) = session.take_log() {
                        let _ = outbox.send(line);
                    }
                    match inbox.try_recv() {
                        Ok(message) => session.control(&message)?,
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    }
                }
            });
            Self { messages, log, thread }
        }

        fn stop(self) {
            drop(self.messages);
            self.thread.join().unwrap().expect("the session failed");
        }
    }

    /// Read video for a while and return the last frame, with the lens
    /// positions the firmware logged meanwhile.
    fn watch(video: &mut Video, worker: Option<&Worker>, seconds: f32) -> (Picture, Vec<u32>) {
        let start = Instant::now();
        let (mut last, mut frames, mut lens) = (None, 0, Vec::new());
        while start.elapsed().as_secs_f32() < seconds {
            for line in worker.iter().flat_map(|worker| worker.log.try_iter()) {
                if std::env::var_os("C1_FIRMWARE_LOG").is_some() {
                    let text: String = line.chars().take(700).collect();
                    eprintln!("    [{:.2}] {text}", start.elapsed().as_secs_f32());
                }
                let positions = line.split("vcm:").skip(1);
                lens.extend(positions.filter_map(|rest| rest.split_whitespace().next()?.parse::<u32>().ok()));
            }
            assert!(
                !worker.is_some_and(|worker| worker.thread.is_finished()),
                "the session ended"
            );
            if let Some(picture) = video.frame() {
                last = Some(picture);
                frames += 1;
            }
        }
        assert!(frames as f32 > seconds * 20.0, "only {frames} frames in {seconds} s");
        (last.unwrap(), lens)
    }

    /// Needs a camera and the firmware file (see `firmware::path`):
    /// `cargo test -- --ignored --nocapture controls`.
    ///
    /// Loads the firmware, starts the pipeline, and checks that focus and
    /// white balance commands change the picture, then sends the camera back
    /// to its factory app. Takes about 45 seconds. Point the camera at
    /// something with detail and colour. Set `C1_FRAME_DUMP` to a directory
    /// to keep a frame from each step, and `C1_FIRMWARE_LOG` to see what the
    /// firmware prints.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn controls_change_the_picture() {
        use crate::settings::Settings;
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();

        // The factory app's picture of the same scene, for comparison.
        let mut video = Video::open();
        let (factory, _) = watch(&mut video, None, 3.0);
        eprintln!("+{:.2} s: factory app: {}", at(), factory.describe("0-factory"));
        drop(video);

        let running = boot_firmware(start);
        let _restore = Restore;
        let automatic = Settings::default();
        let camera = pipeline::Camera::opal(control::initial(&automatic));
        let session = Session::start(&running, &camera).expect("the pipeline did not start");
        let worker = Worker::start(session);
        eprintln!("+{:.2} s: pipeline started", at());
        for _ in 0..20 {
            if !uvc::discover().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let mut video = Video::open();
        let mut step = |label: &str, message: Option<Vec<u8>>, seconds: f32| {
            if let Some(message) = message {
                worker.messages.send(message).expect("the session ended");
            }
            let (picture, lens) = watch(&mut video, Some(&worker), seconds);
            eprintln!("+{:.2} s: {label}: {}; lens {lens:?}", at(), picture.describe(label));
            (picture, lens)
        };

        step("1-automatic", None, 8.0);

        let manual_focus = |lens_position| Settings {
            auto_focus: false,
            lens_position,
            ..automatic
        };
        let (far, far_lens) = step("2-focus-0", Some(control::focus(&manual_focus(0))), 2.0);
        let (near, near_lens) = step("3-focus-255", Some(control::focus(&manual_focus(255))), 2.0);
        step("4-focus-130", Some(control::focus(&manual_focus(130))), 2.0);
        let (_, auto_lens) = step("5-focus-auto", Some(control::focus(&automatic)), 6.0);

        let manual_white = |white_balance| Settings {
            auto_white_balance: false,
            white_balance,
            ..automatic
        };
        let (warm, _) = step("6-white-2500", Some(control::white_balance(&manual_white(2500))), 2.0);
        let (cool, _) = step("7-white-9000", Some(control::white_balance(&manual_white(9000))), 2.0);
        step("8-white-auto", Some(control::white_balance(&automatic)), 3.0);

        drop(video);
        worker.stop();
        eprintln!("+{:.2} s: reboot request: {:?}", at(), reboot_to_bootloader(&running));
        match wait_for(Stage::Factory, 45) {
            Some(factory) => eprintln!("+{:.2} s: back in the factory app: {factory:x?}", at()),
            None => panic!("still {:?}; unplug the camera to restore it", find()),
        }

        assert_eq!(far_lens.last(), Some(&0), "the lens did not go to 0");
        assert_eq!(near_lens.last(), Some(&255), "the lens did not go to 255");
        assert!(!auto_lens.is_empty(), "autofocus did not move the lens again");
        let ratio = far.detail() / near.detail();
        assert!(!(0.9..1.1).contains(&ratio), "focus at both ends looks the same");
        let ((warm_blue, warm_red), (cool_blue, cool_red)) = (warm.colour(), cool.colour());
        let shift = (warm_blue - cool_blue).abs() + (warm_red - cool_red).abs();
        assert!(shift > 6.0, "white balance barely changed the colour: {shift:.1}");
    }
}
