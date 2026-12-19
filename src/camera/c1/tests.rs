//! Tests for the C1 backend, driven through the [`Camera`] trait.
//!
//! See the notes on hardware tests at the top of `src/opal/tests.rs`.

use super::*;

fn shown(camera: &mut C1Camera, id: u32) -> bool {
    camera.controls().unwrap().iter().any(|control| control.id == id)
}

fn value(camera: &mut C1Camera, id: u32) -> Control {
    let controls = camera.controls().unwrap();
    controls.into_iter().find(|control| control.id == id).unwrap()
}

/// Polls the camera, as the window does, until `done` returns true. Panics
/// after `seconds`, or if the camera reports an error.
fn wait(
    camera: &mut C1Camera,
    seconds: u64,
    done: impl Fn(&mut C1Camera) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !done(camera) {
        assert!(
            Instant::now() < deadline,
            "timed out; status {:?}",
            camera.status()
        );
        assert_eq!(camera.take_error(), None);
        camera.poll();
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Opens the camera once it is settled in its factory app. The user's saved
/// settings are neither read nor written.
fn open() -> C1Camera {
    opal::restore_factory(&mut Reboots::new())
        .expect("the camera is not settled in its factory mode");
    let mut camera = C1Camera::open().unwrap();
    camera.settings_path = None;
    camera.settings = Settings::default();
    wait(&mut camera, 5, |camera| camera.video_device().is_some());
    camera
}

/// Unlocks the camera and waits until it is ready.
fn unlock(camera: &mut C1Camera) {
    camera.set(UNLOCK, 1).unwrap();
    // If the firmware file is missing (for example with an empty
    // `XDG_DATA_HOME`), the camera queues the download prompt and does nothing
    // until it is accepted.
    if let Some(prompt) = camera.take_prompt() {
        eprintln!(
            "  asked: {} / {}",
            prompt.heading,
            prompt.body.replace('\n', " ")
        );
        assert!(
            !camera.poll()
                && camera.status().is_none()
                && camera.video_device().is_some()
        );
        let Action::Set { id, value } = prompt.action else {
            panic!("this test needs access to the camera's USB device");
        };
        camera.set(id, value).unwrap();
    }
    assert!(camera.poll());
    assert!(camera.status().is_some() && camera.video_device().is_none());
    wait(camera, 60, |camera| {
        camera.status().is_none() && camera.video_device().is_some()
    });
    assert_eq!(value(camera, UNLOCK).value, 1);
    assert!(value(camera, AUTO_FOCUS).enabled);
}

/// Ends a hardware test: the camera has to return to its factory app and stay
/// on the bus.
fn finish(start: Instant) {
    let restored = opal::restore_factory(&mut Reboots::new());
    eprintln!(
        "+{:.2} s: factory app: {restored:x?}",
        start.elapsed().as_secs_f32()
    );
    restored.expect("the camera did not settle in its factory mode; unplug it and plug it back in");
}

/// Drives the camera through the `Camera` trait as the window does: unlock,
/// change settings, lock, unlock again, close. Filter: `through_the_window`.
/// About 50 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn unlocks_and_locks_through_the_window_interface() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let mut camera = open();
    let names = |camera: &mut C1Camera| -> Vec<String> {
        let controls = camera.controls().unwrap();
        let name = |c: &Control| {
            format!("{}{}", c.name, if c.enabled { "" } else { " (locked)" })
        };
        controls.iter().map(name).collect()
    };
    let listed = names(&mut camera);
    eprintln!(
        "+{:.2} s: factory, video {:?}: {listed:?}",
        at(),
        camera.video_device()
    );
    assert!(
        !shown(&mut camera, AUTO_FOCUS) && !shown(&mut camera, WHITE_BALANCE)
    );

    unlock(&mut camera);
    let listed = names(&mut camera);
    eprintln!(
        "+{:.2} s: unlocked, video {:?}: {listed:?}",
        at(),
        camera.video_device()
    );
    let modes = crate::ui::preview::modes(camera.video_device().unwrap());
    eprintln!(
        "  modes: {:?}",
        modes.iter().map(crate::ui::preview::Mode::label).collect::<Vec<_>>()
    );

    camera.set(AUTO_FOCUS, 0).unwrap();
    for position in [0, 100, 200] {
        camera.set(LENS_POSITION, position).unwrap();
    }
    camera.set(AUTO_WHITE_BALANCE, 0).unwrap();
    camera.set(WHITE_BALANCE, 5000).unwrap();
    assert!(camera.set(LENS_POSITION, 256).is_err());
    assert!(value(&mut camera, LENS_POSITION).enabled);
    assert_eq!(value(&mut camera, LENS_POSITION).value, 200);
    std::thread::sleep(Duration::from_secs(1));
    camera.set(AUTO_FOCUS, 1).unwrap();
    camera.set(AUTO_WHITE_BALANCE, 1).unwrap();
    assert!(!value(&mut camera, LENS_POSITION).enabled);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!((camera.take_error(), camera.status()), (None, None));

    camera.set(UNLOCK, 0).unwrap();
    wait(&mut camera, 5, |camera| camera.status().is_some());
    eprintln!("+{:.2} s: {:?}", at(), camera.status());
    // The unlock switch stays disabled until the factory app has settled.
    assert!(!value(&mut camera, UNLOCK).enabled);
    wait(&mut camera, 40, |camera| {
        camera.status().is_none() && camera.video_device().is_some()
    });
    eprintln!("+{:.2} s: locked again", at());
    assert_eq!(value(&mut camera, UNLOCK).value, 0);
    assert!(
        value(&mut camera, UNLOCK).enabled && !shown(&mut camera, AUTO_FOCUS)
    );

    unlock(&mut camera);
    eprintln!("+{:.2} s: unlocked again", at());
    std::thread::sleep(Duration::from_secs(2));
    drop(camera);
    eprintln!("+{:.2} s: closed", at());
    finish(start);
}

/// Drops the camera as soon as it has unlocked, when the pipeline has only just
/// started. Filter: `closing_at_once`. About 25 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn survives_closing_at_once_after_unlocking() {
    let start = Instant::now();
    let mut camera = open();
    unlock(&mut camera);
    drop(camera);
    eprintln!(
        "+{:.2} s: closed straight after unlocking",
        start.elapsed().as_secs_f32()
    );
    finish(start);
}

