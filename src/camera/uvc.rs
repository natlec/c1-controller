//! A [`Camera`] backend for any UVC webcam, using the V4L2 controls the
//! uvcvideo driver exposes.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use super::{Camera, Control, Error, Group, Kind};
use crate::linux::v4l2::{self, Pod};
use crate::strings::control as text;

/// `V4L2_CID_EXPOSURE_AUTO`, its value for automatic exposure, and
/// `V4L2_CID_GAIN`.
pub const EXPOSURE_MODE: u32 = 0x009a_0901;
pub const EXPOSURE_AUTOMATIC: i64 = 0;
pub const GAIN: u32 = 0x0098_0913;

/// The most entries a V4L2 menu control can have: the kernel tracks which
/// ones are valid in a 64-bit mask.
const MENU_LIMIT: usize = 64;

pub struct UvcCamera {
    file: File,
    path: PathBuf,
}

impl UvcCamera {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self { file: v4l2::open(path)?, path: path.to_path_buf() })
    }

    fn menu(&self, q: &v4l2::QueryCtrl) -> Vec<(i64, String)> {
        // The range comes from the device. A menu cannot have more than
        // `MENU_LIMIT` entries, so a device that claims more is not asked
        // about each one.
        (q.minimum.max(0)..=q.maximum)
            .take(MENU_LIMIT)
            .filter_map(|index| {
                let mut item = v4l2::QueryMenu::zeroed();
                item.id = q.id;
                item.index = index as u32;
                v4l2::ioctl(self.file.as_raw_fd(), &v4l2::QUERYMENU, &mut item)
                    .ok()?;
                let name = item.name;
                Some((i64::from(index), v4l2::text(&name)))
            })
            .collect()
    }
}

impl Camera for UvcCamera {
    fn controls(&mut self) -> Result<Vec<Control>, Error> {
        let fd = self.file.as_raw_fd();
        let mut out = Vec::new();
        let mut id = 0;
        loop {
            let mut q = v4l2::QueryCtrl::zeroed();
            q.id = id | v4l2::CTRL_FLAG_NEXT_CTRL;
            match v4l2::ioctl(fd, &v4l2::QUERYCTRL, &mut q) {
                Ok(()) => {}
                // `EINVAL` marks the end of the control list.
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => break,
                Err(e) if out.is_empty() => return Err(e.into()),
                Err(_) => break,
            }
            id = q.id;
            if q.flags & v4l2::CTRL_FLAG_DISABLED != 0 {
                continue;
            }
            let kind = match q.type_ {
                v4l2::CTRL_TYPE_BOOLEAN => Kind::Toggle,
                v4l2::CTRL_TYPE_INTEGER => Kind::Range {
                    min: i64::from(q.minimum),
                    max: i64::from(q.maximum),
                    step: i64::from(q.step).max(1),
                },
                v4l2::CTRL_TYPE_MENU => Kind::Choice(self.menu(&q)),
                v4l2::CTRL_TYPE_BUTTON => Kind::Action,
                _ => continue,
            };

            // A read-only control cannot be changed, so it is not listed.
            if q.flags & v4l2::CTRL_FLAG_READ_ONLY != 0 {
                continue;
            }
            // These flags change with other controls. Exposure time, for
            // example, is inactive while exposure is automatic.
            let enabled = q.flags
                & (v4l2::CTRL_FLAG_INACTIVE | v4l2::CTRL_FLAG_GRABBED)
                == 0;
            let mut value = i64::from(q.default_value);
            if kind != Kind::Action && q.flags & v4l2::CTRL_FLAG_WRITE_ONLY == 0
            {
                let mut c = v4l2::Control { id: q.id, value: 0 };
                match v4l2::ioctl(fd, &v4l2::G_CTRL, &mut c) {
                    Ok(()) => value = i64::from(c.value),
                    // Some firmware lists a control and then fails every read
                    // of it. Treat it as unsupported.
                    Err(_) => continue,
                }
            }

            let (group, name) = describe(q.id, &q.name);
            out.push(Control {
                id: q.id,
                name,
                group,
                kind,
                value,
                default: i64::from(q.default_value),
                enabled,
            });
        }
        Ok(out)
    }

    fn set(&mut self, id: u32, value: i64) -> Result<(), Error> {
        let value = i32::try_from(value).map_err(|_| Error::OutOfRange)?;
        let mut c = v4l2::Control { id, value };
        Ok(v4l2::ioctl(self.file.as_raw_fd(), &v4l2::S_CTRL, &mut c)?)
    }

    fn video_device(&self) -> Option<&Path> {
        Some(&self.path)
    }
}

/// Returns the section and display name for a standard control ID (`V4L2_CID_*`
/// in `<linux/v4l2-controls.h>`). Other controls go under `Group::Other` with
/// the driver's name.
fn describe(id: u32, driver_name: &[u8]) -> (Group, String) {
    let (group, name) = match id {
        0x009a_090c => (Group::Focus, text::AUTOFOCUS),
        0x009a_090a => (Group::Focus, text::FOCUS_DISTANCE),
        0x009a_091c => (Group::Focus, text::FOCUS_ONCE),
        0x009a_0901 => (Group::Exposure, text::EXPOSURE_MODE),
        0x009a_0902 => (Group::Exposure, text::EXPOSURE_TIME),
        0x009a_0903 => (Group::Exposure, text::LOW_LIGHT_FRAME_RATE),
        0x0098_0912 => (Group::Exposure, text::AUTOMATIC_GAIN),
        0x0098_0913 => (Group::Exposure, text::GAIN),
        0x0098_091c => (Group::Exposure, text::BACKLIGHT_COMPENSATION),
        0x0098_0918 => (Group::Exposure, text::ANTI_FLICKER),
        0x0098_090c => (Group::WhiteBalance, text::AUTOMATIC_WHITE_BALANCE),
        0x0098_091a => (Group::WhiteBalance, text::COLOUR_TEMPERATURE),
        0x0098_0900 => (Group::Image, text::BRIGHTNESS),
        0x0098_0901 => (Group::Image, text::CONTRAST),
        0x0098_0902 => (Group::Image, text::SATURATION),
        0x0098_0903 => (Group::Image, text::HUE),
        0x0098_091b => (Group::Image, text::SHARPNESS),
        0x0098_0910 => (Group::Image, text::GAMMA),
        _ => return (Group::Other, v4l2::text(driver_name)),
    };
    (group, name.to_string())
}
