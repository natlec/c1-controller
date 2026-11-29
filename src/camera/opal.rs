//! The Opal C1's vendor USB interface: boot stage detection, firmware
//! loading, and the session with running DepthAI firmware.
//!
//! The camera is built around an Intel Movidius Myriad X. Each boot stage
//! enumerates as a different USB product, with a new device number each
//! time:
//!
//! ```text
//! factory app --reboot request--> bootloader --USB_ROM_BOOT--> boot ROM
//!      ^                              |                           |
//!      +-------(12 s timeout)---------+                    (upload image)
//!                                                                 v
//!                                                             firmware
//! ```
//!
//! Nothing here writes to the camera's flash. The firmware runs from RAM and
//! is gone after a power cycle.

use std::collections::VecDeque;
use std::io;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::rpc::{self, Value};
use super::xlink::{self, Link};
use super::{control, pipeline, uvc};
use crate::settings::Settings;
use crate::usbfs::{self, Device};

/// Intel Movidius.
const VENDOR: u16 = 0x03e7;
/// DepthAI firmware loaded by a host. Some units also use this ID for the
/// factory app, distinguished by `FACTORY_VERSION`.
const PRODUCT_FIRMWARE: u16 = 0xf63b;
const PRODUCT_BOOTLOADER: u16 = 0xf63c;
/// Firmware booted from flash, which on the C1 is the factory app.
const PRODUCT_FLASH_BOOTED: u16 = 0xf63d;
const PRODUCT_BOOT_ROM: u16 = 0x2485;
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

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A device node could not be opened, or a transfer outside an XLink
    /// connection failed.
    #[error("USB error")]
    Usb(#[from] io::Error),
    #[error(transparent)]
    Link(#[from] xlink::Error),
    #[error("could not connect to the firmware")]
    Connect(#[source] Box<Error>),
    #[error("the bootloader did not restart into the boot ROM")]
    StillBootloader,
    #[error(
        "the camera did not reach its boot ROM; unplug it and plug it back in"
    )]
    NoBootRom,
    #[error("the camera did not start the firmware")]
    NoFirmware,
    /// The firmware acknowledged the pipeline but never logged
    /// `CAMERA_STARTED`.
    ///
    /// In this state no video is produced and the firmware reboots when a
    /// UVC stream is next stopped. Loading the firmware again clears it.
    #[error("the firmware did not start its camera")]
    Stalled,
    /// The firmware answered an RPC with a failure. `text` is whatever
    /// printable text the reply held.
    #[error("the camera refused {call}: {text}")]
    Refused { call: &'static str, text: String },
}

impl Error {
    /// Returns the error from the system call that failed, if one did.
    fn os(&self) -> Option<&io::Error> {
        match self {
            Error::Usb(error) | Error::Link(xlink::Error::Usb(error)) => {
                Some(error)
            }
            _ => None,
        }
    }

    /// Returns whether the user lacks access to the camera's USB device
    /// node.
    pub fn permission_denied(&self) -> bool {
        self.os().is_some_and(|error| {
            error.kind() == io::ErrorKind::PermissionDenied
        })
    }

    /// Returns whether this is an error a USB device produces as it
    /// disconnects.
    pub fn disconnected(&self) -> bool {
        let code = self.os().and_then(io::Error::raw_os_error);
        matches!(code, Some(libc::ESHUTDOWN | libc::ENODEV | libc::EPROTO))
    }

    /// Returns whether this is an error a device can produce while it is
    /// appearing or disconnecting, and that may not recur on a retry.
    fn transient(&self) -> bool {
        use io::ErrorKind::{NotFound, PermissionDenied, TimedOut};
        if matches!(self, Error::Link(xlink::Error::TimedOut)) {
            return true;
        }
        let Some(error) = self.os() else { return false };
        matches!(error.kind(), TimedOut | NotFound | PermissionDenied)
            || matches!(
                error.raw_os_error(),
                Some(
                    libc::ESHUTDOWN
                        | libc::ENODEV
                        | libc::EPROTO
                        | libc::EIO
                        | libc::ENXIO
                        | libc::EBUSY
                )
            )
    }
}

/// Returns the connected camera and its stage.
pub fn find() -> Option<(Stage, Device)> {
    pick(stages(), |_| false)
}

/// Like [`find`], ignoring devices that have been sent a reboot request.
fn find_next(reboots: &Reboots) -> Option<(Stage, Device)> {
    let now = Instant::now();
    pick(stages(), |device| reboots.sent(device, now))
}

/// Returns every sysfs entry that looks like the camera.
fn stages() -> Vec<(Stage, Device)> {
    let devices = usbfs::devices(VENDOR).into_iter();
    devices.filter_map(|device| Some((stage(&device)?, device))).collect()
}

/// Returns whether `device` is still listed in sysfs.
fn listed(device: &Device) -> bool {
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

// ---------------------------------------------------------------------------
// Moving between stages
// ---------------------------------------------------------------------------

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
    fn note(&mut self, device: &Device, now: Instant) -> bool {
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

    let handle = usbfs::open(device)?;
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
    let pipe = usbfs::open(bootloader)?.claim_bulk(0)?;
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

    let pipe = usbfs::open(rom)?.claim_bulk(0)?;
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

/// How long a newly enumerated device is allowed to fail in transient ways.
///
/// A device that has just appeared can reject transfers (`ESHUTDOWN`), and
/// for an unprivileged user udev has not yet applied the access rule to its
/// node (`EACCES`).
const GRACE: Duration = Duration::from_secs(5);
const RETRY_PAUSE: Duration = Duration::from_millis(100);
const POLL_PAUSE: Duration = Duration::from_millis(50);

/// Calls `attempt` until it succeeds, fails with a non-transient error, or
/// `patience` runs out. `worth_it` is checked before each retry and stops
/// the loop when it returns false. The last error is returned unchanged.
fn retrying<T>(
    patience: Duration,
    mut worth_it: impl FnMut() -> bool,
    mut attempt: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    let deadline = Instant::now() + patience;
    loop {
        match attempt() {
            Err(error)
                if error.transient()
                    && Instant::now() < deadline
                    && worth_it() =>
            {
                std::thread::sleep(RETRY_PAUSE);
            }
            done => return done,
        }
    }
}

/// Prints a timestamped line to stderr if `C1_CONTROLLER_TRACE` is set.
/// `what` is only evaluated when tracing is on.
fn trace(what: impl FnOnce() -> String) {
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    let start = START.get_or_init(|| {
        std::env::var_os("C1_CONTROLLER_TRACE").map(|_| Instant::now())
    });
    if let Some(start) = start {
        eprintln!(
            "c1-controller: [{:8.3}] {}",
            start.elapsed().as_secs_f32(),
            what()
        );
    }
}

/// Fault injection for tests.
#[cfg(test)]
pub mod faults {
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::Error;

    /// The number of upcoming attempts to connect to the firmware that fail
    /// with `ESHUTDOWN`.
    pub static REFUSED_CONNECTIONS: AtomicU32 = AtomicU32::new(0);
    /// The number of upcoming firmware starts reported as stalled.
    pub static STALLED_STARTS: AtomicU32 = AtomicU32::new(0);

    /// Decrements `counter` if it is non-zero and returns whether it was.
    fn take(counter: &AtomicU32) -> bool {
        counter
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }

    pub fn stalled_start() -> bool {
        take(&STALLED_STARTS)
    }

    pub fn connection() -> Result<(), Error> {
        if take(&REFUSED_CONNECTIONS) {
            Err(Error::Usb(io::Error::from_raw_os_error(libc::ESHUTDOWN)))
        } else {
            Ok(())
        }
    }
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

// ---------------------------------------------------------------------------
// Running firmware
// ---------------------------------------------------------------------------

/// Logged by the firmware when its camera subsystem has started, normally
/// about 0.3 s after the pipeline starts.
const CAMERA_STARTED: &str = "Starting Guzzi command handling";
/// How long [`Session::start`] waits for `CAMERA_STARTED`.
const STARTED_WITHIN: Duration = Duration::from_secs(3);
/// Logged by the firmware when a host starts a UVC stream.
const STREAM_STARTED: &str = "UvcDevice_Start";
/// Delays after `STREAM_STARTED` at which the settings are re-sent. The
/// sensor ignores commands until it has started, which takes a variable
/// time, so they are sent twice. The delays are c1-tune's.
const RESEND_AFTER: [Duration; 2] =
    [Duration::from_millis(800), Duration::from_millis(2500)];
/// Log lines kept for [`Session::take_log`] before the oldest is dropped.
const MAX_LOG: usize = 64;

/// A connection to running firmware with a webcam pipeline started.
pub struct Session {
    link: Link,
    /// Stream number for RPC requests and replies.
    rpc: u32,
    /// Stream number for camera control messages.
    control: u32,
    /// The settings most recently requested.
    settings: Settings,
    resend: Resend,
    log: VecDeque<String>,
}

impl Session {
    /// Connects to newly loaded firmware and starts the webcam pipeline with
    /// `settings`.
    ///
    /// The firmware image must have been patched to advertise the same
    /// output size (see `depthai::patch_frame_sizes`). The firmware's
    /// watchdog reboots it unless [`Session::idle`] is called at least
    /// twice a second from here on.
    pub fn start(
        firmware: &Device,
        settings: &Settings,
    ) -> Result<Self, Error> {
        // Newly started firmware can reject its first transfers. Retry
        // while it is still on the bus.
        let connect = || {
            #[cfg(test)]
            faults::connection()?;
            let pipe = usbfs::open(firmware)?.claim_bulk(0)?;
            let mut link = Link::connect(pipe, Duration::from_secs(3))?;
            link.open_watchdog(128)?;
            let rpc = link.open_stream("__rpc_main", 5 << 20)?;
            let control = link.open_stream("control", 5 << 20)?;
            Ok((link, rpc, control))
        };
        let (link, rpc, control) =
            retrying(GRACE, || listed(firmware), connect)
                .map_err(|error| Error::Connect(Box::new(error)))?;
        let mut session = Self {
            link,
            rpc,
            control,
            settings: *settings,
            resend: Resend::default(),
            log: VecDeque::new(),
        };

        let camera =
            pipeline::Camera::opal(control::initial(settings), settings.size());
        session
            .request(pipeline::schema_request(&camera), "setPipelineSchema")?;
        // The reply is msgpack `[1, 2, 1, [built, message]]`: bytes 4 and 5
        // are the inner array header and the boolean `true`.
        let built = session.call("buildPipeline", Vec::new())?;
        if built.get(4..6) != Some(&[0x92, 0xc3]) {
            return Err(refusal(
                "buildPipeline",
                built.get(6..).unwrap_or_default(),
            ));
        }
        session.call("startPipeline", Vec::new())?;

        // A successful reply does not mean the camera subsystem started.
        let asked = Instant::now();
        let mut started = false;
        while !started && asked.elapsed() < STARTED_WITHIN {
            session.link.idle(POLL_PAUSE)?;
            started = session.collect_log(Instant::now());
        }
        #[cfg(test)]
        let started = started && !faults::stalled_start();
        trace(|| {
            format!(
                "camera subsystem started: {started}, after {:.2} s",
                asked.elapsed().as_secs_f32()
            )
        });
        if !started {
            return Err(Error::Stalled);
        }
        Ok(session)
    }

    /// Returns the settings most recently requested.
    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Applies new focus and white balance settings, sending a control
    /// message for each group that changed.
    ///
    /// The firmware drops control messages unless a host is streaming
    /// video. The session keeps the settings and re-sends them when a stream
    /// starts (see [`Session::idle`]).
    pub fn set(&mut self, settings: &Settings) -> Result<(), Error> {
        let old = std::mem::replace(&mut self.settings, *settings);
        if (old.auto_focus, old.lens_position)
            != (settings.auto_focus, settings.lens_position)
        {
            self.send(&control::focus(settings))?;
        }
        if (old.auto_white_balance, old.white_balance)
            != (settings.auto_white_balance, settings.white_balance)
        {
            self.send(&control::white_balance(settings))?;
        }
        Ok(())
    }

    /// Services the firmware for `duration`: feeds its watchdog, answers
    /// its requests, and re-sends the settings after a stream has started.
    pub fn idle(&mut self, duration: Duration) -> Result<(), Error> {
        self.link.idle(duration)?;
        let now = Instant::now();
        self.collect_log(now);
        while self.resend.due(now) {
            self.send(&control::all(&self.settings))?;
        }
        Ok(())
    }

    /// Returns the oldest unread line of the firmware's log.
    pub fn take_log(&mut self) -> Option<String> {
        self.log.pop_front()
    }

    /// Moves new log lines from the link into `self.log`, scheduling a
    /// re-send if a stream started. Returns whether `CAMERA_STARTED` was
    /// among them.
    fn collect_log(&mut self, now: Instant) -> bool {
        let mut started = false;
        while let Some(line) = self.link.take_log() {
            started |= line.contains(CAMERA_STARTED);
            if line.contains(STREAM_STARTED) {
                self.resend.video_started(now);
            }
            if self.log.len() == MAX_LOG {
                self.log.pop_front();
            }
            self.log.push_back(line);
        }
        started
    }

    /// Calls the firmware function `name` and returns the msgpack reply.
    fn call(
        &mut self,
        name: &'static str,
        arguments: Vec<Value>,
    ) -> Result<Vec<u8>, Error> {
        self.request(rpc::request(name, arguments), name)
    }

    /// Sends an encoded RPC request and returns the reply. `name` is only
    /// used in the error.
    fn request(
        &mut self,
        request: Vec<u8>,
        name: &'static str,
    ) -> Result<Vec<u8>, Error> {
        self.link.write(self.rpc, &request, Duration::from_secs(3))?;
        let reply = self.link.read(self.rpc, Duration::from_secs(15))?;
        if !rpc::succeeded(&reply) {
            return Err(refusal(name, reply.get(4..).unwrap_or_default()));
        }
        Ok(reply)
    }

    fn send(&mut self, message: &[u8]) -> Result<(), Error> {
        Ok(self.link.write(self.control, message, Duration::from_secs(2))?)
    }
}

/// The times at which the settings are due to be re-sent.
#[derive(Default)]
struct Resend([Option<Instant>; 2]);

impl Resend {
    /// Schedules a re-send at each of `RESEND_AFTER`, replacing any that
    /// were pending.
    fn video_started(&mut self, now: Instant) {
        self.0 = RESEND_AFTER.map(|delay| Some(now + delay));
    }

    /// Returns whether a re-send is due, and clears it.
    fn due(&mut self, now: Instant) -> bool {
        let due =
            self.0.iter_mut().find(|time| time.is_some_and(|time| now >= time));
        due.map(|time| *time = None).is_some()
    }
}

/// Builds an error from an RPC reply, including any text in it.
fn refusal(call: &'static str, reply: &[u8]) -> Error {
    let text: String = reply
        .iter()
        .filter(|byte| byte.is_ascii_graphic() || **byte == b' ')
        .map(|&byte| char::from(byte))
        .collect();
    Error::Refused { call, text }
}

// ---------------------------------------------------------------------------
// Returning to the factory app
// ---------------------------------------------------------------------------

/// How long the factory app has to stay on the bus to count as restored.
const SETTLED: Duration = Duration::from_secs(3);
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
    let node =
        uvc::discover().into_iter().find(|(name, _)| name.contains(VIDEO_NAME));
    // Starting a stream fails with `EBUSY` if another application is
    // already streaming, which serves the same purpose.
    let stream = node.and_then(|(_, path)| uvc::stream(&path).ok());
    if let Some(stream) = &stream {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !stream.wait(0).unwrap_or(false)
            && Instant::now() < deadline
            && service(POLL_PAUSE)
        {}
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

#[cfg(test)]
mod tests;
