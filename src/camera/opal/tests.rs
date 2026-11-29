//! Tests for the `opal` module.
//!
//! Tests marked `#[ignore]` need a connected Opal C1 and the firmware file
//! at `firmware::path()`. They load firmware into the camera and leave it
//! running its factory app. They share the one camera, so run them one at a
//! time by name:
//!
//! ```text
//! cargo test -- --ignored --nocapture <filter>
//! ```
//!
//! `C1_FIRMWARE_LOG=1` prints the firmware's log. `C1_FRAME_DUMP=<dir>`
//! saves the frames the picture tests measure.

use super::*;
use crate::camera::{depthai, uvc};
use crate::v4l2::{self, Pod};
use std::os::fd::AsRawFd;
use std::sync::mpsc;

fn device(product: u16, version: u16) -> Device {
    Device { vendor: VENDOR, product, version, bus: 1, number: 1, speed: 5000 }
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

/// Sends the reboot request to the factory app and checks that the camera
/// passes through its bootloader and returns to the factory app unaided.
/// Filter: `reboots`. About 20 s.
#[test]
#[ignore = "reboots a connected Opal C1"]
fn factory_app_reboots_to_bootloader_and_back() {
    let (first, camera) = find().expect("no Opal C1 connected");
    eprintln!("+0.00 s: {first:?} {camera:x?}");
    assert_eq!(
        first,
        Stage::Factory,
        "start with the camera in its factory state"
    );

    let start = Instant::now();
    let request = reboot_to_bootloader(&camera);
    eprintln!(
        "+{:.2} s: reboot request: {request:?}",
        start.elapsed().as_secs_f32()
    );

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
                returned =
                    bootloader && *stage == Stage::Factory && *device != camera;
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

/// Loads the firmware file and builds a boot image for `size`.
fn boot_image(size: (u16, u16)) -> Vec<u8> {
    let path = crate::firmware::path().expect("no home directory");
    let mut firmware = crate::firmware::load(&path)
        .expect("firmware file missing or not the pinned build");
    depthai::patch_frame_sizes(&mut firmware, size);
    depthai::boot_image(&firmware)
}

/// Hands the camera back when dropped if it is running the firmware, so a test
/// that panics does not leave it there.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        leave_firmware();
    }
}

/// Ends a hardware test: the camera has to return to its factory app and stay
/// on the bus. Checking only that it appears would miss the restart loop
/// described at `hand_back`.
fn finish(start: Instant) {
    let restored = restore_factory();
    eprintln!(
        "+{:.2} s: factory app: {restored:x?}",
        start.elapsed().as_secs_f32()
    );
    restored.expect("the camera did not settle in its factory mode; unplug it and plug it back in");
}

/// Loads the firmware at 1080p into a camera that is settled in its factory
/// app.
fn boot_firmware(start: Instant) -> Device {
    let at = || start.elapsed().as_secs_f32();
    let path = crate::firmware::path().expect("no home directory");
    let mut firmware = crate::firmware::load(&path)
        .expect("firmware file missing or not the pinned build");
    let patched = depthai::patch_frame_sizes(&mut firmware, (1920, 1080));
    let image = depthai::boot_image(&firmware);
    eprintln!(
        "+{:.2} s: firmware verified, {patched} frame sizes patched",
        at()
    );
    restore_factory().expect("the camera is not settled in its factory mode");
    let running = load_firmware(&image).expect("the firmware did not load");
    eprintln!("+{:.2} s: {running:x?}", at());
    running
}