/// Drops the camera while it is between boot stages. The worker has to finish
/// loading the firmware before it can hand the camera back: stopping part-way
/// could leave it in its boot ROM. Filter: `closing_while_starting`. About 25
/// s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn survives_closing_while_starting() {
    let start = Instant::now();
    let mut camera = open();
    camera.set(UNLOCK, 1).unwrap();
    assert!(
        camera.take_prompt().is_none(),
        "this test needs the firmware file in place"
    );
    std::thread::sleep(Duration::from_millis(1200));
    let stage = opal::find().map(|(stage, _)| stage);
    drop(camera);
    eprintln!(
        "+{:.2} s: closed while starting (camera was at {stage:?})",
        start.elapsed().as_secs_f32()
    );
    finish(start);
}

/// Locks and unlocks three times in a row, with extra changes while the camera
/// is busy. Filter: `flipping`. About 70 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn survives_flipping_the_switch_repeatedly() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let mut camera = open();
    for round in 1..=3 {
        unlock(&mut camera);
        camera.set(UNLOCK, 0).unwrap();
        // Changes while the camera is busy are ignored.
        camera.set(UNLOCK, 1).unwrap();
        camera.set(UNLOCK, 0).unwrap();
        wait(&mut camera, 5, |camera| camera.status().is_some());
        camera.set(UNLOCK, 1).unwrap();
        wait(&mut camera, 40, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        assert_eq!(value(&mut camera, UNLOCK).value, 0);
        eprintln!("+{:.2} s: round {round} locked again", at());
    }
    drop(camera);
    finish(start);
}

