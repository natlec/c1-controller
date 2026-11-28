//! The Opal C1 as the window sees it.
//!
//! Out of the box the camera is a plain webcam whose firmware ignores focus
//! and white balance. This backend shows its ordinary webcam controls and
//! adds a switch that loads the DepthAI firmware into the camera's memory,
//! after which focus and white balance work. Switching it off, closing the
//! app or unplugging the camera brings the factory behaviour back.
//!
//! Everything that talks to the camera's private USB channel runs on a
//! worker thread, because loading firmware takes seconds and the running
//! firmware needs constant attention.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::opal::{self, NotRestored, Session};
use super::uvc::{self, UvcCamera};
use super::{Camera, Control, Group, Kind, Prompt, depthai};
use crate::firmware;
use crate::settings::{SIZES, Settings, WHITE_BALANCE_MAX, WHITE_BALANCE_MIN};
use gtk::gio;
use gtk::gio::prelude::*;

pub const NAME: &str = "Opal C1";

// Control identifiers. The webcam controls passed through from the kernel
// have identifiers far above these.
const UNLOCK: u32 = 1;
const AUTO_FOCUS: u32 = 2;
const LENS_POSITION: u32 = 3;
const AUTO_WHITE_BALANCE: u32 = 4;
const WHITE_BALANCE: u32 = 5;
/// Not a control that is shown: set when the user agrees to the download.
const DOWNLOAD_AND_UNLOCK: u32 = 6;
const RESOLUTION: u32 = 7;

