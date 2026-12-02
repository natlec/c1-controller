//! The [`Camera`] backend for the Opal C1.
//!
//! With its factory firmware the C1 is a UVC webcam that rejects focus and
//! white balance changes. This backend passes through its UVC controls and
//! adds an "unlock" switch that loads DepthAI firmware into the camera's
//! RAM, after which focus, white balance and output size can be set.
//! Locking it again, quitting, or power-cycling the camera restores the
//! factory behaviour.
//!
//! All access to the camera's vendor USB interface happens on a worker
//! thread ([`work`]): loading firmware takes seconds, and running firmware
//! has to be serviced several times a second. [`C1Camera`] runs on the UI
//! thread. It sends [`Command`]s to the worker and reads the worker's state
//! from [`Shared`].

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::gio::prelude::*;

use super::uvc::{self, UvcCamera};
use super::{Action, Camera, Control, Error, Group, Prompt};
use crate::error::chain;
use crate::firmware;
use crate::linux::usb::Device;
use crate::linux::v4l2;
use crate::opal::{self, NotRestored, Reboots, Session, image};
use crate::settings::{SIZES, Settings, WHITE_BALANCE_MAX, WHITE_BALANCE_MIN};

pub const NAME: &str = "Opal C1";

// Control IDs for the controls this backend adds. V4L2 control IDs, which
// the UVC controls keep, start at 0x00980000.
const UNLOCK: u32 = 1;
const AUTO_FOCUS: u32 = 2;
const LENS_POSITION: u32 = 3;
const AUTO_WHITE_BALANCE: u32 = 4;
const WHITE_BALANCE: u32 = 5;
/// Not listed by `controls()`. Set through the download [`Prompt`] when the
/// user accepts it.
const DOWNLOAD_AND_UNLOCK: u32 = 6;
const RESOLUTION: u32 = 7;

// Status lines shown in place of the preview while the camera is busy.
const STARTING: &str = "Starting the camera…";
const DOWNLOADING: &str = "Downloading the camera firmware…";
const RETURNING: &str = "Returning the camera to its factory mode…";

const SLOW_LINK: &str = "The camera is on a USB 2 connection, which is too slow for smooth video. Try a USB 3 port or cable.";
/// Link speed of USB 3.0, in Mbit/s.
const USB3: u32 = 5000;

/// How many consecutive times a session that fails is restarted before the
/// failure is reported.
const REVIVALS: u32 = 2;
/// A session that lasts this long resets the `REVIVALS` count.
const STEADY_AFTER: Duration = Duration::from_secs(60);
/// How many times the firmware is loaded when it starts stalled (see
/// `opal::Error::Stalled`).
const START_ATTEMPTS: u32 = 3;
/// How often the worker checks for commands while servicing a session.
const COMMAND_POLL: Duration = Duration::from_millis(50);