/// Opens the camera as the application does at start-up, which unlocks it
/// immediately, and checks that only usable controls are listed. Filter:
/// `opens_unlocking`. About 25 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn opens_unlocking_and_lists_only_what_works() {
    let start = Instant::now();
    let mut camera = open();
    camera.unlock_at_once();
    assert!(
        camera.take_prompt().is_none(),
        "this test needs the firmware file in place"
    );
    wait(&mut camera, 60, |camera| {
        camera.status().is_none() && camera.video_device().is_some()
    });
    assert_eq!(value(&mut camera, UNLOCK).value, 1);

    let controls = camera.controls().unwrap();
    let names: Vec<_> =
        controls.iter().map(|c| (c.name.as_str(), c.enabled)).collect();
    eprintln!("+{:.2} s: unlocked: {names:?}", start.elapsed().as_secs_f32());
    // Each appears once: the UVC device's own focus and white balance controls
    // are filtered out.
    for name in [
        "Autofocus",
        "Focus Distance",
        "Automatic White Balance",
        "Colour Temperature",
    ] {
        assert_eq!(
            controls.iter().filter(|c| c.name == name).count(),
            1,
            "{name}"
        );
    }
    assert!(
        !controls.iter().any(|c| c.name == "Lower Frame Rate in Low Light")
    );

    // Gain and exposure time are only enabled in manual exposure mode.
    let enabled = |camera: &mut C1Camera, name: &str| {
        camera
            .controls()
            .unwrap()
            .iter()
            .find(|c| c.name == name)
            .unwrap()
            .enabled
    };
    assert!(
        !enabled(&mut camera, "Gain") && !enabled(&mut camera, "Exposure Time")
    );
    assert!(
        camera.set(uvc::GAIN, 800).is_err(),
        "the camera now takes a gain in automatic mode"
    );
    camera.set(uvc::EXPOSURE_MODE, 1).unwrap();
    assert!(
        enabled(&mut camera, "Gain") && enabled(&mut camera, "Exposure Time")
    );
    camera.set(uvc::GAIN, 800).unwrap();
    camera.set(uvc::EXPOSURE_MODE, uvc::EXPOSURE_AUTOMATIC).unwrap();
    assert!(!enabled(&mut camera, "Gain"));

    drop(camera);
    finish(start);
}

/// Runs without a camera. If one is connected, its state is not changed.
#[test]
fn the_output_size_is_only_offered_once_unlocked_and_only_real_sizes_are_kept()
{
    let mut camera = C1Camera::open().unwrap();
    camera.settings_path = None;
    camera.settings = Settings::default();
    assert!(!shown(&mut camera, RESOLUTION) && shown(&mut camera, UNLOCK));
    // A size chosen while locked is kept for the next unlock.
    camera.set(RESOLUTION, 2160).unwrap();
    assert_eq!((camera.settings.size(), camera.status()), ((3840, 2160), None));
    for nonsense in [0, 1081, -720, 70_000] {
        assert!(camera.set(RESOLUTION, nonsense).is_err(), "{nonsense}");
    }
    assert_eq!(camera.settings.resolution, 2160);
}

