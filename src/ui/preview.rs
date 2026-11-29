//! The live preview: frames are captured from a V4L2 device and converted to
//! RGB on a separate thread, then handed to the UI thread as textures.

use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use futures_channel::mpsc;
use futures_util::StreamExt;
use gtk::prelude::*;
use gtk::{gdk, glib};

use super::convert;
use crate::linux::v4l2::{self, Pod};

/// Frames wider than this are converted at half size.
const FULL_SIZE_LIMIT: u32 = 1920;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mode {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
}

impl Mode {
    pub fn label(&self) -> String {
        let format = match self.fourcc {
            v4l2::PIX_FMT_MJPEG => "MJPEG".to_string(),
            other => String::from_utf8_lossy(&other.to_le_bytes()).into_owned(),
        };
        format!("{} × {} · {}", self.width, self.height, format)
    }
}

/// Lists the modes of `path` that the preview can display, largest first.
pub fn modes(path: &Path) -> Vec<Mode> {
    let Ok(file) = v4l2::open(path) else { return Vec::new() };
    let fd = file.as_raw_fd();
    let mut out = Vec::new();
    for format_index in 0.. {
        let mut desc = v4l2::FmtDesc::zeroed();
        desc.index = format_index;
        desc.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
        if v4l2::ioctl(fd, &v4l2::ENUM_FMT, &mut desc).is_err() {
            break;
        }
        let supported =
            [v4l2::PIX_FMT_NV12, v4l2::PIX_FMT_YUYV, v4l2::PIX_FMT_MJPEG];
        if !supported.contains(&desc.pixelformat) {
            continue;
        }
        for size_index in 0.. {
            let mut size = v4l2::FrmSizeEnum::zeroed();
            size.index = size_index;
            size.pixel_format = desc.pixelformat;
            if v4l2::ioctl(fd, &v4l2::ENUM_FRAMESIZES, &mut size).is_err()
                || size.type_ != v4l2::FRMSIZE_TYPE_DISCRETE
            {
                break;
            }
            out.push(Mode {
                fourcc: desc.pixelformat,
                width: size.size[0],
                height: size.size[1],
            });
        }
    }
    // Prefer uncompressed formats, which need no decoding and are what the C1
    // offers.
    out.sort_by_key(|m| {
        (m.fourcc == v4l2::PIX_FMT_MJPEG, std::cmp::Reverse(m.width * m.height))
    });
    out.dedup();
    out
}

pub enum Event {
    Frame(gdk::Texture),
    Stopped(String),
}

/// A running preview. Dropping it stops the stream and joins the capture
/// thread, so the device is closed by the time `drop` returns.
pub struct Preview {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    events: Option<glib::JoinHandle<()>>,
}

impl Preview {
    pub fn start(
        path: &Path,
        mode: Mode,
        mut on_event: impl FnMut(Event) + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        // True while the UI thread has a frame it has not displayed yet. The
        // capture thread drops frames in the meantime instead of queueing them.
        let pending = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::unbounded();

        let thread = {
            let (path, stop, pending) =
                (path.to_path_buf(), stop.clone(), pending.clone());
            std::thread::spawn(move || {
                if let Err(err) = capture(&path, mode, &stop, &pending, &tx) {
                    let _ = tx.unbounded_send(Event::Stopped(explain(&err)));
                }
            })
        };

        let events = glib::spawn_future_local(async move {
            while let Some(event) = rx.next().await {
                pending.store(false, Ordering::Release);
                on_event(event);
            }
        });

        Self { stop, thread: Some(thread), events: Some(events) }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(events) = self.events.take() {
            events.abort();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("the camera refused this format")]
    FormatRefused,
    #[error(transparent)]
    Io(#[from] io::Error),
}

fn explain(err: &Error) -> String {
    let code = match err {
        Error::Io(err) => err.raw_os_error(),
        Error::FormatRefused => None,
    };
    match code {
        Some(libc::EBUSY) => {
            "The camera is in use by another app.\nControls still work.".into()
        }
        Some(libc::ENODEV) => "The camera was disconnected.".into(),
        Some(libc::EACCES) => "No permission to open the camera.".into(),
        _ => format!("Preview unavailable: {err}"),
    }
}

fn capture(
    path: &Path,
    mode: Mode,
    stop: &AtomicBool,
    pending: &AtomicBool,
    tx: &mpsc::UnboundedSender<Event>,
) -> Result<(), Error> {
    const BUFFERS: u32 = 3;
    let mut capture = v4l2::Capture::start(
        path,
        mode.fourcc,
        (mode.width, mode.height),
        BUFFERS,
    )?;
    let pix = capture.format();
    if pix.pixelformat != mode.fourcc {
        return Err(Error::FormatRefused);
    }

    let matrix = convert::Matrix::for_format(&pix);
    let step = if pix.width > FULL_SIZE_LIMIT { 2 } else { 1 };
    let (width, height, stride) =
        (pix.width as usize, pix.height as usize, pix.bytesperline as usize);
    let convert = |data: &[u8]| match pix.pixelformat {
        v4l2::PIX_FMT_NV12 => {
            convert::nv12(data, width, height, stride, step, &matrix)
                .map(texture)
        }
        v4l2::PIX_FMT_YUYV => {
            convert::yuyv(data, width, height, stride, step, &matrix)
                .map(texture)
        }
        _ => gdk::Texture::from_bytes(&glib::Bytes::from(data)).ok(),
    };

    while !stop.load(Ordering::Acquire) {
        if !capture.wait(100)? {
            continue;
        }
        // A frame is dropped if it is corrupt or the UI thread has not
        // displayed the previous one.
        let texture = capture.frame(|data| {
            data.filter(|_| !pending.load(Ordering::Acquire)).and_then(convert)
        })?;
        if let Some(texture) = texture.flatten() {
            pending.store(true, Ordering::Release);
            if tx.unbounded_send(Event::Frame(texture)).is_err() {
                break;
            }
        }
    }
    Ok(())
}

fn texture(rgb: convert::Rgb) -> gdk::Texture {
    let stride = rgb.width * 3;
    gdk::MemoryTexture::new(
        rgb.width as i32,
        rgb.height as i32,
        gdk::MemoryFormat::R8g8b8,
        &glib::Bytes::from_owned(rgb.data),
        stride,
    )
    .upcast()
}
