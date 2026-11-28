//! What the UI knows about a camera.
//!
//! The window is built entirely from the [`Control`] list a [`Camera`]
//! returns, so adding another way of talking to the hardware means adding a
//! module here that implements [`Camera`] and listing it in [`discover`] and
//! [`open`]. Nothing in the UI needs to change.

use std::io;
use std::path::{Path, PathBuf};

// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod control;
mod demo;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod depthai;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod nop;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod opal;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod pipeline;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod rpc;
mod uvc;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod xlink;

/// Section a control is shown under.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Group {
    Focus,
    Exposure,
    WhiteBalance,
    Image,
    Other,
}

impl Group {
    pub fn title(self) -> &'static str {
        match self {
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
}

#[derive(Clone, PartialEq, Debug)]
pub struct CameraInfo {
    pub name: String,
    source: Source,
}

#[derive(Clone, PartialEq, Debug)]
enum Source {
    Uvc(PathBuf),
    Demo,
}

/// Connected cameras, Opal first.
pub fn discover() -> Vec<CameraInfo> {
    if std::env::var_os("C1_CONTROL_DEMO").is_some() {
        return vec![CameraInfo {
            name: demo::NAME.into(),
            source: Source::Demo,
        }];
    }
    let mut found: Vec<CameraInfo> = uvc::discover()
        .into_iter()
        .map(|(name, path)| CameraInfo {
            name,
            source: Source::Uvc(path),
        })
        .collect();
    found.sort_by_key(|c| !c.name.to_lowercase().contains("opal"));
    found
}

pub fn open(info: &CameraInfo) -> io::Result<Box<dyn Camera>> {
    Ok(match &info.source {
        Source::Uvc(path) => Box::new(uvc::UvcCamera::open(path)?),
        Source::Demo => Box::new(demo::DemoCamera::new()),
    })
}