/// Unlocks at the default size, switches to 4K and to 720p, and checks that the
/// camera then offers exactly that size. Also unlocks with 4K already saved.
/// Filter: `changes_output_size`. About 55 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn changes_output_size() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let offered = |camera: &mut C1Camera| -> Vec<(u32, u32)> {
        let modes = crate::ui::preview::modes(camera.video_device().unwrap());
        modes.iter().map(|mode| (mode.width, mode.height)).collect()
    };
    let mut camera = open();
    unlock(&mut camera);
    assert_eq!(offered(&mut camera), [(1920, 1080)]);
    let choice = value(&mut camera, RESOLUTION);
    assert_eq!(
        (choice.value, choice.default, choice.enabled),
        (1080, 1080, true)
    );
    eprintln!(
        "+{:.2} s: unlocked at {:?}; choices {:?}",
        at(),
        offered(&mut camera),
        choice.kind
    );

    for (height, size) in [(2160, (3840, 2160)), (720, (1280, 720))] {
        let began = Instant::now();
        camera.set(RESOLUTION, height).unwrap();
        assert!(camera.poll());
        assert!(camera.status().is_some() && camera.video_device().is_none());
        wait(&mut camera, 30, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        eprintln!(
            "+{:.2} s: {height} took {:.1} s; offers {:?}",
            at(),
            began.elapsed().as_secs_f32(),
            offered(&mut camera)
        );
        assert_eq!(offered(&mut camera), [size]);
        assert_eq!(value(&mut camera, RESOLUTION).value, height);
        assert!(value(&mut camera, AUTO_FOCUS).enabled);
    }
    // Selecting the current size does nothing.
    camera.set(RESOLUTION, 720).unwrap();
    assert!(!camera.poll() && camera.status().is_none());
    drop(camera);
    finish(start);

    let mut camera = open();
    camera.settings.resolution = 2160;
    unlock(&mut camera);
    eprintln!(
        "+{:.2} s: started with 4K saved; offers {:?}",
        at(),
        offered(&mut camera)
    );
    assert_eq!(offered(&mut camera), [(3840, 2160)]);
    drop(camera);
    finish(start);
}

/// Leaves the firmware running with no session, as a killed application does,
/// then opens the camera. It has to unlock normally, and the factory app has to
/// work after it is closed. The other state a kill can lead to, the restart
/// loop, is covered in `opal`. Filter: `killed_app`. About 35 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn starting_up_takes_over_firmware_a_killed_app_left_running() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let path = firmware::path().expect("no home directory");
    let mut image = firmware::load(&path)
        .expect("firmware file missing or not the pinned build");
    image::patch_frame_sizes(&mut image, (1920, 1080));
    let mut reboots = Reboots::new();
    opal::restore_factory(&mut reboots)
        .expect("the camera is not settled in its factory mode");
    let device = opal::load_firmware(&mut reboots, &image::boot_image(&image))
        .expect("the firmware did not load");
    let mut session = Session::start(&device, &Settings::default())
        .expect("the pipeline did not start");
    // Start and stop a stream, as normal use would have.
    let mut stream = None;
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(5) {
        session.idle(Duration::from_millis(100)).unwrap();
        let node = v4l2::capture_devices()
            .into_iter()
            .find(|(name, _)| name.contains(opal::VIDEO_NAME));
        stream = stream.or_else(|| opal::start_stream(&node?.1).ok());
    }
    assert!(stream.expect("no video stream").wait(0).unwrap());
    session.idle(Duration::from_secs(2)).unwrap();
    // Drop the session without handing the camera back, as a kill does.
    drop(session);
    assert_eq!(opal::find(), Some((opal::Stage::Firmware, device)));
    eprintln!("+{:.2} s: left running the firmware, unattended", at());

    let mut camera = C1Camera::open().unwrap();
    camera.settings_path = None;
    camera.settings = Settings::default();
    camera.unlock_at_once();
    assert!(
        camera.take_prompt().is_none(),
        "this test needs the firmware file in place"
    );
    wait(&mut camera, 60, |camera| {
        camera.status().is_none() && camera.video_device().is_some()
    });
    assert_eq!(value(&mut camera, UNLOCK).value, 1);
    eprintln!("+{:.2} s: started up and unlocked", at());
    drop(camera);
    finish(start);
}

/// Streams from the camera's video device whenever it has one, as the
/// application's preview does. Follows a change of device after `LAG`, which
/// approximates the window's polling delay.
struct Viewer {
    stream: Option<(PathBuf, v4l2::Capture)>,
    /// When the camera's video device was first seen to differ from the one
    /// being streamed.
    changed: Option<Instant>,
    frames: usize,
}

impl Viewer {
    const LAG: Duration = Duration::from_millis(400);

    fn new() -> Self {
        Self { stream: None, changed: None, frames: 0 }
    }

