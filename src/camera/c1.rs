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

use super::opal::{self, Session, Stage};
use super::uvc::{self, UvcCamera};
use super::{Camera, Control, Group, Kind, Prompt, control, depthai, pipeline};
use crate::firmware;
use crate::settings::{Settings, WHITE_BALANCE_MAX, WHITE_BALANCE_MIN};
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
    Focus(Settings),
    WhiteBalance(Settings),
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
        // The kernel also lists focus and white balance, which the factory
        // firmware refuses to change. Ours take their place.
        let ours = |control: &Control| matches!(control.group, Group::Focus | Group::WhiteBalance);
        let mut controls: Vec<Control> = match self.uvc.as_mut().map(Camera::controls) {
            Some(Ok(controls)) => controls.into_iter().filter(|control| !ours(control)).collect(),
            // The webcam side goes away while the camera changes stage.
            Some(Err(_)) | None => Vec::new(),
        };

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
                self.send(Command::Focus(self.settings))
            }
            AUTO_WHITE_BALANCE | WHITE_BALANCE => {
                match id {
                    AUTO_WHITE_BALANCE => self.settings.auto_white_balance = value != 0,
                    _ => self.settings.white_balance = u16::try_from(value).map_err(out_of_range)?,
                }
                self.save();
                self.send(Command::WhiteBalance(self.settings))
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
            let node = uvc::discover().into_iter().find(|(name, _)| name.contains(NAME));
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
const DOWNLOADING: &str = "Downloading the camera firmware…";
const RETURNING: &str = "Returning the camera to its factory mode…";

/// How a spell with the firmware ended.
enum Ended {
    /// The user switched it off.
    Locked,
    /// The window let go of the camera.
    Closed,
}

fn work(commands: &Receiver<Command>, shared: &Mutex<Shared>, cancel: &gio::Cancellable) {
    loop {
        // A factory camera needs nothing from us until it is unlocked.
        let (settings, download) = match commands.recv() {
            Ok(Command::Unlock { settings, download }) => (settings, download),
            Ok(_) => continue,
            Err(_) => return,
        };
        lock(shared).state = State::Busy(STARTING);
        let image = firmware_image(shared, download, cancel);
        let ended = image.and_then(|image| unlocked(commands, shared, settings, &image));

        // However it ended, the firmware must not be left running.
        if matches!(ended, Ok(Ended::Closed)) || cancel.is_cancelled() {
            restore(false);
            return;
        }
        lock(shared).state = State::Busy(RETURNING);
        let restored = restore(true);
        let mut shared = lock(shared);
        shared.state = State::Factory;
        shared.error = match ended {
            Err(error) => Some(format!("Couldn't unlock the camera: {error}")),
            Ok(_) if !restored => {
                Some("The camera didn't return to its factory mode. Unplug it and plug it back in.".into())
            }
            Ok(_) => None,
        };
    }
}

/// The image to boot the camera with, fetching the firmware first if it is
/// missing and the user agreed to that.
fn firmware_image(shared: &Mutex<Shared>, download: bool, cancel: &gio::Cancellable) -> io::Result<Vec<u8>> {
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
    depthai::patch_frame_sizes(&mut firmware);
    Ok(depthai::boot_image(&firmware))
}

/// Load the firmware into the camera and attend to it until told to stop.
fn unlocked(
    commands: &Receiver<Command>,
    shared: &Mutex<Shared>,
    settings: Settings,
    image: &[u8],
) -> io::Result<Ended> {
    let device = opal::load_firmware(image).map_err(|error| match error.kind() {
        io::ErrorKind::PermissionDenied => io::Error::other("no permission to use its USB channel"),
        _ => error,
    })?;
    let mut session = Session::start(&device, &pipeline::Camera::opal(control::initial(&settings)))?;
    lock(shared).state = State::Unlocked;

    loop {
        session.idle(Duration::from_millis(50))?;
        while session.take_log().is_some() {}
        // A dragged slider sends many values; only the newest matters.
        let (mut focus, mut white_balance) = (None, None);
        loop {
            match commands.try_recv() {
                Ok(Command::Focus(settings)) => focus = Some(control::focus(&settings)),
                Ok(Command::WhiteBalance(settings)) => white_balance = Some(control::white_balance(&settings)),
                Ok(Command::Lock) => return Ok(Ended::Locked),
                Ok(Command::Unlock { .. }) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(Ended::Closed),
            }
        }
        for message in [focus, white_balance].into_iter().flatten() {
            session.control(&message)?;
        }
    }
}

/// Send a camera that is running the firmware back to its factory app.
/// With `wait`, see it arrive: that takes about 13 seconds, most of them the
/// bootloader waiting for a host. Returns whether it is known to be back.
fn restore(wait: bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut asked = None;
    loop {
        match opal::find() {
            Some((Stage::Factory, _)) => return true,
            // Only a new image or a replug gets it out of the boot ROM.
            Some((Stage::BootRom, _)) => return false,
            Some((Stage::Firmware, device)) if asked.as_ref() != Some(&device) => {
                let _ = opal::reboot_to_bootloader(&device);
                asked = Some(device);
            }
            _ => {}
        }
        if !wait || Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Needs a camera and the firmware file (see `firmware::path`):
    /// `cargo test -- --ignored --nocapture through_the_window`.
    ///
    /// Drives the camera the way the window does: unlock, change settings,
    /// lock, unlock again and close. Takes about 40 seconds and leaves the
    /// camera in its factory mode.
    #[test]
    #[ignore = "loads firmware into a connected Opal C1"]
    fn unlocks_and_locks_through_the_window_interface() {
        let start = Instant::now();
        let at = || start.elapsed().as_secs_f32();
        let mut camera = C1Camera::open().unwrap();
        // Leave the user's saved settings alone.
        camera.settings_path = None;
        camera.settings = Settings::default();
        wait(&mut camera, 5, |camera| camera.video_device().is_some());
        let names = |camera: &mut C1Camera| -> Vec<String> {
            let controls = camera.controls().unwrap();
            controls
                .iter()
                .map(|c| format!("{}{}", c.name, if c.enabled { "" } else { " (locked)" }))
                .collect()
        };
        let listed = names(&mut camera);
        eprintln!("+{:.2} s: factory, video {:?}: {listed:?}", at(), camera.video_device());
        assert!(!value(&mut camera, AUTO_FOCUS).enabled);

        camera.set(UNLOCK, 1).unwrap();
        // With no firmware file (an empty `XDG_DATA_HOME`, say) the camera
        // asks first, and nothing happens until the answer.
        if let Some(prompt) = camera.take_prompt() {
            eprintln!(
                "+{:.2} s: asked: {} / {}",
                at(),
                prompt.heading,
                prompt.body.replace('\n', " ")
            );
            assert!(!camera.poll() && camera.status().is_none() && camera.video_device().is_some());
            camera.set(prompt.id, prompt.value).unwrap();
        }
        assert!(camera.poll());
        assert!(camera.status().is_some() && camera.video_device().is_none());
        wait(&mut camera, 60, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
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
        assert_eq!(value(&mut camera, UNLOCK).value, 1);
        assert!(value(&mut camera, AUTO_FOCUS).enabled);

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
        wait(&mut camera, 30, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        eprintln!(
            "+{:.2} s: locked again, stage {:?}",
            at(),
            opal::find().map(|(stage, _)| stage)
        );
        assert_eq!(value(&mut camera, UNLOCK).value, 0);
        assert!(!value(&mut camera, AUTO_FOCUS).enabled);

        camera.set(UNLOCK, 1).unwrap();
        wait(&mut camera, 20, |camera| {
            camera.status().is_none() && camera.video_device().is_some()
        });
        eprintln!("+{:.2} s: unlocked again", at());
        drop(camera);
        eprintln!(
            "+{:.2} s: closed, stage {:?}",
            at(),
            opal::find().map(|(stage, _)| stage)
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while !matches!(opal::find(), Some((Stage::Factory, _))) {
            assert!(
                Instant::now() < deadline,
                "the camera did not return to its factory mode"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("+{:.2} s: back in the factory app", at());
    }
}