/// Whether a C1 is connected, in any of its boot stages.
pub fn present() -> bool {
    opal::find().is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// A plain webcam; focus and white balance are locked.
    Factory,
    /// Between stages, with a line for the user. There is no video.
    Busy(&'static str),
    /// Running the firmware, with focus and white balance adjustable.
    Unlocked,
}

/// What the worker tells the window.
struct Shared {
    state: State,
    /// Why the last attempt failed, until the window has shown it.
    error: Option<String>,
}

enum Command {
    Unlock {
        settings: Settings,
        /// Whether the user agreed to fetch the firmware if it is missing.
        download: bool,
    },
    Set(Settings),
    /// Start the firmware again, for a setting it only reads at the start.
    Restart(Settings),
    Lock,
}

pub struct C1Camera {
    /// The camera's ordinary webcam side, while it has one.
    uvc: Option<UvcCamera>,
    node: Option<PathBuf>,
    settings: Settings,
    settings_path: Option<PathBuf>,
    shared: Arc<Mutex<Shared>>,
    /// The state the window was last told about.
    seen: State,
    /// A question waiting for the window to ask it.
    prompt: Option<Prompt>,
    /// Stops a download when the camera is let go of.
    cancel: gio::Cancellable,
    commands: Option<Sender<Command>>,
    worker: Option<JoinHandle<()>>,
}

impl C1Camera {
    pub fn open() -> io::Result<Self> {
        let settings_path = Settings::path();
        let settings = settings_path.as_deref().map(Settings::load).unwrap_or_default();
        let shared = Arc::new(Mutex::new(Shared {
            state: State::Factory,
            error: None,
        }));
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

    /// Begin unlocking without waiting to be asked, as when the app starts.
    /// If the firmware has to be downloaded first, the question is still
    /// put to the user (see [`Camera::take_prompt`]).
    pub fn unlock_at_once(&mut self) {
        // A camera that cannot be unlocked just now stays a plain webcam.
        let _ = self.set(UNLOCK, 1);
    }

    fn send(&self, command: Command) -> io::Result<()> {
        let gone = || io::Error::from_raw_os_error(libc::ENODEV);
        self.commands
            .as_ref()
            .ok_or_else(gone)?
            .send(command)
            .map_err(|_| gone())
    }

    fn unlock(&mut self, download: bool) -> io::Result<()> {
        // Let go of the webcam side before it disappears.
        self.uvc = None;
        self.node = None;
        lock(&self.shared).state = State::Busy(STARTING);
        self.send(Command::Unlock {
            settings: self.settings,
            download,
        })
    }

    fn save(&self) {
        if let Some(path) = &self.settings_path {
            // Losing a setting is not worth interrupting the user for.
            let _ = self.settings.save(path);
        }
    }
}

impl Camera for C1Camera {
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.poll();
        // The kernel also lists focus and white balance, which neither
        // firmware lets it change. Ours take their place.
        let ours = |control: &Control| matches!(control.group, Group::Focus | Group::WhiteBalance);
        let mut controls: Vec<Control> = match self.uvc.as_mut().map(Camera::controls) {
            Some(Ok(controls)) => controls.into_iter().filter(|control| !ours(control)).collect(),
            // The webcam side goes away while the camera changes stage.
            Some(Err(_)) | None => Vec::new(),
        };
        // The camera refuses a gain while it is choosing the exposure
        // itself, without saying so beforehand.
        let automatic = |c: &Control| c.id == uvc::EXPOSURE_MODE && c.value == uvc::EXPOSURE_AUTOMATIC;
        if controls.iter().any(automatic) {
            controls
                .iter_mut()
                .filter(|c| c.id == uvc::GAIN)
                .for_each(|c| c.enabled = false);
        }

        let unlocked = self.seen == State::Unlocked;
        let s = &self.settings;
        let toggle = |id, name: &str, group, value: bool, default: bool, enabled| Control {
            id,
            name: name.into(),
            group,
            kind: Kind::Toggle,
            value: value.into(),
            default: default.into(),
            enabled,
        };
        let range = |id, name: &str, group, (min, max, step), value: i64, default: i64, enabled| Control {
            id,
            name: name.into(),
            group,
            kind: Kind::Range { min, max, step },
            value,
            default,
            enabled,
        };
        let defaults = Settings::default();
        controls.extend([
            toggle(
                UNLOCK,
                "Unlock Focus and White Balance",
                Group::Firmware,
                self.seen != State::Factory,
                self.seen != State::Factory,
                !matches!(self.seen, State::Busy(_)),
            ),
            toggle(
                AUTO_FOCUS,
                "Autofocus",
                Group::Focus,
                s.auto_focus,
                defaults.auto_focus,
                unlocked,
            ),
            range(
                LENS_POSITION,
                "Focus Distance",
                Group::Focus,
                (0, 255, 1),
                s.lens_position.into(),
                defaults.lens_position.into(),
                unlocked && !s.auto_focus,
            ),
            toggle(
                AUTO_WHITE_BALANCE,
                "Automatic White Balance",
                Group::WhiteBalance,
                s.auto_white_balance,
                defaults.auto_white_balance,
                unlocked,
            ),
            range(
                WHITE_BALANCE,
                "Colour Temperature",
                Group::WhiteBalance,
                (WHITE_BALANCE_MIN.into(), WHITE_BALANCE_MAX.into(), 100),
                s.white_balance.into(),
                defaults.white_balance.into(),
                unlocked && !s.auto_white_balance,
            ),
        ]);
        // Focus, white balance and the choice of size only exist once the
        // camera is unlocked.
        if !unlocked {
            controls.retain(|control| !ours(control));
        } else {
            let label = |(width, height): (u16, u16)| {
                let name = if height == 2160 { " (4K)" } else { "" };
                (i64::from(height), format!("{width} × {height}{name}"))
            };
            controls.push(Control {
                id: RESOLUTION,
                name: "Output Resolution".into(),
                group: Group::Firmware,
                kind: Kind::Choice(SIZES.map(label).to_vec()),
                value: s.resolution.into(),
                default: defaults.resolution.into(),
                enabled: true,
            });
        }
        Ok(controls)
    }

    fn set(&mut self, id: u32, value: i64) -> io::Result<()> {
        let out_of_range = |_| io::Error::from_raw_os_error(libc::ERANGE);
        match id {
            UNLOCK => match (value != 0, self.seen) {
                (true, State::Factory) => match firmware::path() {
                    Some(path) if !firmware::installed(&path) => {
                        // Nothing is fetched without the user's say-so.
                        self.prompt = Some(download_prompt(&path));
                        Ok(())
                    }
                    _ => self.unlock(false),
                },
                (false, State::Unlocked) => self.send(Command::Lock),
                _ => Ok(()),
            },
            DOWNLOAD_AND_UNLOCK => match self.seen {
                State::Factory => self.unlock(true),
                _ => Ok(()),
            },
            AUTO_FOCUS | LENS_POSITION => {
                match id {
                    AUTO_FOCUS => self.settings.auto_focus = value != 0,
                    _ => self.settings.lens_position = u8::try_from(value).map_err(out_of_range)?,
                }
                self.save();
                self.send(Command::Set(self.settings))
            }
            AUTO_WHITE_BALANCE | WHITE_BALANCE => {
                match id {
                    AUTO_WHITE_BALANCE => self.settings.auto_white_balance = value != 0,
                    _ => self.settings.white_balance = u16::try_from(value).map_err(out_of_range)?,
                }
                self.save();
                self.send(Command::Set(self.settings))
            }
            RESOLUTION => {
                let height = u16::try_from(value).map_err(out_of_range)?;
                if !SIZES.iter().any(|size| size.1 == height) {
                    return Err(io::Error::from_raw_os_error(libc::ERANGE));
                }
                if height == self.settings.resolution {
                    return Ok(());
                }
                self.settings.resolution = height;
                self.save();
                match self.seen {
                    // The firmware fixes its output size when it starts.
                    State::Unlocked => {
                        self.uvc = None;
                        self.node = None;
                        lock(&self.shared).state = State::Busy(STARTING);
                        self.send(Command::Restart(self.settings))
                    }
                    _ => Ok(()),
                }
            }
            _ => match &mut self.uvc {
                Some(uvc) => uvc.set(id, value),
                None => Err(io::Error::from_raw_os_error(libc::ENODEV)),
            },
        }
    }

    fn video_device(&self) -> Option<&Path> {
        self.node.as_deref()
    }

    fn poll(&mut self) -> bool {
        let state = lock(&self.shared).state;
        let mut changed = state != self.seen;
        self.seen = state;
        if matches!(state, State::Busy(_)) {
            changed |= self.uvc.take().is_some();
            self.node = None;
        } else if self.uvc.is_none() {
            // The video node appears a moment after the camera does.
            let node = uvc::discover()
                .into_iter()
                .find(|(name, _)| name.contains(opal::VIDEO_NAME));
            if let Some((uvc, path)) = node.and_then(|(_, path)| Some((UvcCamera::open(&path).ok()?, path))) {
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
            _ => None,
        }
    }

    fn take_error(&mut self) -> Option<String> {
        lock(&self.shared).error.take()
    }

    fn take_prompt(&mut self) -> Option<Prompt> {
        self.prompt.take()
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
        id: DOWNLOAD_AND_UNLOCK,
        value: 1,
    }
}

impl Drop for C1Camera {
    fn drop(&mut self) {
        // Hanging up tells the worker to hand the camera back. Wait for it,
        // or the process could exit with the firmware still running.
        self.cancel.cancel();
        self.commands = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

const STARTING: &str = "Starting the camera…";
/// Megabits a second from which a link is USB 3.
const USB3: u32 = 5000;
const SLOW_LINK: &str =
    "The camera is on a USB 2 connection, which is too slow for smooth video. Try a USB 3 port or cable.";
const DOWNLOADING: &str = "Downloading the camera firmware…";
const RETURNING: &str = "Returning the camera to its factory mode…";

/// How a spell with the firmware ended.
enum Ended {
    /// The user switched it off.
    Locked,
    /// The window let go of the camera.
    Closed,
    /// The firmware has to start again with these settings.
    Restart(Settings),
    /// The camera stopped answering, having been asked for these settings.
    Lost(io::Error, Settings),
}

/// How many times running a camera that drops out is started again before
/// the user is told, and how long it has to run for the count to start
/// afresh.
const REVIVALS: u32 = 2;
const STEADY_AFTER: Duration = Duration::from_secs(60);
/// How many times firmware that starts without its camera is loaded.
const START_ATTEMPTS: u32 = 3;

fn work(commands: &Receiver<Command>, shared: &Mutex<Shared>, cancel: &gio::Cancellable) {
    loop {
        // A factory camera needs nothing from us until it is unlocked.
        let (mut settings, download) = match commands.recv() {
            Ok(Command::Unlock { settings, download }) => (settings, download),
            Ok(_) => continue,
            Err(_) => return,
        };
        let mut revivals = 0;
        let ended = loop {
            lock(shared).state = State::Busy(STARTING);
            let began = Instant::now();
            let image = firmware_image(shared, download, cancel, settings.size());
            match image.and_then(|image| unlocked(commands, shared, settings, &image)) {
                // Handed back already; load it again the new way.
                Ok(Ended::Restart(changed)) if !cancel.is_cancelled() => settings = changed,
                // The firmware can restart itself. Bring it back as it was,
                // unless it keeps happening or the app is closing.
                Ok(Ended::Lost(error, last)) => {
                    if began.elapsed() >= STEADY_AFTER {
                        revivals = 0;
                    }
                    if revivals == REVIVALS || cancel.is_cancelled() {
                        break Err(io::Error::new(error.kind(), format!("it stopped answering ({error})")));
                    }
                    revivals += 1;
                    eprintln!("c1-controller: the camera stopped answering ({error}); starting it again");
                    settings = last;
                }
                ended => break ended,
            }
        };

        // However it ended, the firmware must not be left running.
        if matches!(ended, Ok(Ended::Closed)) || cancel.is_cancelled() {
            opal::leave_firmware();
            return;
        }
        {
            // Say what went wrong straight away. Seeing the camera back to
            // its factory mode takes a while yet.
            let mut shared = lock(shared);
            shared.state = State::Busy(RETURNING);
            if let Err(error) = &ended {
                let message = format!("Couldn't unlock the camera: {error}");
                // Also where it can be found afterwards: a toast is gone in
                // seconds, and this ends up in the terminal or the journal.
                eprintln!("c1-controller: {message}");
                shared.error = Some(message);
            }
        }
        // Waits until the factory app has stayed up for a few seconds, so
        // the switch cannot be flipped again while it is still starting.
        // Unless the app is closing: then the camera is handed back and the
        // rest is left to it.
        let closing = || cancel.is_cancelled();
        let mut restored = opal::restore_factory_unless(closing);
        if restored == Err(NotRestored::Restarting) && !closing() {
            // It was handed back badly at some point; do it over.
            if let Ok(image) = firmware_image(shared, false, cancel, Settings::default().size()) {
                lock(shared).state = State::Busy(RETURNING);
                restored = opal::repair(&image);
            }
        }
        if closing() {
            return;
        }
        let mut shared = lock(shared);
        shared.state = State::Factory;
        let replug = "Unplug it and plug it back in.";
        let trouble = match restored {
            Ok(_) => None,
            Err(NotRestored::Restarting) => Some(format!("The camera keeps restarting. {replug}")),
            Err(reason) => Some(format!(
                "The camera didn't return to its factory mode ({reason:?}). {replug}"
            )),
        };
        if let Some(message) = trouble {
            eprintln!("c1-controller: {message}");
            shared.error = Some(message);
        }
    }
}

/// The image to boot the camera with, set up to put out video of `size`,
/// fetching the firmware first if it is missing and the user agreed to that.
fn firmware_image(
    shared: &Mutex<Shared>,
    download: bool,
    cancel: &gio::Cancellable,
    size: (u16, u16),
) -> io::Result<Vec<u8>> {
    let path = firmware::path().ok_or_else(|| io::Error::other("no home directory to keep firmware in"))?;
    let mut loaded = firmware::load(&path);
    let unusable = |error: &io::Error| matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData);
    if download && loaded.as_ref().is_err_and(unusable) {
        lock(shared).state = State::Busy(DOWNLOADING);
        firmware::download(&path, cancel).map_err(|error| match error.kind() {
            io::ErrorKind::InvalidData => io::Error::other("the download was not the expected firmware"),
            _ => io::Error::other(format!("the firmware download failed ({error})")),
        })?;
        lock(shared).state = State::Busy(STARTING);
        loaded = firmware::load(&path);
    }
    let mut firmware = loaded.map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => io::Error::other(format!("the firmware file is missing ({})", path.display())),
        io::ErrorKind::InvalidData => io::Error::other("the firmware file is not the build this app supports"),
        _ => error,
    })?;
    depthai::patch_frame_sizes(&mut firmware, size);
    Ok(depthai::boot_image(&firmware))
}

/// Load the firmware into the camera and attend to it until told to stop.
fn unlocked(
    commands: &Receiver<Command>,
    shared: &Mutex<Shared>,
    settings: Settings,
    image: &[u8],
) -> io::Result<Ended> {
    let (device, mut session) = start(image, &settings)?;
    {
        let mut shared = lock(shared);
        shared.state = State::Unlocked;
        if device.speed < USB3 {
            shared.error = Some(SLOW_LINK.into());
        }
    }
    let ended = attend(commands, &mut session);
    // Whether it was asked to stop or lost the camera, hand it back the
    // way that leaves its factory app working.
    opal::hand_back(&device, Some(&mut session));
    Ok(ended.unwrap_or_else(|error| Ended::Lost(error, session.settings())))
}

/// Load the firmware and start its pipeline, again if it comes up without
/// its camera side.
fn start(image: &[u8], settings: &Settings) -> io::Result<(crate::usbfs::Device, Session)> {
    let mut attempt = 1;
    loop {
        let device = opal::load_firmware(image).map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied => io::Error::other("no permission to use its USB channel"),
            _ => io::Error::new(error.kind(), format!("loading the firmware: {error}")),
        })?;
        match Session::start(&device, settings) {
            Err(error) if opal::stalled(&error) && attempt < START_ATTEMPTS => {
                eprintln!("c1-controller: {error} (attempt {attempt}); loading it again");
                attempt += 1;
                // The loader catches it in its bootloader, so the factory
                // app never runs on the way.
                let _ = opal::reboot_to_bootloader(&device);
            }
            started => return started.map(|session| (device, session)),
        }
    }
}