    fn follow(&mut self, device: Option<&Path>) {
        let watching = self.stream.as_ref().map(|(path, _)| path.as_path());
        if watching != device {
            let since = *self.changed.get_or_insert_with(Instant::now);
            if since.elapsed() >= Self::LAG {
                self.stream = None;
                self.changed = None;
                self.stream = device.and_then(|path| {
                    Some((path.to_path_buf(), opal::start_stream(path).ok()?))
                });
            }
        } else {
            self.changed = None;
        }
        if let Some((_, stream)) = &mut self.stream {
            while stream.frame(|_| ()).is_ok_and(|frame| frame.is_some()) {
                self.frames += 1;
            }
        }
    }

    /// Returns the number of frames received since the last call.
    fn take_frames(&mut self) -> usize {
        std::mem::take(&mut self.frames)
    }
}

/// Like `wait`, with `viewer` streaming throughout.
fn wait_watched(
    camera: &mut C1Camera,
    viewer: &mut Viewer,
    seconds: u64,
    done: impl Fn(&mut C1Camera) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        viewer.follow(camera.video_device());
        if done(camera) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out; status {:?}",
            camera.status()
        );
        assert_eq!(camera.take_error(), None);
        camera.poll();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Runs every operation the window offers with a video stream running
/// throughout, as the preview is in the application: unlock from a streaming
/// factory app, change size twice, lock, unlock, quit. No step may fail, video
/// has to return after each change, and quitting has to be quick. Filter:
/// `with_video_running`. About 60 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn every_change_works_with_video_running() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let ready = |camera: &mut C1Camera| {
        camera.status().is_none() && camera.video_device().is_some()
    };
    let mut camera = open();
    let mut viewer = Viewer::new();
    // Stream for two seconds and check that enough frames arrived.
    let watch = |camera: &mut C1Camera, viewer: &mut Viewer, label: &str| {
        viewer.take_frames();
        let until = Instant::now() + Duration::from_secs(2);
        wait_watched(camera, viewer, 5, |_| Instant::now() >= until);
        let frames = viewer.take_frames();
        eprintln!("+{:.2} s: {label}: {frames} frames in 2 s", at());
        assert!(frames > 30, "{label}: only {frames} frames in 2 s");
    };
    watch(&mut camera, &mut viewer, "factory");

    camera.set(UNLOCK, 1).unwrap();
    assert!(
        camera.take_prompt().is_none(),
        "this test needs the firmware file in place"
    );
    wait_watched(&mut camera, &mut viewer, 5, |camera| {
        camera.status().is_some()
    });
    wait_watched(&mut camera, &mut viewer, 40, ready);
    assert_eq!(value(&mut camera, UNLOCK).value, 1);
    watch(&mut camera, &mut viewer, "unlocked");

    for height in [2160, 720] {
        camera.set(RESOLUTION, height).unwrap();
        wait_watched(&mut camera, &mut viewer, 5, |camera| {
            camera.status().is_some()
        });
        wait_watched(&mut camera, &mut viewer, 40, ready);
        assert_eq!(value(&mut camera, RESOLUTION).value, height);
        watch(&mut camera, &mut viewer, &format!("at {height}"));
    }

    camera.set(UNLOCK, 0).unwrap();
    wait_watched(&mut camera, &mut viewer, 5, |camera| {
        camera.status().is_some()
    });
    wait_watched(&mut camera, &mut viewer, 60, ready);
    assert_eq!(value(&mut camera, UNLOCK).value, 0);
    watch(&mut camera, &mut viewer, "locked again");

    camera.set(UNLOCK, 1).unwrap();
    wait_watched(&mut camera, &mut viewer, 5, |camera| {
        camera.status().is_some()
    });
    wait_watched(&mut camera, &mut viewer, 40, ready);
    watch(&mut camera, &mut viewer, "unlocked again");

    // Quit in the window's order: the preview first, then the camera.
    drop(viewer);
    let began = Instant::now();
    drop(camera);
    let took = began.elapsed();
    eprintln!("+{:.2} s: quitting took {:.1} s", at(), took.as_secs_f32());
    finish(start);
    assert!(took < Duration::from_secs(5), "quitting took {took:?}");
}

