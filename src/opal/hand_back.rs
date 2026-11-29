//! Returning the camera from the firmware to its factory app.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use super::session::Session;
use super::stage::{
    Reboots, Stage, VIDEO_NAME, find_next, listed, load_firmware,
    reboot_to_bootloader,
};
use super::{POLL_PAUSE, trace};
use crate::linux::usb::Device;
use crate::linux::v4l2;
use crate::settings::Settings;

/// How long the factory app has to stay on the bus to count as restored.
const SETTLED: Duration = Duration::from_secs(3);
/// How long [`hand_back`] waits for a busy video device to become free.
///
/// PipeWire was measured to release the device about 50 ms after its last
/// client stopped.
const BUSY_PATIENCE: Duration = Duration::from_millis(500);
/// How many times the factory app can appear under a new device number
/// before it is reported as `Restarting`.
const MAX_APPEARANCES: u32 = 3;

/// Why [`restore_factory`] failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NotRestored {
    /// The camera is in its boot ROM, which it only leaves when it is given
    /// an image or power-cycled.
    BootRom,
    /// The factory app repeatedly starts and disconnects.
    Restarting,
    /// The camera did not appear within the timeout.
    Missing,
    /// The caller's `stop` condition became true.
    Abandoned,
}

/// Reboots a camera that is running the firmware. If nothing claims the
/// bootloader it starts the factory app about 13 seconds later.
///
/// The reboot is sent while a UVC stream is running, starting one if no
/// other application has one. On the IMX582 revision of the camera, a
/// reboot sent after a stream has run and stopped leaves the factory app
/// unable to stay up: it enumerates, disconnects after about 1.5 s, and
/// repeats until the camera is power-cycled or handed back with a stream
/// running. The exact trigger is not understood, so the stream is always
/// started. `session`, if given, is serviced in the meantime.
pub fn hand_back(
    reboots: &mut Reboots,
    firmware: &Device,
    mut session: Option<&mut Session>,
) {
    // Returns false if the session has failed.
    let mut service = |duration| match &mut session {
        Some(session) => session.idle(duration).is_ok(),
        None => {
            std::thread::sleep(duration);
            true
        }
    };
    let node = v4l2::capture_devices()
        .into_iter()
        .find(|(name, _)| name.contains(VIDEO_NAME));
    // Starting a stream fails with `EBUSY` while another process is
    // streaming, which serves the same purpose. PipeWire also holds the
    // device for a moment after its last client has stopped, so a busy
    // device is tried again for a short time.
    let busy_until = Instant::now() + BUSY_PATIENCE;
    let stream = node.and_then(|(_, path)| {
        loop {
            match start_stream(&path) {
                Err(error)
                    if error.raw_os_error() == Some(libc::EBUSY)
                        && Instant::now() < busy_until
                        && service(POLL_PAUSE) => {}
                started => return started.ok(),
            }
        }
    });
    trace(|| format!("hand-back: started a stream: {}", stream.is_some()));
    if let Some(stream) = &stream {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !stream.wait(0).unwrap_or(false)
            && Instant::now() < deadline
            && service(POLL_PAUSE)
        {}
        trace(|| format!("hand-back: frame ready: {:?}", stream.wait(0)));
        // Give the sensor time to finish starting after the first frame.
        service(Duration::from_millis(500));
    }
    let _ = reboot_to_bootloader(reboots, firmware);
    // Whether or not the request was sent, the device is not asked again.
    reboots.note(firmware, Instant::now());
    // Keep the stream open until the device has disconnected.
    let deadline = Instant::now() + Duration::from_secs(2);
    while listed(firmware) && Instant::now() < deadline {
        std::thread::sleep(POLL_PAUSE);
    }
}

/// Starts a video stream that nothing displays, for when the camera needs
/// to be streaming (see [`hand_back`]): NV12 at 1080p, or the nearest size
/// the camera offers.
///
/// Fails with `EBUSY` if another process is already streaming.
pub fn start_stream(path: &Path) -> io::Result<v4l2::Capture> {
    v4l2::Capture::start(path, v4l2::PIX_FMT_NV12, (1920, 1080), 2)
}

/// Hands back the camera if it is running firmware that no session is
/// attached to.
pub fn leave_firmware(reboots: &mut Reboots) {
    if let Some((Stage::Firmware, device)) = find_next(reboots) {
        hand_back(reboots, &device, None);
    }
}

/// Waits for the camera to be running its factory app, handing it back
/// first if it is running the firmware.
///
/// Returns once the factory app has stayed on the bus for `SETTLED`. From
/// the firmware this takes about 17 seconds.
pub fn restore_factory(reboots: &mut Reboots) -> Result<Device, NotRestored> {
    restore_factory_unless(reboots, || false)
}

/// Like [`restore_factory`], but returns `NotRestored::Abandoned` once
/// `stop` returns true.
///
/// `stop` is checked after a camera running the firmware has been handed
/// back, so stopping early never leaves the firmware running.
pub fn restore_factory_unless(
    reboots: &mut Reboots,
    stop: impl Fn() -> bool,
) -> Result<Device, NotRestored> {
    let deadline = Instant::now() + Duration::from_secs(60);
    // The factory device last seen and when it appeared.
    let mut seen: Option<(Device, Instant)> = None;
    let mut appearances = 0;
    loop {
        match find_next(reboots) {
            Some((Stage::Factory, device)) => match &seen {
                Some((same, since)) if *same == device => {
                    if since.elapsed() >= SETTLED {
                        return Ok(device);
                    }
                }
                // A different device number means the app restarted.
                _ if appearances == MAX_APPEARANCES => {
                    return Err(NotRestored::Restarting);
                }
                _ => {
                    appearances += 1;
                    seen = Some((device, Instant::now()));
                }
            },
            Some((Stage::BootRom, _)) => return Err(NotRestored::BootRom),
            Some((Stage::Firmware, device)) => {
                hand_back(reboots, &device, None);
            }
            Some((Stage::Bootloader, _)) | None => {}
        }
        if stop() {
            return Err(NotRestored::Abandoned);
        }
        if Instant::now() > deadline {
            return Err(NotRestored::Missing);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Recovers a camera whose factory app keeps restarting (see
/// [`hand_back`]) by loading the firmware in `image` and handing it back
/// with a stream running.
pub fn repair(
    reboots: &mut Reboots,
    image: &[u8],
) -> Result<Device, NotRestored> {
    let handed_back = load_firmware(reboots, image).and_then(|device| {
        let mut session = Session::start(&device, &Settings::default())?;
        hand_back(reboots, &device, Some(&mut session));
        Ok(())
    });
    match handed_back {
        Ok(()) => restore_factory(reboots),
        Err(_) => Err(NotRestored::Restarting),
    }
}