/// Keep a session going, passing on changes, until told to stop.
fn attend(commands: &Receiver<Command>, session: &mut Session) -> io::Result<Ended> {
    loop {
        session.idle(Duration::from_millis(50))?;
        while session.take_log().is_some() {}
        // A dragged slider sends many values; only the newest matters.
        let mut newest = None;
        loop {
            match commands.try_recv() {
                Ok(Command::Set(settings)) => newest = Some(settings),
                Ok(Command::Restart(settings)) => return Ok(Ended::Restart(settings)),
                Ok(Command::Lock) => return Ok(Ended::Locked),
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
mod tests {
    use super::*;

    fn shown(camera: &mut C1Camera, id: u32) -> bool {
        camera.controls().unwrap().iter().any(|control| control.id == id)
    }

    fn value(camera: &mut C1Camera, id: u32) -> Control {
        let controls = camera.controls().unwrap();
        controls.into_iter().find(|control| control.id == id).unwrap()
    }

    /// Poll as the window does until `done`, for at most `seconds`.
    fn wait(camera: &mut C1Camera, seconds: u64, done: impl Fn(&mut C1Camera) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !done(camera) {
            assert!(Instant::now() < deadline, "timed out; status {:?}", camera.status());
            assert_eq!(camera.take_error(), None);
            camera.poll();
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// A camera opened the way the window opens it, on a C1 that is settled
    /// in its factory mode, without touching the user's saved settings.
    fn open() -> C1Camera {
        opal::restore_factory().expect("the camera is not settled in its factory mode");
        let mut camera = C1Camera::open().unwrap();
        camera.settings_path = None;
        camera.settings = Settings::default();
        wait(&mut camera, 5, |camera| camera.video_device().is_some());
        camera
    }

    /// Flip the switch on and wait until focus and white balance work.
    fn unlock(camera: &mut C1Camera) {
        camera.set(UNLOCK, 1).unwrap();
        // With no firmware file (an empty `XDG_DATA_HOME`, say) the camera
        // asks first, and nothing happens until the answer.
        if let Some(prompt) = camera.take_prompt() {
            eprintln!("  asked: {} / {}", prompt.heading, prompt.body.replace('\n', " "));
            assert!(!camera.poll() && camera.status().is_none() && camera.video_device().is_some());
            camera.set(prompt.id, prompt.value).unwrap();
        }
        assert!(camera.poll());
        assert!(camera.status().is_some() && camera.video_device().is_none());
        wait(camera, 60, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        assert_eq!(value(camera, UNLOCK).value, 1);
        assert!(value(camera, AUTO_FOCUS).enabled);
    }

    /// The end of every hardware test: the camera must be back in its
    /// factory app and stay there, not merely show up.
    fn finish(start: Instant) {
        let restored = opal::restore_factory();
        eprintln!("+{:.2} s: factory app: {restored:x?}", start.elapsed().as_secs_f32());
        restored.expect("the camera did not settle in its factory mode; unplug it and plug it back in");
    }

    /// Needs a camera and the firmware file (see `firmware::path`):
    /// `cargo test -- --ignored --nocapture through_the_window`.
    ///
    /// Drives the camera the way the window does: unlock, change settings,
    /// lock, unlock again and close. Takes about 50 seconds and leaves the
    /// camera in its factory mode.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn unlocks_and_locks_through_the_window_interface() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let mut camera = open();
        let names = |camera: &mut C1Camera| -> Vec<String> {
            let controls = camera.controls().unwrap();
            let name = |c: &Control| format!("{}{}", c.name, if c.enabled { "" } else { " (locked)" });
            controls.iter().map(name).collect()
        };
        let listed = names(&mut camera);
        eprintln!("+{:.2} s: factory, video {:?}: {listed:?}", at(), camera.video_device());
        assert!(!shown(&mut camera, AUTO_FOCUS) && !shown(&mut camera, WHITE_BALANCE));

        unlock(&mut camera);
        let listed = names(&mut camera);
        eprintln!(
            "+{:.2} s: unlocked, video {:?}: {listed:?}",
            at(),
            camera.video_device()
        );
        let modes = crate::preview::modes(camera.video_device().unwrap());
        eprintln!(
            "  modes: {:?}",
            modes.iter().map(crate::preview::Mode::label).collect::<Vec<_>>()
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
        // The switch stays locked until the factory app has settled.
        assert!(!value(&mut camera, UNLOCK).enabled);
        wait(&mut camera, 40, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        eprintln!("+{:.2} s: locked again", at());
        assert_eq!(value(&mut camera, UNLOCK).value, 0);
        assert!(value(&mut camera, UNLOCK).enabled && !shown(&mut camera, AUTO_FOCUS));

        unlock(&mut camera);
        eprintln!("+{:.2} s: unlocked again", at());
        std::thread::sleep(Duration::from_secs(2));
        drop(camera);
        eprintln!("+{:.2} s: closed", at());
        finish(start);
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture closing_at_once`.
    ///
    /// Closes the app the instant the camera has unlocked, when the
    /// firmware's pipeline has only just started. About 25 seconds.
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

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture closing_while_starting`.
    ///
    /// Closes the app while the camera is between boot stages. The worker
    /// has to finish loading the firmware before it can hand the camera
    /// back; stopping half way would strand it in its boot ROM. About 25
    /// seconds.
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

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture flipping`.
    ///
    /// Flips the switch back and forth as fast as the window allows, three
    /// times, then checks the camera still settles. About 80 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn survives_flipping_the_switch_repeatedly() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let mut camera = open();
        for round in 1..=3 {
            unlock(&mut camera);
            camera.set(UNLOCK, 0).unwrap();
            // Flipping it again while it is busy must do nothing.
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

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture opens_unlocking`.
    ///
    /// Opens the camera the way the app does at startup, which unlocks it
    /// without being asked, and checks that only usable controls are
    /// listed. About 25 seconds.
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
        let names: Vec<_> = controls.iter().map(|c| (c.name.as_str(), c.enabled)).collect();
        eprintln!("+{:.2} s: unlocked: {names:?}", start.elapsed().as_secs_f32());
        // One of each, with no leftovers from the kernel's own list.
        for name in [
            "Autofocus",
            "Focus Distance",
            "Automatic White Balance",
            "Colour Temperature",
        ] {
            assert_eq!(controls.iter().filter(|c| c.name == name).count(), 1, "{name}");
        }
        assert!(!controls.iter().any(|c| c.name == "Lower Frame Rate in Low Light"));

        // Gain and exposure time follow the exposure mode.
        let enabled = |camera: &mut C1Camera, name: &str| {
            camera
                .controls()
                .unwrap()
                .iter()
                .find(|c| c.name == name)
                .unwrap()
                .enabled
        };
        assert!(!enabled(&mut camera, "Gain") && !enabled(&mut camera, "Exposure Time"));
        assert!(
            camera.set(uvc::GAIN, 800).is_err(),
            "the camera now takes a gain in automatic mode"
        );
        camera.set(uvc::EXPOSURE_MODE, 1).unwrap();
        assert!(enabled(&mut camera, "Gain") && enabled(&mut camera, "Exposure Time"));
        camera.set(uvc::GAIN, 800).unwrap();
        camera.set(uvc::EXPOSURE_MODE, uvc::EXPOSURE_AUTOMATIC).unwrap();
        assert!(!enabled(&mut camera, "Gain"));

        drop(camera);
        finish(start);
    }

    /// No camera needed, and none is disturbed if one is connected.
    #[test]
    fn the_output_size_is_only_offered_once_unlocked_and_only_real_sizes_are_kept() {
        let mut camera = C1Camera::open().unwrap();
        camera.settings_path = None;
        camera.settings = Settings::default();
        assert!(!shown(&mut camera, RESOLUTION) && shown(&mut camera, UNLOCK));
        // Chosen before unlocking, it is remembered for when it matters.
        camera.set(RESOLUTION, 2160).unwrap();
        assert_eq!((camera.settings.size(), camera.status()), ((3840, 2160), None));
        for nonsense in [0, 1081, -720, 70_000] {
            assert!(camera.set(RESOLUTION, nonsense).is_err(), "{nonsense}");
        }
        assert_eq!(camera.settings.resolution, 2160);
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture changes_output_size`.
    ///
    /// Unlocks at the default size, switches to 4K and to 720p from the
    /// dropdown, and checks the camera offers exactly the chosen size each
    /// time. Also starts straight into a saved 4K choice. About 70 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn changes_output_size() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let offered = |camera: &mut C1Camera| -> Vec<(u32, u32)> {
            let modes = crate::preview::modes(camera.video_device().unwrap());
            modes.iter().map(|mode| (mode.width, mode.height)).collect()
        };
        let mut camera = open();
        unlock(&mut camera);
        assert_eq!(offered(&mut camera), [(1920, 1080)]);
        let choice = value(&mut camera, RESOLUTION);
        assert_eq!((choice.value, choice.default, choice.enabled), (1080, 1080, true));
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
        // Choosing what it already has does nothing.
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

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture killed_app`.
    ///
    /// An app that is killed while unlocked leaves the firmware running
    /// with nobody attending to it. Starting up on that must unlock the
    /// camera as usual, and leave its factory app working afterwards. (The
    /// other thing a kill can lead to, a factory app that keeps restarting,
    /// is covered in `opal`.) About 40 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn starting_up_takes_over_firmware_a_killed_app_left_running() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let path = firmware::path().expect("no home directory");
        let mut image = firmware::load(&path).expect("firmware file missing or not the pinned build");
        depthai::patch_frame_sizes(&mut image, (1920, 1080));
        opal::restore_factory().expect("the camera is not settled in its factory mode");
        let device = opal::load_firmware(&depthai::boot_image(&image)).expect("the firmware did not load");
        let mut session = Session::start(&device, &Settings::default()).expect("the pipeline did not start");
        // Video comes and goes, as it would have in use.
        let mut stream = None;
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(5) {
            session.idle(Duration::from_millis(100)).unwrap();
            let node = uvc::discover()
                .into_iter()
                .find(|(name, _)| name.contains(opal::VIDEO_NAME));
            stream = stream.or_else(|| uvc::Stream::start(&node?.1).ok());
        }
        assert!(stream.expect("no video stream").has_frame());
        session.idle(Duration::from_secs(2)).unwrap();
        // The kill: nothing is said to the camera.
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

    /// Something watching the camera's video the way the app's preview
    /// does: streaming whenever there is a video device, and catching up
    /// with a change a moment after it happens, as the window does.
    struct Viewer {
        stream: Option<(PathBuf, uvc::Stream)>,
        /// When the camera's video device was first seen to differ.
        changed: Option<Instant>,
        frames: usize,
    }

    impl Viewer {
        const LAG: Duration = Duration::from_millis(400);

        fn new() -> Self {
            Self {
                stream: None,
                changed: None,
                frames: 0,
            }
        }

        fn follow(&mut self, device: Option<&Path>) {
            let watching = self.stream.as_ref().map(|(path, _)| path.as_path());
            if watching != device {
                let since = *self.changed.get_or_insert_with(Instant::now);
                if since.elapsed() >= Self::LAG {
                    self.stream = None;
                    self.changed = None;
                    self.stream = device.and_then(|path| Some((path.to_path_buf(), uvc::Stream::start(path).ok()?)));
                }
            } else {
                self.changed = None;
            }
            if let Some((_, stream)) = &self.stream {
                while stream.skip_frame() {
                    self.frames += 1;
                }
            }
        }

        /// Frames seen since the last call.
        fn take_frames(&mut self) -> usize {
            std::mem::take(&mut self.frames)
        }
    }

    /// `wait`, with a viewer watching throughout.
    fn wait_watched(camera: &mut C1Camera, viewer: &mut Viewer, seconds: u64, done: impl Fn(&mut C1Camera) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            viewer.follow(camera.video_device());
            if done(camera) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out; status {:?}", camera.status());
            assert_eq!(camera.take_error(), None);
            camera.poll();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture with_video_running`.
    ///
    /// Everything the window can ask for, with video being watched the
    /// whole time as the app's own preview does: unlocking from a streaming
    /// factory camera, changing the output size twice, locking, unlocking
    /// again and quitting. Nothing may fail, video must return after each
    /// change, and quitting must be quick. About 80 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn every_change_works_with_video_running() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let ready = |camera: &mut C1Camera| camera.status().is_none() && camera.video_device().is_some();
        let mut camera = open();
        let mut viewer = Viewer::new();
        // Watch for a while and say how much video came.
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
        wait_watched(&mut camera, &mut viewer, 5, |camera| camera.status().is_some());
        wait_watched(&mut camera, &mut viewer, 40, ready);
        assert_eq!(value(&mut camera, UNLOCK).value, 1);
        watch(&mut camera, &mut viewer, "unlocked");

        for height in [2160, 720] {
            camera.set(RESOLUTION, height).unwrap();
            wait_watched(&mut camera, &mut viewer, 5, |camera| camera.status().is_some());
            wait_watched(&mut camera, &mut viewer, 40, ready);
            assert_eq!(value(&mut camera, RESOLUTION).value, height);
            watch(&mut camera, &mut viewer, &format!("at {height}"));
        }

        camera.set(UNLOCK, 0).unwrap();
        wait_watched(&mut camera, &mut viewer, 5, |camera| camera.status().is_some());
        wait_watched(&mut camera, &mut viewer, 60, ready);
        assert_eq!(value(&mut camera, UNLOCK).value, 0);
        watch(&mut camera, &mut viewer, "locked again");

        camera.set(UNLOCK, 1).unwrap();
        wait_watched(&mut camera, &mut viewer, 5, |camera| camera.status().is_some());
        wait_watched(&mut camera, &mut viewer, 40, ready);
        watch(&mut camera, &mut viewer, "unlocked again");

        // Quit as the window does: the preview goes, then the camera.
        drop(viewer);
        let began = Instant::now();
        drop(camera);
        let took = began.elapsed();
        eprintln!("+{:.2} s: quitting took {:.1} s", at(), took.as_secs_f32());
        finish(start);
        assert!(took < Duration::from_secs(5), "quitting took {took:?}");
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture twelve_times`.
    ///
    /// Each change of size loads the firmware afresh, and each load is a
    /// chance for a stage to be slow to appear or to refuse its first
    /// transfer. Twelve in a row, with video being watched. About 80
    /// seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn the_output_size_changes_twelve_times_running() {
        let start = Instant::now();
        let ready = |camera: &mut C1Camera| camera.status().is_none() && camera.video_device().is_some();
        let mut camera = open();
        let mut viewer = Viewer::new();
        camera.set(UNLOCK, 1).unwrap();
        wait_watched(&mut camera, &mut viewer, 5, |camera| camera.status().is_some());
        wait_watched(&mut camera, &mut viewer, 40, ready);
        let mut slowest = Duration::ZERO;
        for round in 0..12 {
            let height = [2160, 720, 1440, 1080][round % 4];
            let began = Instant::now();
            camera.set(RESOLUTION, height).unwrap();
            wait_watched(&mut camera, &mut viewer, 5, |camera| camera.status().is_some());
            wait_watched(&mut camera, &mut viewer, 40, ready);
            assert_eq!(value(&mut camera, RESOLUTION).value, height, "round {round}");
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

    /// Makes the next `count` attempts to connect to freshly loaded
    /// firmware fail, as a device that is not ready yet fails, until dropped.
    struct Refusing;

    impl Refusing {
        fn connections(count: u32) -> Self {
            opal::faults::REFUSED_CONNECTIONS.store(count, std::sync::atomic::Ordering::SeqCst);
            Self
        }
    }

    impl Drop for Refusing {
        fn drop(&mut self) {
            opal::faults::REFUSED_CONNECTIONS.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture refuses_at_first`.
    ///
    /// Firmware that has only just started can refuse its first transfers.
    /// Unlocking and changing the output size must ride that out. About 45
    /// seconds.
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

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture failed_unlock`.
    ///
    /// Firmware that loads but never lets the app connect. The user must be
    /// told promptly and in words that name the step; the camera must be
    /// handed back and end up a working webcam; and unlocking must work the
    /// next time. About 60 seconds.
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
            error.contains("connecting to the firmware") && error.contains("os error 108"),
            "{error}"
        );
        // The camera is still on its way back when the user hears of it.
        camera.poll();
        assert_eq!(camera.status().as_deref(), Some(RETURNING));
        assert!(!value(&mut camera, UNLOCK).enabled);

        wait(&mut camera, 40, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        eprintln!("+{:.2} s: a plain webcam again", at());
        assert_eq!(value(&mut camera, UNLOCK).value, 0);
        assert!(value(&mut camera, UNLOCK).enabled && !shown(&mut camera, AUTO_FOCUS));
        assert!(matches!(opal::find(), Some((opal::Stage::Factory, _))));

        drop(refusing);
        unlock(&mut camera);
        eprintln!("+{:.2} s: unlocked at the second attempt", at());
        drop(camera);
        finish(start);
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture quitting_is_quick`.
    ///
    /// Quitting must not wait for the camera to finish what it is doing:
    /// neither while it is on its way back to its factory mode after being
    /// locked, nor straight after an unlock that failed. Each time the
    /// camera must still end up a working webcam. About 70 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn quitting_is_quick_whatever_the_camera_is_doing() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let quit = |camera: C1Camera, when: &str, limit: u64| {
            let began = Instant::now();
            drop(camera);
            let took = began.elapsed();
            eprintln!("+{:.2} s: quitting {when} took {:.2} s", at(), took.as_secs_f32());
            assert!(took < Duration::from_secs(limit), "quitting {when} took {took:?}");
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
        // The firmware is running and has to be handed back first, which
        // waits a few seconds for video that firmware with no pipeline
        // never sends. The window is hidden by then.
        quit(camera, "straight after a failed unlock", 6);
        drop(refusing);
        finish(start);
    }

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture stalled_start`.
    ///
    /// Now and then the firmware starts without its camera side: no video
    /// ever comes, and it restarts itself when a stream is next stopped.
    /// One such start must be put right without the user hearing of it;
    /// firmware that does it every time must be reported, and the camera
    /// left a working webcam. About 80 seconds.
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
                opal::faults::STALLED_STARTS.store(0, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _reset = Reset;

        let mut camera = open();
        let mut viewer = Viewer::new();
        stalls.store(1, Ordering::SeqCst);
        let began = Instant::now();
        camera.set(UNLOCK, 1).unwrap();
        wait_watched(&mut camera, &mut viewer, 5, |camera| camera.status().is_some());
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
        // And it is the real thing: video comes.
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

    /// Needs a camera and the firmware file:
    /// `cargo test -- --ignored --nocapture restarts_itself`.
    ///
    /// The firmware restarting under a running session, as it does when it
    /// has gone wrong. The app must start it again with the settings it
    /// had, without a word, twice; a camera that keeps doing it must be
    /// reported and left a working webcam. About 80 seconds.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn a_camera_that_restarts_itself_is_started_again() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let ready = |camera: &mut C1Camera| camera.status().is_none() && camera.video_device().is_some();
        let mut camera = open();
        unlock(&mut camera);
        camera.set(AUTO_FOCUS, 0).unwrap();
        camera.set(LENS_POSITION, 77).unwrap();
        std::thread::sleep(Duration::from_millis(500));

        // A restart the app has no part in, as when the firmware goes
        // wrong by itself.
        let restart = || {
            let (stage, device) = opal::find().expect("no camera");
            assert_eq!(stage, opal::Stage::Firmware);
            opal::reboot_to_bootloader(&device).unwrap();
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
        assert!(error.contains("stopped answering"), "{error}");
        // Restarts like these can leave the factory app unable to stay up,
        // which the app then has to put right: allow for that.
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
}