/// Changes the output size twelve times in a row with video streaming. Each
/// change reloads the firmware, so this exercises the loader's handling of
/// transient errors. Filter: `twelve_times`. About 70 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn the_output_size_changes_twelve_times_running() {
    let start = Instant::now();
    let ready = |camera: &mut C1Camera| {
        camera.status().is_none() && camera.video_device().is_some()
    };
    let mut camera = open();
    let mut viewer = Viewer::new();
    camera.set(UNLOCK, 1).unwrap();
    wait_watched(&mut camera, &mut viewer, 5, |camera| {
        camera.status().is_some()
    });
    wait_watched(&mut camera, &mut viewer, 40, ready);
    let mut slowest = Duration::ZERO;
    for round in 0..12 {
        let height = [2160, 720, 1440, 1080][round % 4];
        let began = Instant::now();
        camera.set(RESOLUTION, height).unwrap();
        wait_watched(&mut camera, &mut viewer, 5, |camera| {
            camera.status().is_some()
        });
        wait_watched(&mut camera, &mut viewer, 40, ready);
        assert_eq!(
            value(&mut camera, RESOLUTION).value,
            height,
            "round {round}"
        );
        slowest = slowest.max(began.elapsed());
    }
    eprintln!(
        "+{:.2} s: twelve changes, the slowest {:.1} s",
        start.elapsed().as_secs_f32(),
        slowest.as_secs_f32()
    );
    drop(viewer);
    drop(camera);
    finish(start);
}

/// Makes the next `count` attempts to connect to the firmware fail with a USB
/// I/O error. Dropping it clears the fault.
struct Refusing;