/// A capture stream on the camera's video device.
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
        (pix.width, pix.height, pix.pixelformat) =
            (width, height, v4l2::PIX_FMT_NV12);
        let mut format = v4l2::Format::capture(pix);
        v4l2::ioctl(fd, &v4l2::S_FMT, &mut format).expect("format refused");
        let pix = format.pix();
        assert_eq!(pix.pixelformat, v4l2::PIX_FMT_NV12);
        eprintln!(
            "  {name} at {}: {} x {}",
            node.display(),
            pix.width,
            pix.height
        );
        let mut request = v4l2::RequestBuffers::zeroed();
        (request.count, request.type_, request.memory) =
            (3, v4l2::BUF_TYPE_VIDEO_CAPTURE, v4l2::MEMORY_MMAP);
        v4l2::ioctl(fd, &v4l2::REQBUFS, &mut request).expect("no buffers");
        let mut buffers = Vec::new();
        for index in 0..request.count {
            let mut buffer = v4l2::Buffer::mmap_capture(index);
            v4l2::ioctl(fd, &v4l2::QUERYBUF, &mut buffer).unwrap();
            buffers.push(
                v4l2::Mapping::new(
                    &file,
                    buffer.offset(),
                    buffer.length as usize,
                )
                .unwrap(),
            );
            v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).unwrap();
        }
        let mut stream = v4l2::BUF_TYPE_VIDEO_CAPTURE as i32;
        v4l2::ioctl(fd, &v4l2::STREAMON, &mut stream)
            .expect("stream did not start");
        Self {
            file,
            buffers,
            width: pix.width as usize,
            height: pix.height as usize,
            stride: pix.bytesperline as usize,
        }
    }

    /// Dequeues the next frame without copying it. Returns `Some(false)` if the
    /// driver flagged it as corrupt, and `None` if none arrived within 100 ms.
    fn count_frame(&mut self) -> Option<bool> {
        let fd = self.file.as_raw_fd();
        if !v4l2::wait_readable(fd, 100).expect("video node failed") {
            return None;
        }
        let mut buffer = v4l2::Buffer::mmap_capture(0);
        v4l2::ioctl(fd, &v4l2::DQBUF, &mut buffer).ok()?;
        let full =
            buffer.bytesused as usize >= self.stride * self.height * 3 / 2;
        let good = buffer.flags & v4l2::BUF_FLAG_ERROR == 0 && full;
        v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).unwrap();
        Some(good)
    }

    /// Returns the next good frame, or `None` if none arrives within 100 ms.
    fn frame(&mut self) -> Option<Picture> {
        let fd = self.file.as_raw_fd();
        if !v4l2::wait_readable(fd, 100).expect("video node failed") {
            return None;
        }
        let mut buffer = v4l2::Buffer::mmap_capture(0);
        v4l2::ioctl(fd, &v4l2::DQBUF, &mut buffer).ok()?;
        let data = self.buffers[buffer.index as usize]
            .bytes(buffer.bytesused as usize);
        let complete = data.len() >= self.stride * self.height * 3 / 2;
        let picture = (buffer.flags & v4l2::BUF_FLAG_ERROR == 0 && complete)
            .then(|| {
                let rows = data.chunks(self.stride).take(self.height * 3 / 2);
                let nv12 =
                    rows.flat_map(|row| &row[..self.width]).copied().collect();
                Picture { nv12, width: self.width, height: self.height }
            });
        v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).unwrap();
        picture
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        let mut stream = v4l2::BUF_TYPE_VIDEO_CAPTURE as i32;
        let _ =
            v4l2::ioctl(self.file.as_raw_fd(), &v4l2::STREAMOFF, &mut stream);
    }
}

/// One NV12 frame with row padding removed.
struct Picture {
    nv12: Vec<u8>,
    width: usize,
    height: usize,
}

impl Picture {
    fn mean(values: impl Iterator<Item = u8>) -> f64 {
        let (sum, count) = values.fold((0.0, 0.0), |(sum, count), value| {
            (sum + f64::from(value), count + 1.0)
        });
        sum / count
    }

    fn brightness(&self) -> f64 {
        Self::mean(self.nv12[..self.width * self.height].iter().copied())
    }

    /// Returns the mean Cb and Cr. Both are 128 for grey.
    fn colour(&self) -> (f64, f64) {
        let chroma = &self.nv12[self.width * self.height..];
        (
            Self::mean(chroma.iter().copied().step_by(2)),
            Self::mean(chroma.iter().copied().skip(1).step_by(2)),
        )
    }

    /// Returns the mean absolute difference between horizontally adjacent luma
    /// samples in the centre of the frame. Higher means sharper.
    fn detail(&self) -> f64 {
        let rows = self
            .nv12
            .chunks(self.width)
            .take(self.height * 3 / 4)
            .skip(self.height / 4);
        let middle = rows
            .flat_map(|row| row[self.width / 4..self.width * 3 / 4].windows(2));
        Self::mean(middle.map(|pair| pair[0].abs_diff(pair[1])))
    }

    fn describe(&self, label: &str) -> String {
        if let Some(directory) = std::env::var_os("C1_FRAME_DUMP") {
            let name = format!("{label}-{}x{}.nv12", self.width, self.height);
            std::fs::write(
                std::path::Path::new(&directory).join(name),
                &self.nv12,
            )
            .unwrap();
        }
        let (blue, red) = self.colour();
        format!(
            "brightness {:.1}, blue {blue:.1}, red {red:.1}, detail {:.2}",
            self.brightness(),
            self.detail()
        )
    }
}

