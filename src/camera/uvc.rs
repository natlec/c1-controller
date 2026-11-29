//! A [`Camera`] backend for any UVC webcam, using the V4L2 controls the
//! uvcvideo driver exposes.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use super::{Camera, Control, Group, Kind};
use crate::v4l2::{self, Pod};

/// Lists video capture devices as `(name, path)`, in device-number order.
pub fn discover() -> Vec<(String, PathBuf)> {
    let Ok(dir) = std::fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut nodes: Vec<(u32, PathBuf)> = dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name.to_str()?.strip_prefix("video")?.parse().ok()?;
            Some((number, entry.path()))
        })
        .collect();
    nodes.sort();

    nodes
        .into_iter()
        .filter_map(|(_, path)| {
            let file = v4l2::open(&path).ok()?;
            let mut cap = v4l2::Capability::zeroed();
            v4l2::ioctl(file.as_raw_fd(), &v4l2::QUERYCAP, &mut cap).ok()?;
            // A UVC camera has a second node for metadata. Keep only nodes that
            // can capture and stream video.
            let caps = if cap.capabilities & v4l2::CAP_DEVICE_CAPS != 0 {
                cap.device_caps
            } else {
                cap.capabilities
            };
            let wanted = v4l2::CAP_VIDEO_CAPTURE | v4l2::CAP_STREAMING;
            (caps & wanted == wanted).then(|| (v4l2::text(&cap.card), path))
        })
        .collect()
}

/// A running video stream whose frames are discarded.
///
/// Used when the camera needs to be streaming but nothing displays the result
/// (see `opal::hand_back`). Dropping it stops the stream.
pub struct Stream {
    file: File,
    _buffers: Vec<v4l2::Mapping>,
}

impl Stream {
    /// Starts streaming NV12 at 1080p, or the nearest size the camera offers.
    /// Fails with `EBUSY` if another process is already streaming.
    pub fn start(path: &Path) -> io::Result<Self> {
        let file = v4l2::open(path)?;
        let fd = file.as_raw_fd();
        let mut pix = v4l2::PixFormat::zeroed();
        (pix.width, pix.height, pix.pixelformat) =
            (1920, 1080, v4l2::PIX_FMT_NV12);
        v4l2::ioctl(fd, &v4l2::S_FMT, &mut v4l2::Format::capture(pix))?;

        let mut request = v4l2::RequestBuffers::zeroed();
        (request.count, request.type_, request.memory) =
            (2, v4l2::BUF_TYPE_VIDEO_CAPTURE, v4l2::MEMORY_MMAP);
        v4l2::ioctl(fd, &v4l2::REQBUFS, &mut request)?;
        let mut buffers = Vec::new();
        for index in 0..request.count {
            let mut buffer = v4l2::Buffer::mmap_capture(index);
            v4l2::ioctl(fd, &v4l2::QUERYBUF, &mut buffer)?;
            buffers.push(v4l2::Mapping::new(
                &file,
                buffer.offset(),
                buffer.length as usize,
            )?);
            v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer)?;
        }
        let mut stream = v4l2::BUF_TYPE_VIDEO_CAPTURE as i32;
        v4l2::ioctl(fd, &v4l2::STREAMON, &mut stream)?;
        Ok(Self { file, _buffers: buffers })
    }

    /// Dequeues one frame and requeues its buffer. Returns false if no frame
    /// was ready.
    #[cfg(test)]
    pub fn skip_frame(&self) -> bool {
        let mut buffer = v4l2::Buffer::mmap_capture(0);
        let fd = self.file.as_raw_fd();
        v4l2::ioctl(fd, &v4l2::DQBUF, &mut buffer).is_ok()
            && v4l2::ioctl(fd, &v4l2::QBUF, &mut buffer).is_ok()
    }

    /// Returns whether a frame is ready to dequeue.
    pub fn has_frame(&self) -> bool {
        v4l2::wait_readable(self.file.as_raw_fd(), 0).unwrap_or(false)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut stream = v4l2::BUF_TYPE_VIDEO_CAPTURE as i32;
        let _ =
            v4l2::ioctl(self.file.as_raw_fd(), &v4l2::STREAMOFF, &mut stream);
    }
}

/// `V4L2_CID_EXPOSURE_AUTO`, its value for automatic exposure, and
/// `V4L2_CID_GAIN`.
pub const EXPOSURE_MODE: u32 = 0x009a_0901;
pub const EXPOSURE_AUTOMATIC: i64 = 0;
pub const GAIN: u32 = 0x0098_0913;

pub struct UvcCamera {
    file: File,
    path: PathBuf,
}

impl UvcCamera {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self { file: v4l2::open(path)?, path: path.to_path_buf() })
    }

    fn menu(&self, q: &v4l2::QueryCtrl) -> Vec<(i64, String)> {
        (q.minimum.max(0)..=q.maximum)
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
    fn controls(&mut self) -> io::Result<Vec<Control>> {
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
                Err(e) if out.is_empty() => return Err(e),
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

    fn set(&mut self, id: u32, value: i64) -> io::Result<()> {
        let value = i32::try_from(value)
            .map_err(|_| io::Error::from_raw_os_error(libc::ERANGE))?;
        let mut c = v4l2::Control { id, value };
        v4l2::ioctl(self.file.as_raw_fd(), &v4l2::S_CTRL, &mut c)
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
        0x009a_090c => (Group::Focus, "Autofocus"),
        0x009a_090a => (Group::Focus, "Focus Distance"),
        0x009a_091c => (Group::Focus, "Focus Once"),
        0x009a_0901 => (Group::Exposure, "Exposure Mode"),
        0x009a_0902 => (Group::Exposure, "Exposure Time"),
        0x009a_0903 => (Group::Exposure, "Lower Frame Rate in Low Light"),
        0x0098_0912 => (Group::Exposure, "Automatic Gain"),
        0x0098_0913 => (Group::Exposure, "Gain"),
        0x0098_091c => (Group::Exposure, "Backlight Compensation"),
        0x0098_0918 => (Group::Exposure, "Anti-Flicker"),
        0x0098_090c => (Group::WhiteBalance, "Automatic White Balance"),
        0x0098_091a => (Group::WhiteBalance, "Colour Temperature"),
        0x0098_0900 => (Group::Image, "Brightness"),
        0x0098_0901 => (Group::Image, "Contrast"),
        0x0098_0902 => (Group::Image, "Saturation"),
        0x0098_0903 => (Group::Image, "Hue"),
        0x0098_091b => (Group::Image, "Sharpness"),
        0x0098_0910 => (Group::Image, "Gamma"),
        _ => return (Group::Other, v4l2::text(driver_name)),
    };
    (group, name.to_string())
}