impl Refusing {
    fn connections(count: u32) -> Self {
        opal::faults::REFUSED_CONNECTIONS
            .store(count, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for Refusing {
    fn drop(&mut self) {
        opal::faults::REFUSED_CONNECTIONS
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Injects a USB I/O error on the first attempts to connect to the firmware, which
/// a device that has just enumerated can return. Unlocking and resizing have to
/// retry and succeed. Filter: `refuses_at_first`. About 30 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn unlocking_and_resizing_survive_firmware_that_refuses_at_first() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let mut camera = open();
    {
        let _refusing = Refusing::connections(3);
        let began = Instant::now();
        unlock(&mut camera);
        eprintln!(
            "+{:.2} s: unlocked after three refusals, in {:.1} s",
            at(),
            began.elapsed().as_secs_f32()
        );
    }
    {
        let _refusing = Refusing::connections(10);
        let began = Instant::now();
        camera.set(RESOLUTION, 720).unwrap();
        wait(&mut camera, 5, |camera| camera.status().is_some());
        wait(&mut camera, 40, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        assert_eq!(value(&mut camera, RESOLUTION).value, 720);
        eprintln!(
            "+{:.2} s: resized after ten refusals, in {:.1} s",
            at(),
            began.elapsed().as_secs_f32()
        );
    }
    drop(camera);
    finish(start);
}

/// Injects a firmware that never accepts a connection. The error has to be
/// reported promptly and name the failing step, the camera has to be handed
/// back and work as a webcam, and a second unlock has to succeed. Filter:
/// `failed_unlock`. About 55 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn a_failed_unlock_is_reported_handed_back_and_can_be_tried_again() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let mut camera = open();
    let refusing = Refusing::connections(u32::MAX);
    camera.set(UNLOCK, 1).unwrap();

    let began = Instant::now();
    let mut error = None;
    while error.is_none() {
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "no error reported; status {:?}",
            camera.status()
        );
        camera.poll();
        error = camera.take_error();
        std::thread::sleep(Duration::from_millis(100));
    }
    let error = error.unwrap();
    eprintln!(
        "+{:.2} s: told after {:.1} s: {error}",
        at(),
        began.elapsed().as_secs_f32()
    );
    assert!(
        error.contains("could not connect to the firmware")
            && error.contains("USB error"),
        "{error}"
    );
    // The error is reported before the camera has returned to its factory app.
    camera.poll();
    assert_eq!(camera.status().as_deref(), Some(status::RETURNING));
    assert!(!value(&mut camera, UNLOCK).enabled);

    wait(&mut camera, 40, |camera| {
        camera.status().is_none() && camera.video_device().is_some()
    });
    eprintln!("+{:.2} s: a plain webcam again", at());
    assert_eq!(value(&mut camera, UNLOCK).value, 0);
    assert!(
        value(&mut camera, UNLOCK).enabled && !shown(&mut camera, AUTO_FOCUS)
    );
    assert!(matches!(opal::find(), Some((opal::Stage::Factory, _))));

    drop(refusing);
    unlock(&mut camera);
    eprintln!("+{:.2} s: unlocked at the second attempt", at());
    drop(camera);
    finish(start);
}

/// Checks that dropping the camera does not wait for it to finish returning to
/// its factory app, either after a lock or after a failed unlock, and that the
/// camera still ends up in its factory app. Filter: `quitting_is_quick`. About
/// 55 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn quitting_is_quick_whatever_the_camera_is_doing() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let quit = |camera: C1Camera, when: &str, limit: u64| {
        let began = Instant::now();
        drop(camera);
        let took = began.elapsed();
        eprintln!(
            "+{:.2} s: quitting {when} took {:.2} s",
            at(),
            took.as_secs_f32()
        );
        assert!(
            took < Duration::from_secs(limit),
            "quitting {when} took {took:?}"
        );
    };

    let mut camera = open();
    unlock(&mut camera);
    camera.set(UNLOCK, 0).unwrap();
    wait(&mut camera, 5, |camera| camera.status().is_some());
    std::thread::sleep(Duration::from_secs(2));
    quit(camera, "while the camera is on its way back", 1);
    finish(start);

    let mut camera = open();
    let refusing = Refusing::connections(u32::MAX);
    camera.set(UNLOCK, 1).unwrap();
    let began = Instant::now();
    while camera.take_error().is_none() {
        assert!(began.elapsed() < Duration::from_secs(20), "no error reported");
        camera.poll();
        std::thread::sleep(Duration::from_millis(50));
    }
    // The firmware is running, so it is handed back first. Without a pipeline
    // it never produces video, so `hand_back` waits out its three-second frame
    // timeout. The window is already hidden by then.
    quit(camera, "straight after a failed unlock", 6);
    drop(refusing);
    finish(start);
}

/// Injects stalled firmware starts (see `opal::Error::Stalled`). A single stalled
/// start has to be retried without an error reaching the user. Firmware that
/// stalls on every attempt has to be reported, with the camera left in its
/// factory app. Filter: `stalled_start`. About 65 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn a_stalled_start_is_loaded_again_and_reported_if_it_persists() {
    use std::sync::atomic::Ordering;
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let stalls = &opal::faults::STALLED_STARTS;
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            opal::faults::STALLED_STARTS
                .store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _reset = Reset;

    let mut camera = open();
    let mut viewer = Viewer::new();
    stalls.store(1, Ordering::SeqCst);
    let began = Instant::now();
    camera.set(UNLOCK, 1).unwrap();
    wait_watched(&mut camera, &mut viewer, 5, |camera| {
        camera.status().is_some()
    });
    wait_watched(&mut camera, &mut viewer, 40, |camera| {
        camera.status().is_none() && camera.video_device().is_some()
    });
    assert_eq!(
        (value(&mut camera, UNLOCK).value, stalls.load(Ordering::SeqCst)),
        (1, 0)
    );
    eprintln!(
        "+{:.2} s: unlocked {:.1} s after one stalled start",
        at(),
        began.elapsed().as_secs_f32()
    );
    // Check that the session it ended up with produces video.
    viewer.take_frames();
    let until = Instant::now() + Duration::from_secs(2);
    wait_watched(&mut camera, &mut viewer, 5, |_| Instant::now() >= until);
    assert!(viewer.take_frames() > 30);
    drop(viewer);
    drop(camera);
    finish(start);

