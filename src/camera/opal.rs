//! The Opal C1 on its private USB channel: which boot stage it is in, and
//! the requests that move it between stages.
//!
//! The camera is an Intel Movidius Myriad X. It appears under a different
//! product ID at each stage, and with a new device number each time.

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use super::rpc::{self, Value};
use super::xlink::Link;
use super::{control, pipeline, uvc};
use crate::settings::Settings;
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

/// What the firmware prints when an application starts reading video.
const STREAM_STARTED: &str = "UvcDevice_Start";
/// How long after that the settings are sent again. Twice, because the
/// sensor takes a moment to start and ignores commands until it has.
const RESEND_AFTER: [Duration; 2] = [Duration::from_millis(800), Duration::from_millis(2500)];
/// How long the factory app must stay on the bus before it counts as back.
const SETTLED: Duration = Duration::from_secs(3);
/// Lines of the firmware's log kept before the oldest is dropped.
const MAX_LOG: usize = 64;

/// The camera running a pipeline on the DepthAI firmware.
pub struct Session {
    link: Link,
    rpc: u32,
    control: u32,
    /// What the camera has been asked for.
    settings: Settings,
    resend: Resend,
    log: VecDeque<String>,
}

impl Session {
    /// Connect to freshly loaded firmware and start the webcam pipeline
    /// with these settings. The firmware image must have been patched to
    /// advertise the same output size (see `depthai::patch_frame_sizes`). Takes about a third of a second. The camera
    /// streams until the session is dropped or [`Session::idle`] stops
    /// being called.
    pub fn start(firmware: &Device, settings: &Settings) -> io::Result<Self> {
        let pipe = usbfs::open(firmware)?.claim_bulk(0)?;
        let mut link = Link::connect(pipe, Duration::from_secs(3))?;
        link.open_watchdog(128)?;
        let rpc = link.open_stream("__rpc_main", 5 << 20)?;
        let control = link.open_stream("control", 5 << 20)?;
        let mut session = Self {
            link,
            rpc,
            control,
            settings: *settings,
            resend: Resend::default(),
            log: VecDeque::new(),
        };

        let camera = pipeline::Camera::opal(control::initial(settings), settings.size());
        session.request(pipeline::schema_request(&camera), "setPipelineSchema")?;
        // The reply is `[1, 2, 1, [built, message]]`.
        let built = session.call("buildPipeline", Vec::new())?;
        if built.get(4..6) != Some(&[0x92, 0xc3]) {
            return Err(failure("buildPipeline", built.get(6..).unwrap_or_default()));
        }
        session.call("startPipeline", Vec::new())?;
        Ok(session)
    }

    /// Call a firmware function and return its reply, which is msgpack.
    fn call(&mut self, name: &str, arguments: Vec<Value>) -> io::Result<Vec<u8>> {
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

    /// Change focus and white balance to these settings.
    ///
    /// The camera only acts on a command while an application is reading
    /// video, and drops it otherwise. The session remembers the settings and
    /// sends them again whenever video starts.
    pub fn set(&mut self, settings: &Settings) -> io::Result<()> {
        let old = std::mem::replace(&mut self.settings, *settings);
        if (old.auto_focus, old.lens_position) != (settings.auto_focus, settings.lens_position) {
            self.send(&control::focus(settings))?;
        }
        if (old.auto_white_balance, old.white_balance) != (settings.auto_white_balance, settings.white_balance) {
            self.send(&control::white_balance(settings))?;
        }
        Ok(())
    }

    fn send(&mut self, message: &[u8]) -> io::Result<()> {
        self.link.write(self.control, message, Duration::from_secs(2))
    }

    /// Spend `duration` attending to the camera: feeding its watchdog,
    /// answering its requests, and sending the settings again when video
    /// has started. A session should spend all its spare time here.
    pub fn idle(&mut self, duration: Duration) -> io::Result<()> {
        self.link.idle(duration)?;
        let now = Instant::now();
        while let Some(line) = self.link.take_log() {
            if line.contains(STREAM_STARTED) {
                self.resend.video_started(now);
            }
            if self.log.len() == MAX_LOG {
                self.log.pop_front();
            }
            self.log.push_back(line);
        }
        while self.resend.due(now) {
            self.send(&control::all(&self.settings))?;
        }
        Ok(())
    }

    /// The oldest line of the firmware's log not yet taken.
    pub fn take_log(&mut self) -> Option<String> {
        self.log.pop_front()
    }
}

/// When to send the settings again after video has started.
#[derive(Default)]
struct Resend([Option<Instant>; 2]);

impl Resend {
    fn video_started(&mut self, now: Instant) {
        self.0 = RESEND_AFTER.map(|delay| Some(now + delay));
    }