/// Returns whether a C1 is connected, in any boot stage.
pub fn present() -> bool {
    opal::find().is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// Running the factory app. Focus and white balance are unavailable.
    Factory,
    /// Changing stage. There is no video device. The string is shown to the
    /// user.
    Busy(&'static str),
    /// Running the firmware with a session attached.
    Unlocked,
}

/// State written by the worker and read by [`C1Camera`].
struct Shared {
    state: State,
    /// An error to show the user. Cleared by `take_error`.
    error: Option<String>,
}

enum Command {
    Unlock {
        settings: Settings,
        /// Whether the user has agreed to download the firmware if it is
        /// not installed.
        download: bool,
    },
    /// Apply new focus and white balance settings.
    Set(Settings),
    /// Reload the firmware with new settings. Needed for the output size,
    /// which the firmware fixes at start-up.
    Restart(Settings),
    Lock,
}

pub struct C1Camera {
    /// The camera's UVC controls. `None` while it has no video device.
    uvc: Option<UvcCamera>,
    node: Option<PathBuf>,
    settings: Settings,
    settings_path: Option<PathBuf>,
    /// Whether `settings` has changed since it was last saved.
    unsaved: bool,
    shared: Arc<Mutex<Shared>>,
    /// The worker's state as of the last `poll`.
    seen: State,
    /// A prompt waiting for `take_prompt`.
    prompt: Option<Prompt>,
    /// Cancelled on drop, to abort a firmware download and to tell the
    /// worker not to wait for the camera to settle.
    cancel: gio::Cancellable,
    /// `None` only during drop.
    commands: Option<Sender<Command>>,
    worker: Option<JoinHandle<()>>,
}

impl C1Camera {
    pub fn open() -> io::Result<Self> {
        let settings_path = Settings::path();
        let settings =
            settings_path.as_deref().map(Settings::load).unwrap_or_default();
        let shared =
            Arc::new(Mutex::new(Shared { state: State::Factory, error: None }));
        let (commands, inbox) = mpsc::channel();
        let cancel = gio::Cancellable::new();
        let worker = std::thread::Builder::new().name("c1".into()).spawn({
            let (shared, cancel) = (shared.clone(), cancel.clone());
            move || work(&inbox, &shared, &cancel)
        })?;
        let mut camera = Self {
            uvc: None,
            node: None,
            settings,
            settings_path,
            unsaved: false,
            shared,
            seen: State::Factory,
            prompt: None,
            cancel,
            commands: Some(commands),
            worker: Some(worker),
        };
        camera.poll();
        Ok(camera)
    }

    /// Starts unlocking without user action. Used when the application
    /// opens the camera.
    ///
    /// If the firmware is not installed this queues the download prompt
    /// instead (see [`Camera::take_prompt`]).
    pub fn unlock_at_once(&mut self) {
        // On failure the camera stays in factory mode, which needs no
        // handling here.
        let _ = self.set(UNLOCK, 1);
    }

    /// Sends `command` to the worker. Fails only if the worker has exited.
    fn send(&self, command: Command) -> Result<(), Error> {
        let commands = self.commands.as_ref().ok_or(Error::Unavailable)?;
        commands.send(command).map_err(|_| Error::Unavailable)
    }

    /// Marks the camera busy and tells the worker to unlock it.
    fn unlock(&mut self, download: bool) -> Result<(), Error> {
        self.close_video();
        lock(&self.shared).state = State::Busy(STARTING);
        self.send(Command::Unlock { settings: self.settings, download })
    }

    /// Closes the UVC device. Done before the camera re-enumerates so that
    /// no file descriptor is left open on the old device.
    fn close_video(&mut self) {
        self.uvc = None;
        self.node = None;
    }

    /// Writes `settings` to disk if it has changed.
    fn save(&mut self) {
        if !std::mem::take(&mut self.unsaved) {
            return;
        }
        if let Some(path) = &self.settings_path {
            // A failed save only loses a preference. It is not worth an
            // error dialog.
            let _ = self.settings.save(path);
        }
    }

    /// The controls this backend adds to the UVC ones.
    fn own_controls(&self) -> Vec<Control> {
        let unlocked = self.seen == State::Unlocked;
        let busy = matches!(self.seen, State::Busy(_));
        let mut controls = vec![
            Control::toggle(
                UNLOCK,
                "Unlock Focus and White Balance",
                Group::Firmware,
                self.seen != State::Factory,
            )
            .enabled_if(!busy),
        ];
        // The remaining controls only work with the firmware running.
        if !unlocked {
            return controls;
        }
        let s = &self.settings;
        let defaults = Settings::default();
        let size_label = |(width, height): (u16, u16)| {
            let suffix = if height == 2160 { " (4K)" } else { "" };
            (i64::from(height), format!("{width} × {height}{suffix}"))
        };
        let white_balance_range =
            (WHITE_BALANCE_MIN.into(), WHITE_BALANCE_MAX.into(), 100);
        controls.extend([
            Control::choice(
                RESOLUTION,
                "Output Resolution",
                Group::Firmware,
                SIZES.map(size_label).to_vec(),
                s.resolution.into(),
            )
            .with_default(defaults.resolution),
            Control::toggle(
                AUTO_FOCUS,
                "Autofocus",
                Group::Focus,
                s.auto_focus,
            )
            .with_default(defaults.auto_focus),
            Control::range(
                LENS_POSITION,
                "Focus Distance",
                Group::Focus,
                (0, 255, 1),
                s.lens_position.into(),
            )
            .with_default(defaults.lens_position)
            .enabled_if(!s.auto_focus),
            Control::toggle(
                AUTO_WHITE_BALANCE,
                "Automatic White Balance",
                Group::WhiteBalance,
                s.auto_white_balance,
            )
            .with_default(defaults.auto_white_balance),
            Control::range(
                WHITE_BALANCE,
                "Colour Temperature",
                Group::WhiteBalance,
                white_balance_range,
                s.white_balance.into(),
            )
            .with_default(defaults.white_balance)
            .enabled_if(!s.auto_white_balance),
        ]);
        controls
    }
}

impl Camera for C1Camera {
    fn controls(&mut self) -> Result<Vec<Control>, Error> {
        self.poll();
        // The UVC device also lists focus and white balance controls, but
        // neither firmware accepts changes through them. Drop them in favour
        // of this backend's own.
        let replaced = |control: &Control| {
            matches!(control.group, Group::Focus | Group::WhiteBalance)
        };
        let mut controls: Vec<Control> =
            match self.uvc.as_mut().map(Camera::controls) {
                Some(Ok(controls)) => controls
                    .into_iter()
                    .filter(|control| !replaced(control))
                    .collect(),
                // The UVC device disappears while the camera changes stage.
                Some(Err(_)) | None => Vec::new(),
            };
        // The firmware rejects gain changes while exposure is automatic,
        // but does not flag the control as inactive.
        let automatic = |c: &Control| {
            c.id == uvc::EXPOSURE_MODE && c.value == uvc::EXPOSURE_AUTOMATIC
        };
        if controls.iter().any(automatic) {
            controls
                .iter_mut()
                .filter(|c| c.id == uvc::GAIN)
                .for_each(|c| c.enabled = false);
        }
        controls.extend(self.own_controls());
        Ok(controls)
    }

    fn set(&mut self, id: u32, value: i64) -> Result<(), Error> {
        match id {
            UNLOCK => match (value != 0, self.seen) {
                // Without access to the USB device the unlock would fail
                // a few seconds in. Tell the user how to get it instead.
                (true, State::Factory) if opal::udev::missing() => {
                    self.prompt = Some(access_prompt());
                    Ok(())
                }
                (true, State::Factory) => match firmware::path() {
                    // Downloading needs the user's consent first.
                    Some(path) if !firmware::installed(&path) => {
                        self.prompt = Some(download_prompt(&path));
                        Ok(())
                    }
                    _ => self.unlock(false),
                },
                (false, State::Unlocked) => self.send(Command::Lock),
                // Already in the requested state, or busy.
                _ => Ok(()),
            },
            DOWNLOAD_AND_UNLOCK => match self.seen {
                State::Factory => self.unlock(true),
                _ => Ok(()),
            },
            AUTO_FOCUS | LENS_POSITION | AUTO_WHITE_BALANCE | WHITE_BALANCE => {
                match id {
                    AUTO_FOCUS => self.settings.auto_focus = value != 0,
                    LENS_POSITION => {
                        self.settings.lens_position = u8::try_from(value)
                            .map_err(|_| Error::OutOfRange)?;
                    }
                    AUTO_WHITE_BALANCE => {
                        self.settings.auto_white_balance = value != 0
                    }
                    _ => {
                        self.settings.white_balance = u16::try_from(value)
                            .map_err(|_| Error::OutOfRange)?
                    }
                }
                self.unsaved = true;
                self.send(Command::Set(self.settings))
            }
            RESOLUTION => {
                let height =
                    u16::try_from(value).map_err(|_| Error::OutOfRange)?;
                if !SIZES.iter().any(|size| size.1 == height) {
                    return Err(Error::OutOfRange);
                }
                if height == self.settings.resolution {
                    return Ok(());
                }
                self.settings.resolution = height;
                self.unsaved = true;
                if self.seen != State::Unlocked {
                    // Takes effect at the next unlock.
                    return Ok(());
                }
                self.close_video();
                lock(&self.shared).state = State::Busy(STARTING);
                self.send(Command::Restart(self.settings))
            }
            _ => match &mut self.uvc {
                Some(uvc) => uvc.set(id, value),
                None => Err(Error::Unavailable),
            },
        }
    }

    fn video_device(&self) -> Option<&Path> {
        self.node.as_deref()
    }

    fn poll(&mut self) -> bool {
        // Settings are saved here, not in `set`, so that dragging a slider
        // does not write the file on every step.
        self.save();
        let state = lock(&self.shared).state;
        let mut changed = state != self.seen;
        self.seen = state;
        if matches!(state, State::Busy(_)) {
            changed |= self.uvc.is_some();
            self.close_video();
        } else if self.uvc.is_none() {
            // The video device appears shortly after the USB device does,
            // so this can take a few polls to succeed.
            let node = v4l2::capture_devices()
                .into_iter()
                .find(|(name, _)| name.contains(opal::VIDEO_NAME));
            if let Some((uvc, path)) = node.and_then(|(_, path)| {
                Some((UvcCamera::open(&path).ok()?, path))
            }) {
                self.uvc = Some(uvc);
                self.node = Some(path);
                changed = true;
            }
        }
        changed
    }

    fn status(&self) -> Option<String> {
        match self.seen {
            State::Busy(text) => Some(text.into()),
            State::Factory | State::Unlocked => None,
        }
    }

    fn take_error(&mut self) -> Option<String> {
        lock(&self.shared).error.take()
    }

    fn take_prompt(&mut self) -> Option<Prompt> {
        self.prompt.take()
    }
}

impl Drop for C1Camera {
    fn drop(&mut self) {
        self.save();
        // Dropping the sender tells the worker to hand the camera back.
        // Join it so the process cannot exit with the firmware still
        // running.
        self.cancel.cancel();
        self.commands = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn download_prompt(path: &Path) -> Prompt {
    let directory = path.parent().unwrap_or(path).display();
    Prompt {
        heading: "Download Camera Firmware?".into(),
        body: format!(
            "Focus and white balance need different firmware, which the camera runs from memory \
             until it is locked again or unplugged. Nothing on the camera is overwritten.\n\n\
             The firmware is an 8 MB download from its maker, Luxonis ({}). It is checked \
             before use and kept in {directory}.",
            firmware::ARCHIVE_HOST
        ),
        accept: "_Download".into(),
        action: Action::Set { id: DOWNLOAD_AND_UNLOCK, value: 1 },
    }
}

fn access_prompt() -> Prompt {
    Prompt {
        heading: "Set Up Camera Access".into(),
        body: "Focus and white balance are unlocked over the camera's USB connection, which \
               Linux keeps closed to applications until a rule allows it. This is needed once.\n\n\
               Run this command in a terminal, then switch the unlock on again:"
            .into(),
        accept: "_Copy Command".into(),
        action: Action::Copy(opal::udev::install_command()),
    }
}

/// Locks `shared`, ignoring poisoning: the state is plain data that stays
/// valid if a thread panicked while holding the lock.
fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reports `message` to the user and to stderr. Toasts disappear after a
/// few seconds; stderr ends up in the terminal or the journal.
fn report(shared: &Mutex<Shared>, message: String) {
    eprintln!("c1-controller: {message}");
    lock(shared).error = Some(message);
}

// ---------------------------------------------------------------------------
// Worker thread
// ---------------------------------------------------------------------------

/// Why the camera could not be unlocked, or did not stay unlocked.
#[derive(Debug, thiserror::Error)]
enum UnlockError {
    #[error("there is no home directory to keep the firmware in")]
    NoDataDirectory,
    #[error("the firmware download failed")]
    Download(#[source] firmware::Error),
    #[error("the firmware file {} cannot be used", path.display())]
    File {
        path: PathBuf,
        #[source]
        source: firmware::Error,
    },
    #[error("no permission to use its USB channel")]
    Permission,
    #[error("loading the firmware failed")]
    Load(#[source] opal::Error),
    #[error(transparent)]
    Start(opal::Error),
    #[error("it stopped answering")]
    Lost(#[source] opal::Error),
}

/// How a session ended.
enum Ended {
    /// The user locked the camera.
    Locked,
    /// The [`C1Camera`] was dropped.
    Closed,
    /// The firmware has to be reloaded with these settings.
    Restart(Settings),
    /// The session failed. Carries the settings it had.
    Lost(opal::Error, Settings),
}

/// The worker thread's main loop. Returns when the [`C1Camera`] is dropped.
fn work(
    commands: &Receiver<Command>,
    shared: &Mutex<Shared>,
    cancel: &gio::Cancellable,
) {
    // Lives as long as the thread, so that every reboot request this
    // backend makes is on one record.
    let mut reboots = Reboots::new();
    loop {
        // In factory mode there is nothing to do until an unlock is
        // requested.
        let (settings, download) = match commands.recv() {
            Ok(Command::Unlock { settings, download }) => (settings, download),
            Ok(_) => continue,
            Err(_) => return,
        };
        let ended =
            run(commands, shared, cancel, &mut reboots, settings, download);

        // Whatever happened, do not leave the firmware running.
        if matches!(ended, Ok(Ended::Closed)) || cancel.is_cancelled() {
            opal::leave_firmware(&mut reboots);
            return;
        }
        lock(shared).state = State::Busy(RETURNING);
        // Report a failure now. Restoring the factory app takes another 17
        // seconds or more.
        if let Err(error) = &ended {
            let error = chain(error);
            report(shared, format!("Couldn't unlock the camera: {error}"));
        }
        if !restore(shared, cancel, &mut reboots) {
            return;
        }
    }
}

/// Keeps the camera unlocked until it is locked, the [`C1Camera`] is
/// dropped, or it fails: loads the firmware, runs a session, and repeats
/// when the session asks for a restart or is lost.
fn run(
    commands: &Receiver<Command>,
    shared: &Mutex<Shared>,
    cancel: &gio::Cancellable,
    reboots: &mut Reboots,
    mut settings: Settings,
    download: bool,
) -> Result<Ended, UnlockError> {
    let mut revivals = 0;
    loop {
        lock(shared).state = State::Busy(STARTING);
        let began = Instant::now();
        let image = firmware_image(shared, download, cancel, settings.size())?;
        match unlocked(commands, shared, reboots, settings, &image)? {
            // `unlocked` has already handed the camera back.
            Ended::Restart(changed) if !cancel.is_cancelled() => {
                settings = changed
            }
            // The firmware can reboot on its own. Reload it with the same
            // settings, unless that keeps happening.
            Ended::Lost(error, last) => {
                if began.elapsed() >= STEADY_AFTER {
                    revivals = 0;
                }
                if revivals == REVIVALS || cancel.is_cancelled() {
                    return Err(UnlockError::Lost(error));
                }
                revivals += 1;
                eprintln!(
                    "c1-controller: the camera stopped answering ({}); starting it again",
                    chain(&error)
                );
                settings = last;
            }
            ended => return Ok(ended),
        }
    }
}

/// Waits for the camera to return to its factory app and updates `shared`.
/// Returns false if the [`C1Camera`] was dropped meanwhile.
///
/// The state stays `Busy` until the factory app has been up for a few
/// seconds, so the camera cannot be unlocked again while it is starting.
fn restore(
    shared: &Mutex<Shared>,
    cancel: &gio::Cancellable,
    reboots: &mut Reboots,
) -> bool {
    let closing = || cancel.is_cancelled();
    let mut restored = opal::restore_factory_unless(reboots, closing);
    if restored == Err(NotRestored::Restarting) && !closing() {
        // The firmware was rebooted at a bad moment (see
        // `opal::hand_back`). Load it once more and hand it back properly.
        if let Ok(image) =
            firmware_image(shared, false, cancel, Settings::default().size())
        {
            lock(shared).state = State::Busy(RETURNING);
            restored = opal::repair(reboots, &image);
        }
    }
    if closing() {
        return false;
    }
    const REPLUG: &str = "Unplug it and plug it back in.";
    match restored {
        Ok(_) => {}
        Err(NotRestored::Restarting) => {
            report(shared, format!("The camera keeps restarting. {REPLUG}"))
        }
        Err(_) => report(
            shared,
            format!("The camera didn't return to its factory mode. {REPLUG}"),
        ),
    }
    lock(shared).state = State::Factory;
    true
}

/// Builds the boot image for an output size of `size`.
///
/// If the firmware file is missing or invalid and `download` is set, it is
/// downloaded first.
fn firmware_image(
    shared: &Mutex<Shared>,
    download: bool,
    cancel: &gio::Cancellable,
    size: (u16, u16),
) -> Result<Vec<u8>, UnlockError> {
    use firmware::Error::{Missing, WrongBuild};

    let path = firmware::path().ok_or(UnlockError::NoDataDirectory)?;
    let mut loaded = firmware::load(&path);
    if download && matches!(loaded, Err(Missing | WrongBuild)) {
        lock(shared).state = State::Busy(DOWNLOADING);
        firmware::download(&path, cancel).map_err(UnlockError::Download)?;
        lock(shared).state = State::Busy(STARTING);
        loaded = firmware::load(&path);
    }
    let mut firmware =
        loaded.map_err(|source| UnlockError::File { path, source })?;
    image::patch_frame_sizes(&mut firmware, size);
    Ok(image::boot_image(&firmware))
}

/// Loads the firmware, runs a session until it ends, and hands the camera
/// back.
fn unlocked(
    commands: &Receiver<Command>,
    shared: &Mutex<Shared>,
    reboots: &mut Reboots,
    settings: Settings,
    image: &[u8],
) -> Result<Ended, UnlockError> {
    let (device, mut session) = start(reboots, image, &settings)?;
    lock(shared).state = State::Unlocked;
    if device.speed < USB3 {
        report(shared, SLOW_LINK.into());
    }
    let ended = service(commands, &mut session);
    match &ended {
        // The firmware has restarted by itself, so there is nothing to
        // hand back, and a reboot request now could reach it part-way
        // through (see `opal::Reboots`).
        Err(error) if error.disconnected() => reboots.gone(&device),
        // Otherwise hand back with a stream running, however the session
        // ended (see `opal::hand_back`).
        _ => opal::hand_back(reboots, &device, Some(&mut session)),
    }
    Ok(ended.unwrap_or_else(|error| Ended::Lost(error, session.settings())))
}

/// Loads the firmware and starts a session, reloading if the firmware
/// starts stalled.
fn start(
    reboots: &mut Reboots,
    image: &[u8],
    settings: &Settings,
) -> Result<(Device, Session), UnlockError> {
    let mut attempt = 1;
    loop {
        let device = opal::load_firmware(reboots, image).map_err(|error| {
            if error.permission_denied() {
                UnlockError::Permission
            } else {
                UnlockError::Load(error)
            }
        })?;
        match Session::start(&device, settings) {
            Ok(session) => return Ok((device, session)),
            Err(error @ opal::Error::Stalled) if attempt < START_ATTEMPTS => {
                eprintln!(
                    "c1-controller: {error} (attempt {attempt}); loading it again"
                );
                attempt += 1;
                // `load_firmware` intercepts the bootloader, so the factory
                // app does not start in between.
                let _ = opal::reboot_to_bootloader(reboots, &device);
            }
            Err(error) => return Err(UnlockError::Start(error)),
        }
    }
}

/// Services `session` and applies commands to it until one ends it.
fn service(
    commands: &Receiver<Command>,
    session: &mut Session,
) -> Result<Ended, opal::Error> {
    loop {
        session.idle(COMMAND_POLL)?;
        // Nothing reads the firmware's log outside tests.
        while session.take_log().is_some() {}
        // Dragging a slider queues many `Set` commands. Only the last
        // matters.
        let mut newest = None;
        loop {
            match commands.try_recv() {
                Ok(Command::Set(settings)) => newest = Some(settings),
                Ok(Command::Restart(settings)) => {
                    return Ok(Ended::Restart(settings));
                }
                Ok(Command::Lock) => return Ok(Ended::Locked),
                // Already unlocked.
                Ok(Command::Unlock { .. }) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(Ended::Closed),
            }
        }
        if let Some(settings) = newest {
            session.set(&settings)?;
        }
    }
}

#[cfg(test)]
mod tests;