    let mut camera = open();
    stalls.store(u32::MAX, Ordering::SeqCst);
    camera.set(UNLOCK, 1).unwrap();
    let began = Instant::now();
    let mut error = None;
    while error.is_none() {
        assert!(
            began.elapsed() < Duration::from_secs(40),
            "no error reported; status {:?}",
            camera.status()
        );
        camera.poll();
        error = camera.take_error();
        std::thread::sleep(Duration::from_millis(100));
    }
    let error = error.unwrap();
    eprintln!(
        "+{:.2} s: told after {:.1} s: {error}",
        at(),
        began.elapsed().as_secs_f32()
    );
    assert!(error.contains("did not start its camera"), "{error}");
    wait(&mut camera, 40, |camera| {
        camera.status().is_none() && camera.video_device().is_some()
    });
    assert_eq!(value(&mut camera, UNLOCK).value, 0);
    drop(camera);
    finish(start);
}

/// Reboots the firmware underneath a running session, as a firmware crash does.
/// The worker has to reload it with the same settings twice without reporting
/// anything. The third failure has to be reported, with the camera left in its
/// factory app. Filter: `restarts_itself`. About 100 s.
#[test]
#[ignore = "loads firmware into a connected Opal C1"]
fn a_camera_that_restarts_itself_is_started_again() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let ready = |camera: &mut C1Camera| {
        camera.status().is_none() && camera.video_device().is_some()
    };
    let mut camera = open();
    unlock(&mut camera);
    camera.set(AUTO_FOCUS, 0).unwrap();
    camera.set(LENS_POSITION, 77).unwrap();
    std::thread::sleep(Duration::from_millis(500));

    // Reboot the firmware from outside the application, as when it crashes.
    let restart = || {
        let (stage, device) = opal::find().expect("no camera");
        assert_eq!(stage, opal::Stage::Firmware);
        opal::reboot_to_bootloader(&mut Reboots::new(), &device).unwrap();
    };
    for round in 1..=REVIVALS {
        restart();
        let began = Instant::now();
        wait(&mut camera, 10, |camera| camera.status().is_some());
        wait(&mut camera, 40, ready);
        assert_eq!(value(&mut camera, UNLOCK).value, 1);
        assert_eq!(
            (
                value(&mut camera, LENS_POSITION).value,
                value(&mut camera, AUTO_FOCUS).value
            ),
            (77, 0)
        );
        eprintln!(
            "+{:.2} s: restart {round}: unlocked again after {:.1} s",
            at(),
            began.elapsed().as_secs_f32()
        );
    }

    restart();
    let began = Instant::now();
    let mut error = None;
    while error.is_none() {
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "no error reported; status {:?}",
            camera.status()
        );
        camera.poll();
        error = camera.take_error();
        std::thread::sleep(Duration::from_millis(100));
    }
    let error = error.unwrap();
    eprintln!("+{:.2} s: third restart: {error}", at());
    assert!(error.contains(strings::cause::STOPPED_ANSWERING), "{error}");
    // Reboots without a stream running can put the factory app into its restart
    // loop, which the application then has to repair. That takes over a minute.
    let deadline = Instant::now() + Duration::from_secs(150);
    while !ready(&mut camera) {
        assert!(Instant::now() < deadline, "still {:?}", camera.status());
        camera.poll();
        if let Some(more) = camera.take_error() {
            eprintln!("+{:.2} s: also told: {more}", at());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("+{:.2} s: a plain webcam again", at());
    assert_eq!(value(&mut camera, UNLOCK).value, 0);
    drop(camera);
    finish(start);
}

/// Causes the restart loop, then opens the camera as the application does at
/// start-up. It has to unlock, and the factory app has to work after it is
/// closed. This is the recovery path for a camera left in the loop by a killed
/// application. If the last step fails, power-cycle the camera. Filter:
/// `starting_the_app_mends`. About 95 s.
#[test]
#[ignore = "deliberately puts a connected Opal C1 into a restart loop"]
fn starting_the_app_mends_a_factory_app_that_keeps_restarting() {
    let start = Instant::now();
    let at = || start.elapsed().as_secs_f32();
    let (_, broken) =
        opal::tests::break_factory_app(&mut Reboots::new(), start);

    let mut camera = C1Camera::open().unwrap();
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
