//! The interface between the UI and a camera.
//!
//! The window is built from the [`Control`] list a [`Camera`] returns and knows
//! nothing else about the hardware. A new backend is a module under `camera/`
//! that implements [`Camera`], plus a [`Source`] variant handled by
//! [`discover`] and [`open`]. The C1 backend drives the camera through
//! [`crate::opal`].

use std::io;
use std::path::{Path, PathBuf};

use crate::linux::v4l2;
use crate::opal;
use crate::strings;

mod c1;
mod demo;
mod uvc;

/// The section of the window a control is shown in. Sections appear in
/// declaration order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Group {
    Firmware,
    Focus,
    Exposure,
    WhiteBalance,
    Image,
    Other,
}

impl Group {
    pub fn title(self) -> &'static str {
        match self {
            Group::Firmware => strings::control::GROUP_FIRMWARE,
            Group::Focus => strings::control::GROUP_FOCUS,
            Group::Exposure => strings::control::GROUP_EXPOSURE,
            Group::WhiteBalance => strings::control::GROUP_WHITE_BALANCE,
            Group::Image => strings::control::GROUP_IMAGE,
            Group::Other => strings::control::GROUP_OTHER,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Kind {
    /// A switch. The value is 0 or 1.
    Toggle,
    /// A slider.
    Range { min: i64, max: i64, step: i64 },
    /// A drop-down of `(value, label)` pairs.
    Choice(Vec<(i64, String)>),
    /// A button. Setting any value triggers it.
    Action,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Control {
    /// Identifies the control to its backend. Unique within one camera.
    pub id: u32,
    pub name: String,
    pub group: Group,
    pub kind: Kind,
    pub value: i64,
    pub default: i64,
    /// False while the camera rejects changes to this control, for example
    /// manual focus while autofocus is on.
    pub enabled: bool,
}

impl Control {
    /// A switch. `default` starts equal to `on`.
    pub fn toggle(id: u32, name: &str, group: Group, on: bool) -> Self {
        let value = i64::from(on);
        Self {
            id,
            name: name.into(),
            group,
            kind: Kind::Toggle,
            value,
            default: value,
            enabled: true,
        }
    }

    /// A slider over `min..=max`. `default` starts equal to `value`.
    pub fn range(
        id: u32,
        name: &str,
        group: Group,
        (min, max, step): (i64, i64, i64),
        value: i64,
    ) -> Self {
        let kind = Kind::Range { min, max, step };
        Self {
            id,
            name: name.into(),
            group,
            kind,
            value,
            default: value,
            enabled: true,
        }
    }

    /// A drop-down. `default` starts equal to `value`.
    pub fn choice(
        id: u32,
        name: &str,
        group: Group,
        choices: Vec<(i64, String)>,
        value: i64,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            group,
            kind: Kind::Choice(choices),
            value,
            default: value,
            enabled: true,
        }
    }

    pub fn with_default(mut self, default: impl Into<i64>) -> Self {
        self.default = default.into();
        self
    }

    pub fn enabled_if(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Why a [`Camera`] could not be opened, read or changed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", strings::cause::OUT_OF_RANGE)]
    OutOfRange,
    #[error("{}", strings::cause::DISABLED)]
    Disabled,
    /// The camera has no video device at the moment, or has gone.
    #[error("{}", strings::cause::UNAVAILABLE)]
    Unavailable,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A connected camera.
///
/// Methods are called on the UI thread and must return within a few
/// milliseconds. A backend with slower work to do, such as loading firmware,
/// does it on its own thread and reports progress through [`Camera::poll`] and
/// [`Camera::status`].
pub trait Camera {
    /// Returns every control with its current value. Called again after each
    /// change, because changing one control can enable or disable another.
    fn controls(&mut self) -> Result<Vec<Control>, Error>;

    fn set(&mut self, id: u32, value: i64) -> Result<(), Error>;

    /// Returns the V4L2 device to capture video from, if there is one.
    fn video_device(&self) -> Option<&Path>;

    /// Called a few times a second. Returns true if the camera's state has
    /// changed since the last call without a call to [`Camera::set`], in which
    /// case the caller re-reads the controls and video device.
    fn poll(&mut self) -> bool {
        false
    }

    /// Returns a line of text to show while the camera is busy and has no
    /// video.
    fn status(&self) -> Option<String> {
        None
    }

    /// Returns and clears an error from background work.
    fn take_error(&mut self) -> Option<String> {
        None
    }

    /// Returns and clears a pending request for the user's consent.
    fn take_prompt(&mut self) -> Option<Prompt> {
        None
    }
}

/// Something the user has to agree to or do, shown as a dialog with Cancel
/// and one accepting button.
#[derive(Clone, PartialEq, Debug)]
pub struct Prompt {
    pub heading: String,
    pub body: String,
    /// Label of the accepting button.
    pub accept: String,
    /// What accepting does.
    pub action: Action,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    /// Set the control `id` to `value`.
    Set { id: u32, value: i64 },
    /// Copy this text to the clipboard. The dialog shows it below the body,
    /// for a command the user has to run themselves.
    Copy(String),
}

#[derive(Clone, PartialEq, Debug)]
pub struct CameraInfo {
    pub name: String,
    source: Source,
}

#[derive(Clone, PartialEq, Debug)]
enum Source {
    Opal,
    Uvc(PathBuf),
    Demo,
}

impl CameraInfo {
    /// Returns whether the camera stays open across a rescan.
    ///
    /// The C1's video device disappears and reappears as it changes boot stage.
    /// Reopening the backend on each rescan would interrupt that.
    pub fn stays_open(&self) -> bool {
        self.source == Source::Opal
    }
}

/// Lists connected cameras, with the Opal C1 first.
pub fn discover() -> Vec<CameraInfo> {
    if std::env::var_os("C1_CONTROL_DEMO").is_some() {
        return vec![CameraInfo {
            name: strings::camera::DEMO.into(),
            source: Source::Demo,
        }];
    }
    // The C1 is detected by its USB IDs, so it is listed even in boot stages
    // that have no video device. Its entry replaces the generic UVC entry for
    // the same camera.
    let found_opal = c1::present();
    let mut found = Vec::new();
    if found_opal {
        found.push(CameraInfo {
            name: strings::camera::OPAL_C1.into(),
            source: Source::Opal,
        });
    }
    let webcams = v4l2::capture_devices()
        .into_iter()
        .filter(|(name, _)| !(found_opal && name.contains(opal::VIDEO_NAME)));
    found.extend(
        webcams
            .map(|(name, path)| CameraInfo { name, source: Source::Uvc(path) }),
    );
    found
}

pub fn open(info: &CameraInfo) -> Result<Box<dyn Camera>, Error> {
    Ok(match &info.source {
        Source::Opal => {
            let mut camera = c1::C1Camera::open()?;
            camera.unlock_at_once();
            Box::new(camera)
        }
        Source::Uvc(path) => Box::new(uvc::UvcCamera::open(path)?),
        Source::Demo => Box::new(demo::DemoCamera::new()),
    })
}
