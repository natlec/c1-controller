//! What the UI knows about a camera.
//!
//! The window is built entirely from the [`Control`] list a [`Camera`]
//! returns, so adding another way of talking to the hardware means adding a
//! module here that implements [`Camera`] and listing it in [`discover`] and
//! [`open`]. Nothing in the UI needs to change.

use std::io;
use std::path::{Path, PathBuf};

mod c1;
mod control;
mod demo;
mod depthai;
mod nop;
mod opal;
mod pipeline;
mod rpc;
mod uvc;
mod xlink;

/// Section a control is shown under.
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
            Group::Firmware => "Firmware",
            Group::Focus => "Focus",
            Group::Exposure => "Exposure",
            Group::WhiteBalance => "White Balance",
            Group::Image => "Image",
            Group::Other => "Other",
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Kind {
    /// On/off; the value is 0 or 1.
    Toggle,
    /// A slider.
    Range { min: i64, max: i64, step: i64 },
    /// One of a fixed list of `(value, label)` pairs.
    Choice(Vec<(i64, String)>),
    /// A button; setting any value triggers it.
    Action,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Control {
    /// Stable identifier, private to the backend.
    pub id: u32,
    pub name: String,
    pub group: Group,
    pub kind: Kind,
    pub value: i64,
    pub default: i64,
    /// False while the camera will not accept changes, for example manual
    /// focus while autofocus is on, or a control the firmware has locked.
    pub enabled: bool,
}

/// One connected camera.
///
/// Calls are made from the UI thread and should return within a few
/// milliseconds. A backend that needs longer (firmware upload, say) should
/// do that work on its own thread and report `enabled: false` meanwhile.
pub trait Camera {
    /// Every control with its current value and state. Called again after
    /// each change, because one control can lock or unlock another.
    fn controls(&mut self) -> io::Result<Vec<Control>>;

    fn set(&mut self, id: u32, value: i64) -> io::Result<()>;

    /// The V4L2 node the picture can be read from, if there is one.
    fn video_device(&self) -> Option<&Path>;

    /// Called a few times a second. True when the camera has changed on its
    /// own (finished starting, say) and its controls and video device should
    /// be read again.
    fn poll(&mut self) -> bool {
        false
    }

    /// A line for the user while the camera is busy and cannot be used.
    fn status(&self) -> Option<String> {
        None
    }

    /// Something that went wrong in the background, reported once.
    fn take_error(&mut self) -> Option<String> {
        None
    }

    /// Something the camera needs the user's agreement for before it goes
    /// ahead, handed over once.
    fn take_prompt(&mut self) -> Option<Prompt> {
        None
    }
}

/// A question for the user, answered by agreeing or cancelling.
#[derive(Clone, PartialEq, Debug)]
pub struct Prompt {
    pub heading: String,
    pub body: String,
    /// Label of the button that agrees.
    pub accept: String,
    /// What to pass to [`Camera::set`] if the user agrees.
    pub id: u32,
    pub value: i64,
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
    /// Whether the camera should stay open when the list of cameras is
    /// read again. The C1's video node comes and goes as it changes boot
    /// stage, and reopening it would interrupt that.
    pub fn stays_open(&self) -> bool {
        self.source == Source::Opal
    }
}

/// Connected cameras, the Opal C1 first.
pub fn discover() -> Vec<CameraInfo> {
    if std::env::var_os("C1_CONTROL_DEMO").is_some() {
        return vec![CameraInfo {
            name: demo::NAME.into(),
            source: Source::Demo,
        }];
    }
    // The C1 is found on USB, where it stays visible while it has no video
    // node. Its own entry replaces the plain webcam one.
    let opal = c1::present();
    let mut found = Vec::new();
    if opal {
        found.push(CameraInfo {
            name: c1::NAME.into(),
            source: Source::Opal,
        });
    }
    let webcams = uvc::discover()
        .into_iter()
        .filter(|(name, _)| !(opal && name.contains(c1::NAME)));
    found.extend(webcams.map(|(name, path)| CameraInfo {
        name,
        source: Source::Uvc(path),
    }));
    found
}

pub fn open(info: &CameraInfo) -> io::Result<Box<dyn Camera>> {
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