    /// Whether a send is due, taking it off the list.
    fn due(&mut self, now: Instant) -> bool {
        let due = self.0.iter_mut().find(|time| time.is_some_and(|time| now >= time));
        due.map(|time| *time = None).is_some()
    }
}

/// Why a camera could not be seen back to its factory app.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NotRestored {
    /// It is in its boot ROM, which only a replug or new firmware ends.
    BootRom,
    /// The factory app keeps starting and stopping.
    Restarting,
    /// It did not appear in time.
    Missing,
}

/// The name the camera's video node goes by in every stage that has one.
pub const VIDEO_NAME: &str = "Opal C1";

/// Restart a camera that is running the firmware. Left alone it ends up in
/// its factory app about 13 seconds later.
///
/// The restart is made while video is streaming, starting a stream for the
/// purpose if nobody else has one. On the camera this was developed with
/// (the IMX582 revision), firmware restarted after video has streamed and
/// stopped leaves the factory app unable to stay up: it starts, lasts a
/// second and a half, and restarts, until the camera is unplugged or handed
/// back properly. Restarting it mid-stream, or before any video has
/// streamed, does not. `session` is attended to meanwhile, if there still
/// is one.
pub fn hand_back(firmware: &Device, mut session: Option<&mut Session>) {
    let mut attend = |duration| match &mut session {
        Some(session) => session.idle(duration).is_ok(),
        None => {
            std::thread::sleep(duration);
            true
        }
    };
    let node = uvc::discover().into_iter().find(|(name, _)| name.contains(VIDEO_NAME));
    // Failing to start one is fine when it is because another application
    // is streaming already.
    let stream = node.and_then(|(_, path)| uvc::Stream::start(&path).ok());
    if let Some(stream) = &stream {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !stream.has_frame() && Instant::now() < deadline && attend(Duration::from_millis(50)) {}
        // A little longer, so the sensor is well under way.
        attend(Duration::from_millis(500));
    }
    let _ = reboot_to_bootloader(firmware);
    // Hold the stream until the camera has gone.
    let deadline = Instant::now() + Duration::from_secs(2);
    while find().is_some_and(|(_, device)| device == *firmware) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Hand back a camera that is running the firmware with no session
/// attending to it, if there is one.
pub fn leave_firmware() {
    if let Some((Stage::Firmware, device)) = find() {
        hand_back(&device, None);
    }
}

/// See the camera back to its factory app and staying there, handing it
/// back first if it is running the firmware. From the firmware this takes
/// about 17 seconds, most of them the bootloader waiting for a host.
pub fn restore_factory() -> Result<Device, NotRestored> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut asked = None;
    let mut seen: Option<(Device, Instant)> = None;
    let mut appearances = 0;
    loop {
        match find() {
            Some((Stage::Factory, device)) => match &seen {
                Some((same, since)) if *same == device => {
                    if since.elapsed() >= SETTLED {
                        return Ok(device);
                    }
                }
                // A new device number each time means it restarted.
                _ if appearances == 3 => return Err(NotRestored::Restarting),
                _ => {
                    appearances += 1;
                    seen = Some((device, Instant::now()));
                }
            },
            Some((Stage::BootRom, _)) => return Err(NotRestored::BootRom),
            Some((Stage::Firmware, device)) if asked.as_ref() != Some(&device) => {
                hand_back(&device, None);
                asked = Some(device);
            }
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(NotRestored::Missing);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Mend a camera whose factory app keeps restarting (see [`hand_back`]):
/// load the firmware in `image` once more and hand it back properly.
pub fn repair(image: &[u8]) -> Result<Device, NotRestored> {
    let handed_back = load_firmware(image).and_then(|device| {
        let mut session = Session::start(&device, &Settings::default())?;
        hand_back(&device, Some(&mut session));
        Ok(())
    });
    match handed_back {
        Ok(()) => restore_factory(),
        Err(_) => Err(NotRestored::Restarting),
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
    use crate::camera::{depthai, uvc};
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
            leave_firmware();
        }
    }

    /// The end of every hardware test: the camera must be back in its
    /// factory app and stay there, not merely show up.
    fn finish(start: Instant) {
        let restored = restore_factory();
        eprintln!("+{:.2} s: factory app: {restored:x?}", start.elapsed().as_secs_f32());
        restored.expect("the camera did not settle in its factory mode; unplug it and plug it back in");
    }

    /// Take a camera that is settled in its factory mode to running the
    /// firmware.
    fn boot_firmware(start: Instant) -> Device {
        let at = || start.elapsed().as_secs_f32();
        let path = crate::firmware::path().expect("no home directory");
        let mut firmware = crate::firmware::load(&path).expect("firmware file missing or not the pinned build");
        let patched = depthai::patch_frame_sizes(&mut firmware, (1920, 1080));
        let image = depthai::boot_image(&firmware);
        eprintln!("+{:.2} s: firmware verified, {patched} frame sizes patched", at());
        restore_factory().expect("the camera is not settled in its factory mode");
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
            Self::open_at(1920, 1080)
        }

        fn open_at(width: u32, height: u32) -> Self {
            let nodes = uvc::discover();
            let (name, node) = nodes.first().expect("no video node");
            let file = v4l2::open(node).expect("could not open the video node");
            let fd = file.as_raw_fd();
            let mut pix = v4l2::PixFormat::zeroed();
            (pix.width, pix.height, pix.pixelformat) = (width, height, v4l2::PIX_FMT_NV12);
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

        /// Take the next frame without looking at it. `Some(true)` for a
        /// good one, `Some(false)` for one the driver marked bad.
        fn count_frame(&mut self) -> Option<bool> {
            let fd = self.file.as_raw_fd();
            if !v4l2::wait_readable(fd, 100).expect("video node failed") {
                return None;
            }
            let mut buffer = v4l2::Buffer::mmap_capture(0);
            v4l2::ioctl(fd, &v4l2::DQBUF, &mut buffer).ok()?;
            let full = buffer.bytesused as usize >= self.stride * self.height * 3 / 2;
            let good = buffer.flags & v4l2::BUF_FLAG_ERROR == 0 && full;
            v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).unwrap();
            Some(good)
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
    /// without pause, as the application runs it.
    struct Worker {
        settings: mpsc::Sender<Settings>,
        log: mpsc::Receiver<String>,
        thread: std::thread::JoinHandle<io::Result<()>>,
    }

    impl Worker {
        fn start(mut session: Session) -> Self {
            let (settings, inbox) = mpsc::channel();
            let (outbox, log) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                loop {
                    session.idle(Duration::from_millis(50))?;
                    while let Some(line) = session.take_log() {
                        let _ = outbox.send(line);
                    }
                    match inbox.try_recv() {
                        Ok(settings) => session.set(&settings)?,
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    }
                }
            });
            Self { settings, log, thread }
        }

        /// Collect the firmware's log for a while.
        fn listen(&self, seconds: f32) -> String {
            let until = Instant::now() + Duration::from_secs_f32(seconds);
            let mut text = String::new();
            loop {
                assert!(!self.thread.is_finished(), "the session ended");
                text.extend(self.log.try_iter().flat_map(|line| [line, "\n".into()]));
                if Instant::now() >= until {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if std::env::var_os("C1_FIRMWARE_LOG").is_some() && !text.is_empty() {
                eprintln!(
                    "{}",
                    text.replace("\x1b[0m", "")
                        .replace("\x1b[91m", "")
                        .replace("\x1b[32m", "")
                );
            }
            text
        }

        fn stop(self) {
            drop(self.settings);
            self.thread.join().unwrap().expect("the session failed");
        }
    }

    /// The lens positions in a stretch of the firmware's log.
    fn lens_positions(log: &str) -> Vec<u32> {
        let positions = log.split("vcm:").skip(1);
        positions
            .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
            .collect()
    }

    /// Read video for a while and return the last frame, with what the
    /// firmware logged meanwhile.
    fn watch(video: &mut Video, worker: Option<&Worker>, seconds: f32) -> (Picture, String) {
        let start = Instant::now();
        let (mut last, mut frames, mut log) = (None, 0, String::new());
        while start.elapsed().as_secs_f32() < seconds {
            if let Some(worker) = worker {
                log += &worker.listen(0.0);
            }
            if let Some(picture) = video.frame() {
                last = Some(picture);
                frames += 1;
            }
        }
        assert!(frames as f32 > seconds * 20.0, "only {frames} frames in {seconds} s");
        (last.unwrap(), log)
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
        let session = Session::start(&running, &automatic).expect("the pipeline did not start");
        let worker = Worker::start(session);
        eprintln!("+{:.2} s: pipeline started", at());
        for _ in 0..20 {
            if !uvc::discover().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let mut video = Video::open();
        let mut step = |label: &str, settings: Settings, seconds: f32| {
            worker.settings.send(settings).expect("the session ended");
            let (picture, log) = watch(&mut video, Some(&worker), seconds);
            let lens = lens_positions(&log);
            eprintln!("+{:.2} s: {label}: {}; lens {lens:?}", at(), picture.describe(label));
            (picture, lens)
        };

        step("1-automatic", automatic, 8.0);

        let manual_focus = |lens_position| Settings {
            auto_focus: false,
            lens_position,
            ..automatic
        };
        let (far, far_lens) = step("2-focus-0", manual_focus(0), 2.0);
        let (near, near_lens) = step("3-focus-255", manual_focus(255), 2.0);
        step("4-focus-130", manual_focus(130), 2.0);
        let (_, auto_lens) = step("5-focus-auto", automatic, 6.0);

        let manual_white = |white_balance| Settings {
            auto_white_balance: false,
            white_balance,
            ..automatic
        };
        let (warm, _) = step("6-white-2500", manual_white(2500), 2.0);
        let (cool, _) = step("7-white-9000", manual_white(9000), 2.0);
        step("8-white-auto", automatic, 3.0);

        drop(video);
        worker.stop();
        finish(start);

        assert_eq!(far_lens.last(), Some(&0), "the lens did not go to 0");
        assert_eq!(near_lens.last(), Some(&255), "the lens did not go to 255");
        assert!(!auto_lens.is_empty(), "autofocus did not move the lens again");
        let ratio = far.detail() / near.detail();
        assert!(!(0.9..1.1).contains(&ratio), "focus at both ends looks the same");
        let ((warm_blue, warm_red), (cool_blue, cool_red)) = (warm.colour(), cool.colour());
        let shift = (warm_blue - cool_blue).abs() + (warm_red - cool_red).abs();
        assert!(shift > 6.0, "white balance barely changed the colour: {shift:.1}");
    }

    /// Needs a camera and the firmware file (see `firmware::path`):
    /// `cargo test -- --ignored --nocapture idle_settings`.
    ///
    /// Changes settings while nothing reads video, which the firmware
    /// ignores, and checks that they take effect once video starts. Takes
    /// about 35 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn idle_settings_apply_when_video_starts() {
        const FOCUS_OFF: &str = "Af mode set succeeded camera_id = 0, mode = 0";
        const WHITE: &str = "temp_K = 9000";
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let running = boot_firmware(start);
        let _restore = Restore;
        let worker = Worker::start(Session::start(&running, &Settings::default()).expect("the pipeline did not start"));
        worker.listen(2.0);

        let manual = Settings {
            auto_focus: false,
            lens_position: 200,
            auto_white_balance: false,
            white_balance: 9000,
            ..Settings::default()
        };
        worker.settings.send(manual).unwrap();
        let idle = worker.listen(3.0);
        let ignored = idle.contains("Skipping command 26 for Non active camera");
        eprintln!(
            "+{:.2} s: set while idle; ignored: {ignored}, applied: {}",
            at(),
            idle.contains(FOCUS_OFF)
        );
        assert!(!idle.contains(FOCUS_OFF) && !idle.contains(WHITE));

        for round in ["first", "second"] {
            let mut video = Video::open();
            let (_, log) = watch(&mut video, Some(&worker), 5.0);
            let (announced, focus, white) = (
                log.contains(STREAM_STARTED),
                log.matches(FOCUS_OFF).count(),
                log.matches(WHITE).count(),
            );
            eprintln!(
                "+{:.2} s: {round} stream: announced {announced}, focus applied {focus}x, white balance {white}x, lens {:?}",
                at(),
                lens_positions(&log)
            );
            assert!(
                announced && focus > 0 && white > 0,
                "the settings were not applied when video started"
            );
            drop(video);
            worker.listen(2.0);
        }

        worker.stop();
        finish(start);
    }

    #[test]
    fn settings_are_sent_again_twice_after_video_starts() {
        let start = Instant::now();
        let after = |milliseconds| start + Duration::from_millis(milliseconds);
        let mut resend = Resend::default();
        assert!(!resend.due(after(10_000)), "nothing is due before video has started");

        resend.video_started(start);
        assert!(!resend.due(after(799)));
        assert!(resend.due(after(800)));
        assert!(!resend.due(after(2499)), "the first is not sent twice");
        assert!(resend.due(after(2500)));
        assert!(!resend.due(after(60_000)));

        // Starting again before the second is due starts the count afresh.
        resend.video_started(start);
        assert!(resend.due(after(1000)));
        resend.video_started(after(1000));
        assert!(!resend.due(after(1700)));
        assert!(resend.due(after(1800)));
        // A session that was kept busy catches up with both.
        assert!(resend.due(after(60_000)));
        assert!(!resend.due(after(60_000)));
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture every_stage`.
    ///
    /// Starts loading firmware with the camera already in its bootloader,
    /// in its boot ROM, and running firmware that an app left behind. Takes
    /// about 75 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn firmware_loads_from_every_stage() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let path = crate::firmware::path().expect("no home directory");
        let mut firmware = crate::firmware::load(&path).expect("firmware file missing or not the pinned build");
        depthai::patch_frame_sizes(&mut firmware, (1920, 1080));
        let image = depthai::boot_image(&firmware);
        let factory = restore_factory().expect("the camera is not settled in its factory mode");
        let _restore = Restore;
        let check = |from: &str| {
            let began = Instant::now();
            let running = load_firmware(&image).expect("the firmware did not load");
            let mut session = Session::start(&running, &Settings::default()).expect("the pipeline did not start");
            session.idle(Duration::from_secs(2)).expect("the session did not last");
            eprintln!(
                "+{:.2} s: from {from}: running after {:.2} s",
                at(),
                began.elapsed().as_secs_f32()
            );
            running
        };

        reboot_to_bootloader(&factory).unwrap();
        wait_for(Stage::Bootloader, 6).expect("no bootloader");
        let running = check("the bootloader");

        // The session above was dropped without a word, as when an app is
        // killed, and the firmware is still running.
        assert_eq!(find(), Some((Stage::Firmware, running)));
        let running = check("firmware left running");

        reboot_to_bootloader(&running).unwrap();
        let bootloader = wait_for(Stage::Bootloader, 6).expect("no bootloader");
        while find().is_some_and(|(_, device)| device == bootloader) {
            let _ = enter_boot_rom(&bootloader);
        }
        wait_for(Stage::BootRom, 6).expect("no boot ROM");
        check("the boot ROM");
        finish(start);
    }

    /// Put the camera into the state `hand_back` exists to avoid: stream
    /// video, stop it, and restart the firmware the plain way. Returns the
    /// boot image, and what became of the factory app.
    fn break_factory_app(start: Instant) -> (Vec<u8>, Result<Device, NotRestored>) {
        let path = crate::firmware::path().expect("no home directory");
        let mut firmware = crate::firmware::load(&path).expect("firmware file missing or not the pinned build");
        depthai::patch_frame_sizes(&mut firmware, (1920, 1080));
        let image = depthai::boot_image(&firmware);
        restore_factory().expect("the camera is not settled in its factory mode");

        let running = load_firmware(&image).expect("the firmware did not load");
        let worker = Worker::start(Session::start(&running, &Settings::default()).expect("the pipeline did not start"));
        let mut video = Video::open();
        watch(&mut video, Some(&worker), 3.0);
        drop(video);
        worker.listen(2.0);
        reboot_to_bootloader(&running).unwrap();
        let _ = worker.thread.join();
        let broken = restore_factory();
        eprintln!(
            "+{:.2} s: after a plain restart with video stopped: {broken:x?}",
            start.elapsed().as_secs_f32()
        );
        (image, broken)
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture until_repaired`.
    ///
    /// Records the fault, then mends it: after a plain restart with video
    /// stopped the factory app is expected not to stay up, and `repair`
    /// must bring it back. If this test fails at the end, unplug the
    /// camera. Takes about two minutes.
    #[test]
    #[ignore = "deliberately puts a connected Opal C1 into a restart loop"]
    fn firmware_restarted_after_video_stops_breaks_the_factory_app_until_repaired() {
        let start = Instant::now();
        let (image, broken) = break_factory_app(start);
        let repaired = repair(&image);
        eprintln!("+{:.2} s: after repair: {repaired:x?}", start.elapsed().as_secs_f32());
        repaired.expect("the camera was not mended; unplug it and plug it back in");
        assert_eq!(
            broken,
            Err(NotRestored::Restarting),
            "this camera does not have the fault"
        );
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture starting_the_app_mends`.
    ///
    /// The same fault, met by the app starting up instead of by `repair`:
    /// it must unlock a camera whose factory app keeps restarting, and
    /// leave the factory app working when it closes. This is what puts
    /// right a camera left behind by an app that was killed. If this test
    /// fails at the end, unplug the camera. Takes about two minutes.
    #[test]
    #[ignore = "deliberately puts a connected Opal C1 into a restart loop"]
    fn starting_the_app_mends_a_factory_app_that_keeps_restarting() {
        use crate::camera::Camera;
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let (_, broken) = break_factory_app(start);

        let mut camera = crate::camera::c1::C1Camera::open().unwrap();
        camera.unlock_at_once();
        assert!(
            camera.take_prompt().is_none(),
            "this test needs the firmware file in place"
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while camera.status().is_some() || camera.video_device().is_none() {
            assert!(
                Instant::now() < deadline,
                "the app did not get the camera unlocked: {:?}",
                camera.status()
            );
            assert_eq!(camera.take_error(), None);
            camera.poll();
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("+{:.2} s: the app started up and unlocked it", at());
        std::thread::sleep(Duration::from_secs(2));
        drop(camera);
        finish(start);
        assert_eq!(
            broken,
            Err(NotRestored::Restarting),
            "this camera does not have the fault"
        );
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture every_output_size`.
    ///
    /// Loads the firmware once for each output size and checks that video
    /// arrives at that size and at the full 30 frames a second. Takes about
    /// 90 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn every_output_size_streams_at_full_rate() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let path = crate::firmware::path().unwrap();
        let firmware = crate::firmware::load(&path).unwrap();
        restore_factory().expect("not settled");
        let _restore = Restore;
        for (width, height) in [(3840u16, 2160u16), (2560, 1440), (1920, 1080), (1280, 720)] {
            let mut patched = firmware.clone();
            let entries = depthai::patch_frame_sizes(&mut patched, (width, height));
            let running = load_firmware(&depthai::boot_image(&patched)).expect("load");
            let speed = std::fs::read_to_string(format!("/sys/bus/usb/devices/{}-1/speed", running.bus));
            let settings = Settings {
                resolution: height,
                ..Settings::default()
            };
            let session = Session::start(&running, &settings);
            let session = match session {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("+{:.2} s: {width} x {height}: pipeline refused: {error}", at());
                    continue;
                }
            };
            let worker = Worker::start(session);
            for _ in 0..20 {
                if !uvc::discover().is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            let mut video = Video::open_at(width.into(), height.into());
            // Let it settle, then count for ten seconds.
            let warm = Instant::now();
            while warm.elapsed() < Duration::from_secs(3) {
                video.count_frame();
            }
            let (mut good, mut bad, mut longest, mut last) = (0, 0, Duration::ZERO, Instant::now());
            let counting = Instant::now();
            while counting.elapsed() < Duration::from_secs(10) {
                match video.count_frame() {
                    Some(true) => {
                        good += 1;
                        longest = longest.max(last.elapsed());
                        last = Instant::now();
                    }
                    Some(false) => bad += 1,
                    None => {}
                }
            }
            let picture = video.frame();
            let log = worker.listen(0.0);
            assert!(
                !log.contains("Fatal"),
                "{width} x {height}: the firmware reported a fatal error"
            );
            eprintln!(
                "+{:.2} s: asked {width} x {height}, got {} x {} ({entries} entries patched, USB speed {}): {:.1} fps, {bad} bad frames, longest gap {} ms, picture {}",
                at(),
                video.width,
                video.height,
                speed.unwrap_or_default().trim(),
                good as f32 / 10.0,
                longest.as_millis(),
                picture.map(|p| p.describe("size")).unwrap_or("none".into()),
            );
            assert_eq!((video.width, video.height), (width.into(), height.into()));
            assert!(
                good >= 295 && bad == 0,
                "{width} x {height}: {good} good and {bad} bad frames in 10 s"
            );
            assert!(
                longest < Duration::from_millis(100),
                "{width} x {height}: a gap of {longest:?}"
            );
            drop(video);
            worker.stop();
            // As the app does between sizes: never restart the firmware
            // plainly once video has streamed and stopped.
            hand_back(&running, None);
        }
        finish(start);
    }
}