/// Runs a [`Session`] on its own thread, as the application does, so it is
/// serviced continuously while the test does other work.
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

    /// Collects the firmware's log for `seconds`.
    fn listen(&self, seconds: f32) -> String {
        let until = Instant::now() + Duration::from_secs_f32(seconds);
        let mut text = String::new();
        loop {
            assert!(!self.thread.is_finished(), "the session ended");
            text.extend(
                self.log.try_iter().flat_map(|line| [line, "\n".into()]),
            );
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

/// Extracts the lens positions the firmware logged (`vcm: N`).
fn lens_positions(log: &str) -> Vec<u32> {
    let positions = log.split("vcm:").skip(1);
    positions
        .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
        .collect()
}

/// Reads video for `seconds` and returns the last frame and the firmware's log
/// from that period.
fn watch(
    video: &mut Video,
    worker: Option<&Worker>,
    seconds: f32,
) -> (Picture, String) {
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
    assert!(
        frames as f32 > seconds * 20.0,
        "only {frames} frames in {seconds} s"
    );
    (last.unwrap(), log)
}

/// Checks that focus and white balance commands change the picture: lens
/// positions via the firmware's log, white balance via the mean chroma. Point
/// the camera at something with detail and colour. Filter: `controls_change`.
/// About 55 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn controls_change_the_picture() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();

    // Capture the factory app's picture of the same scene for comparison.
    let mut video = Video::open();
    let (factory, _) = watch(&mut video, None, 3.0);
    eprintln!("+{:.2} s: factory app: {}", at(), factory.describe("0-factory"));
    drop(video);

    let running = boot_firmware(start);
    let _restore = Restore;
    let automatic = Settings::default();
    let session = Session::start(&running, &automatic)
        .expect("the pipeline did not start");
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
        eprintln!(
            "+{:.2} s: {label}: {}; lens {lens:?}",
            at(),
            picture.describe(label)
        );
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
    let (middle, _) = step("4-focus-130", manual_focus(130), 2.0);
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
    // Both ends of the lens's travel are out of focus for a scene at normal
    // distances, so compare the middle position against them.
    let ends = far.detail().max(near.detail());
    assert!(
        middle.detail() > 1.2 * ends,
        "the picture is no sharper at 130 ({:.2}) than at 0 or 255 ({ends:.2})",
        middle.detail()
    );
    let ((warm_blue, warm_red), (cool_blue, cool_red)) =
        (warm.colour(), cool.colour());
    let shift = (warm_blue - cool_blue).abs() + (warm_red - cool_red).abs();
    assert!(shift > 6.0, "white balance barely changed the colour: {shift:.1}");
}

/// Changes settings while no video is streaming, when the firmware drops them,
/// and checks that they are applied once a stream starts. Filter:
/// `idle_settings`. About 45 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn idle_settings_apply_when_video_starts() {
    const FOCUS_OFF: &str = "Af mode set succeeded camera_id = 0, mode = 0";
    const WHITE: &str = "temp_K = 9000";
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let running = boot_firmware(start);
    let _restore = Restore;
    let worker = Worker::start(
        Session::start(&running, &Settings::default())
            .expect("the pipeline did not start"),
    );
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
    assert!(
        !resend.due(after(10_000)),
        "nothing is due before video has started"
    );

    resend.video_started(start);
    assert!(!resend.due(after(799)));
    assert!(resend.due(after(800)));
    assert!(!resend.due(after(2499)), "the first is not sent twice");
    assert!(resend.due(after(2500)));
    assert!(!resend.due(after(60_000)));

    // A second start before the later re-send is due replaces both.
    resend.video_started(start);
    assert!(resend.due(after(1000)));
    resend.video_started(after(1000));
    assert!(!resend.due(after(1700)));
    assert!(resend.due(after(1800)));
    // If both are overdue, both are sent.
    assert!(resend.due(after(60_000)));
    assert!(!resend.due(after(60_000)));
}

/// Calls `load_firmware` with the camera already in its bootloader, in its boot
/// ROM, and running firmware with no session. Filter: `every_stage`. About 40
/// s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn firmware_loads_from_every_stage() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let image = boot_image((1920, 1080));
    let factory = restore_factory()
        .expect("the camera is not settled in its factory mode");
    let _restore = Restore;
    let check = |from: &str| {
        let began = Instant::now();
        let running = load_firmware(&image).expect("the firmware did not load");
        let mut session = Session::start(&running, &Settings::default())
            .expect("the pipeline did not start");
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

    // The session above was dropped without a hand-back, as when the
    // application is killed. The firmware is still running.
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

/// Puts the camera into the restart loop described at `hand_back`: streams
/// video, stops it, waits, then reboots the firmware without a stream running.
/// Returns the boot image and the result of waiting for the factory app.
fn break_factory_app(start: Instant) -> (Vec<u8>, Result<Device, NotRestored>) {
    let image = boot_image((1920, 1080));
    restore_factory().expect("the camera is not settled in its factory mode");

    let running = load_firmware(&image).expect("the firmware did not load");
    let worker = Worker::start(
        Session::start(&running, &Settings::default())
            .expect("the pipeline did not start"),
    );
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

/// Causes the restart loop and checks that `repair` fixes it. If the last step
/// fails, power-cycle the camera. Filter: `until_repaired`. About 90 s.
#[test]
#[ignore = "deliberately puts a connected Opal C1 into a restart loop"]
fn firmware_restarted_after_video_stops_breaks_the_factory_app_until_repaired()
{
    let start = Instant::now();
    let (image, broken) = break_factory_app(start);
    let repaired = repair(&image);
    eprintln!(
        "+{:.2} s: after repair: {repaired:x?}",
        start.elapsed().as_secs_f32()
    );
    repaired.expect("the camera was not mended; unplug it and plug it back in");
    assert_eq!(
        broken,
        Err(NotRestored::Restarting),
        "this camera does not have the fault"
    );
}

/// Causes the restart loop, then opens the camera as the application does at
/// start-up. It has to unlock, and the factory app has to work after it is
/// closed. This is the recovery path for a camera left in the loop by a killed
/// application. If the last step fails, power-cycle the camera. Filter:
/// `starting_the_app_mends`. About 95 s.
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

/// Loads the firmware once per output size and checks that video arrives at
/// that size, at 30 fps, with no corrupt frames. Filter: `every_output_size`.
/// About 90 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn every_output_size_streams_at_full_rate() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let path = crate::firmware::path().unwrap();
    let firmware = crate::firmware::load(&path).unwrap();
    restore_factory().expect("not settled");
    let _restore = Restore;
    for (width, height) in
        [(3840u16, 2160u16), (2560, 1440), (1920, 1080), (1280, 720)]
    {
        let mut patched = firmware.clone();
        let entries = depthai::patch_frame_sizes(&mut patched, (width, height));
        let running =
            load_firmware(&depthai::boot_image(&patched)).expect("load");
        let speed = std::fs::read_to_string(format!(
            "/sys/bus/usb/devices/{}-1/speed",
            running.bus
        ));
        let settings = Settings { resolution: height, ..Settings::default() };
        let session = Session::start(&running, &settings);
        let session = match session {
            Ok(session) => session,
            Err(error) => {
                eprintln!(
                    "+{:.2} s: {width} x {height}: pipeline refused: {error}",
                    at()
                );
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
        // Discard three seconds of frames, then count for ten.
        let warm = Instant::now();
        while warm.elapsed() < Duration::from_secs(3) {
            video.count_frame();
        }
        let (mut good, mut bad, mut longest, mut last) =
            (0, 0, Duration::ZERO, Instant::now());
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
        // Hand back with a stream running, as the application does between
        // sizes.
        hand_back(&running, None);
    }
    finish(start);
}

fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

#[test]
fn passing_errors_are_told_from_lasting_ones() {
    for code in [
        libc::ESHUTDOWN,
        libc::ENODEV,
        libc::EPROTO,
        libc::EACCES,
        libc::ENOENT,
        libc::ETIMEDOUT,
        libc::EBUSY,
    ] {
        assert!(transient(&error(code)), "{code} is worth another try");
    }
    for code in [libc::EINVAL, libc::ENOMEM, libc::ECONNREFUSED, libc::ERANGE] {
        assert!(!transient(&error(code)), "{code} is not");
    }
    assert!(!transient(&io::Error::other("the camera refused buildPipeline")));
    assert!(!transient(&io::ErrorKind::InvalidData.into()));
}

#[test]
fn a_refusal_or_three_is_ridden_out() {
    let mut attempts = 0;
    let outcome = retrying(
        Duration::from_secs(5),
        || true,
        || {
            attempts += 1;
            if attempts <= 3 {
                Err(error(libc::ESHUTDOWN))
            } else {
                Ok(attempts)
            }
        },
    );
    assert_eq!(outcome.unwrap(), 4);
}

#[test]
fn a_lasting_failure_is_not_tried_again() {
    let mut attempts = 0;
    let outcome: io::Result<()> = retrying(
        Duration::from_secs(5),
        || true,
        || {
            attempts += 1;
            Err(error(libc::EINVAL))
        },
    );
    assert_eq!(
        (outcome.unwrap_err().raw_os_error(), attempts),
        (Some(libc::EINVAL), 1)
    );
}

#[test]
fn trying_stops_when_time_is_up_or_the_device_has_gone() {
    let began = Instant::now();
    let mut attempts = 0;
    let outcome: io::Result<()> = retrying(
        Duration::from_millis(350),
        || true,
        || {
            attempts += 1;
            Err(error(libc::ESHUTDOWN))
        },
    );
    // The underlying error is returned, not a generic timeout.
    assert_eq!(outcome.unwrap_err().raw_os_error(), Some(libc::ESHUTDOWN));
    assert!((3..=5).contains(&attempts), "{attempts} attempts");
    assert!(began.elapsed() < Duration::from_secs(1));

    let mut attempts = 0;
    let mut present = 2;
    let gone = || {
        present -= 1;
        present > 0
    };
    let outcome: io::Result<()> =
        retrying(Duration::from_secs(5), gone, || {
            attempts += 1;
            Err(error(libc::ENODEV))
        });
    assert_eq!(
        (outcome.unwrap_err().raw_os_error(), attempts),
        (Some(libc::ENODEV), 2)
    );
}

#[test]
fn the_step_is_named_and_the_cause_kept() {
    let named = context("connecting to the firmware", error(libc::ESHUTDOWN));
    let text = named.to_string();
    assert!(
        text.starts_with("connecting to the firmware: ")
            && text.contains("os error 108"),
        "{text}"
    );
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

    assert_eq!(pick(vec![], &[]), None);
    assert_eq!(pick(vec![factory.clone()], &[]), Some(factory.clone()));
    // A bootloader or boot ROM entry wins over a factory or firmware entry.
    for order in [
        vec![factory.clone(), bootloader.clone()],
        vec![bootloader.clone(), factory.clone()],
    ] {
        assert_eq!(pick(order, &[]), Some(bootloader.clone()));
    }
    assert_eq!(
        pick(vec![old_firmware.clone(), bootloader.clone(), rom.clone()], &[]),
        Some(rom.clone())
    );
    // New firmware next to the stale entry of the device it replaced.
    for order in [
        vec![old_firmware.clone(), firmware.clone()],
        vec![firmware.clone(), old_firmware.clone()],
    ] {
        assert_eq!(
            pick(order, std::slice::from_ref(&old_firmware.1)),
            Some(firmware.clone())
        );
    }
    // The factory app next to the stale entry of the firmware it was handed
    // back from.
    assert_eq!(
        pick(
            vec![firmware.clone(), factory.clone()],
            std::slice::from_ref(&firmware.1)
        ),
        Some(factory.clone())
    );
    // Only entries the caller has already dealt with.
    assert_eq!(
        pick(vec![factory.clone()], std::slice::from_ref(&factory.1)),
        None
    );
}

/// Loads the firmware and streams video for six seconds, `C1_SOAK_ROUNDS` times
/// (default 20, about 11 s each), to catch failures that happen once in many
/// runs. A stalled start is counted and retried. Any session that fails
/// afterwards is reported with the end of the firmware's log, and fails the
/// test. Filter: `soak`.
#[test]
#[ignore = "loads firmware into a connected Opal C1 many times"]
fn soak_streaming_never_loses_the_camera() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let rounds: usize = std::env::var("C1_SOAK_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20);
    let image = boot_image((1920, 1080));
    restore_factory().expect("the camera is not settled in its factory mode");
    let _restore = Restore;

    let mut losses = Vec::new();
    let mut stalls = Vec::new();
    for round in 1..=rounds {
        let running = load_firmware(&image).expect("the firmware did not load");
        let session = match Session::start(&running, &Settings::default()) {
            // `Session::start` detected a stalled start. Reload, as the
            // application does.
            Err(error) if stalled(&error) => {
                eprintln!(
                    "+{:.2} s: round {round}: a stalled start, caught",
                    at()
                );
                stalls.push(round);
                let _ = reboot_to_bootloader(&running);
                continue;
            }
            started => started.expect("the pipeline did not start"),
        };
        let worker = Worker::start(session);
        let mut video = Video::open();
        let streaming = Instant::now();
        let (mut frames, mut log, mut lost) = (0, String::new(), None);
        while streaming.elapsed() < Duration::from_secs(6) && lost.is_none() {
            log += &worker.log.try_iter().collect::<Vec<_>>().join("\n");
            let fd = video.file.as_raw_fd();
            match v4l2::wait_readable(fd, 100) {
                Ok(true) => {
                    frames += usize::from(video.count_frame() == Some(true))
                }
                Ok(false) => {}
                Err(error) => lost = Some(format!("video: {error}")),
            }
            if worker.thread.is_finished() {
                lost = Some("the session ended".into());
            }
        }
        let mut when = "while video was streaming";
        if lost.is_none() {
            // Stop the stream and check that the session survives it.
            drop(video);
            let stopped = Instant::now();
            while stopped.elapsed() < Duration::from_millis(1500)
                && lost.is_none()
            {
                log += &worker.log.try_iter().collect::<Vec<_>>().join("\n");
                if worker.thread.is_finished() {
                    when = "after video was stopped";
                    lost = Some(format!(
                        "the session ended {:.2} s after the stop",
                        stopped.elapsed().as_secs_f32()
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        match lost {
            None => {
                worker.stop();
                hand_back(&running, None);
            }
            Some(how) => {
                let after = streaming.elapsed().as_secs_f32();
                std::thread::sleep(Duration::from_millis(300));
                log += &worker.log.try_iter().collect::<Vec<_>>().join("\n");
                let session = worker.thread.join().unwrap();
                let log = log
                    .replace("\x1b[0m", "")
                    .replace("\x1b[91m", "")
                    .replace("\x1b[32m", "")
                    .replace("\x1b[34m", "");
                let tail: String = log
                    .chars()
                    .rev()
                    .take(600)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                eprintln!(
                    "+{:.2} s: round {round}: LOST {when}, {after:.1} s after it started, {frames} frames ({how}; session {session:?}); now {:?}; the firmware last said:\n{tail}\n",
                    at(),
                    find().map(|(stage, _)| stage)
                );
                losses.push(round);
                restore_factory()
                    .or_else(|_| repair(&image))
                    .expect("unplug the camera");
            }
        }
    }
    eprintln!(
        "+{:.2} s: {rounds} rounds, stalled starts caught in {stalls:?}, lost in {losses:?}",
        at()
    );
    finish(start);
    assert!(
        losses.is_empty(),
        "the camera dropped off the bus in rounds {losses:?}"
    );
}

#[test]
fn a_stalled_start_is_told_from_other_failures() {
    assert!(stalled(&io::Error::other(Stalled)));
    assert!(!stalled(&io::Error::other("the camera refused buildPipeline")));
    assert!(!stalled(&error(libc::ESHUTDOWN)));
    assert!(!stalled(&context(
        "connecting to the firmware",
        io::Error::other(Stalled)
    )));
    assert_eq!(
        io::Error::other(Stalled).to_string(),
        "the firmware did not start its camera"
    );
}

#[test]
fn a_device_is_told_to_restart_only_once() {
    let start = Instant::now();
    let later = |seconds| start + Duration::from_secs(seconds);
    let (first, second) =
        (entry(Stage::Firmware, 8, 6).1, entry(Stage::Firmware, 8, 7).1);
    let mut told = Vec::new();
    assert!(note_reboot(&mut told, &first, start));
    assert!(
        !note_reboot(&mut told, &first, later(1)),
        "the same device a second later"
    );
    assert!(note_reboot(&mut told, &second, later(1)), "another device");
    // Entries expire, because device numbers are eventually reused.
    assert!(note_reboot(&mut told, &first, later(31)));
    assert_eq!(told.len(), 1);
}

/// A recovery tool, not a check. Runs `repair` on the camera in whatever state
/// it is in, which fixes a factory app stuck in the restart loop. Filter:
/// `mend_the_camera`. About 20 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn mend_the_camera() {
    let path = crate::firmware::path().expect("no home directory");
    let mut firmware = crate::firmware::load(&path)
        .expect("firmware file missing or not the pinned build");
    depthai::patch_frame_sizes(&mut firmware, (1920, 1080));
    let before = find().map(|(stage, _)| stage);
    let mended = repair(&depthai::boot_image(&firmware));
    eprintln!("was {before:?}; now {mended:x?}");
    mended.expect("the camera was not mended; unplug it and plug it back in");
}
