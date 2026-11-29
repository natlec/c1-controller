//! The live preview: a GStreamer pipeline that takes the camera's video from
//! PipeWire and draws it into a [`gdk::Paintable`].
//!
//! PipeWire owns the video device, so the preview shares the camera with
//! other PipeWire clients and never holds the device open itself.

use std::cell::{Cell, RefCell};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gst::prelude::*;
use gtk::gdk::prelude::PaintableExt;
use gtk::{gdk, glib};

use crate::linux::v4l2::{self, Pod};

/// PipeWire lists a camera a moment after its video device appears. The
/// preview looks for it this often, this many times, before giving up.
const SEARCH_INTERVAL: Duration = Duration::from_millis(250);
const SEARCH_ATTEMPTS: u32 = 20;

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
    /// The first frame has arrived. The paintable shows the video from now
    /// on.
    Showing(gdk::Paintable),
    Stopped(String),
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("GStreamer could not start: {0}")]
    Init(#[from] glib::Error),
    #[error("PipeWire does not list this camera")]
    NotListed,
    #[error("a GStreamer plugin is missing: {0}")]
    Element(#[from] glib::BoolError),
    #[error("the pipeline did not start")]
    State(#[from] gst::StateChangeError),
}

/// A preview that is starting or running. Dropping it stops the stream.
pub struct Preview(Rc<Shared>);

struct Shared {
    on_event: RefCell<Box<dyn FnMut(Event)>>,
    running: RefCell<Option<Running>>,
    /// The timer that looks for the camera in PipeWire, while it runs.
    search: RefCell<Option<glib::SourceId>>,
}

struct Running {
    pipeline: gst::Pipeline,
    _watch: gst::bus::BusWatchGuard,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Preview {
    /// Starts showing the video device at `path` in `mode`. Must be called
    /// on the UI thread, where `on_event` is also called.
    pub fn start(
        path: &Path,
        mode: Mode,
        on_event: impl FnMut(Event) + 'static,
    ) -> Self {
        let shared = Rc::new(Shared {
            on_event: RefCell::new(Box::new(on_event)),
            running: RefCell::default(),
            search: RefCell::default(),
        });
        match run(&shared, path, mode) {
            Err(Error::NotListed) => search(&shared, path.to_path_buf(), mode),
            started => shared.settle(started),
        }
        Self(shared)
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Some(search) = self.0.search.take() {
            search.remove();
        }
        self.0.running.take();
    }
}

impl Shared {
    fn emit(&self, event: Event) {
        (self.on_event.borrow_mut())(event);
    }

    /// Reports a failed start. A successful one is reported when its first
    /// frame arrives.
    fn settle(&self, started: Result<(), Error>) {
        if let Err(error) = started {
            self.emit(Event::Stopped(format!("Preview unavailable: {error}")));
        }
    }
}

/// Retries [`run`] on a timer until PipeWire lists the camera.
fn search(shared: &Rc<Shared>, path: PathBuf, mode: Mode) {
    let weak = Rc::downgrade(shared);
    let mut left = SEARCH_ATTEMPTS;
    let timer = glib::timeout_add_local(SEARCH_INTERVAL, move || {
        let Some(shared) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        left -= 1;
        match run(&shared, &path, mode) {
            Err(Error::NotListed) if left > 0 => glib::ControlFlow::Continue,
            started => {
                // Returning `Break` removes the timer.
                shared.search.take();
                shared.settle(started);
                glib::ControlFlow::Break
            }
        }
    });
    shared.search.replace(Some(timer));
}

/// Builds and starts the pipeline: PipeWire source, a filter that selects
/// `mode`, a JPEG decoder if the mode needs one, and the GTK sink.
fn run(shared: &Rc<Shared>, path: &Path, mode: Mode) -> Result<(), Error> {
    gst::init()?;
    let source = source(path)?;
    let (media, format) = match mode.fourcc {
        v4l2::PIX_FMT_MJPEG => ("image/jpeg", None),
        v4l2::PIX_FMT_YUYV => ("video/x-raw", Some("YUY2")),
        _ => ("video/x-raw", Some("NV12")),
    };
    let mut caps = gst::Caps::builder(media)
        .field("width", i32::try_from(mode.width).unwrap_or(i32::MAX))
        .field("height", i32::try_from(mode.height).unwrap_or(i32::MAX));
    if let Some(format) = format {
        caps = caps.field("format", format);
    }
    let filter = gst::ElementFactory::make("capsfilter")
        .property("caps", caps.build())
        .build()?;
    let sink = gst::ElementFactory::make("gtk4paintablesink").build()?;
    let mut chain = vec![source, filter];
    if format.is_none() {
        chain.push(gst::ElementFactory::make("jpegdec").build()?);
    }
    chain.push(sink.clone());

    let pipeline = gst::Pipeline::new();
    pipeline.add_many(&chain)?;
    gst::Element::link_many(&chain)?;

    let paintable = sink.property::<gdk::Paintable>("paintable");
    paintable.connect_invalidate_contents({
        let (weak, shown) = (Rc::downgrade(shared), Cell::new(false));
        move |paintable| {
            if let Some(shared) =
                weak.upgrade().filter(|_| !shown.replace(true))
            {
                shared.emit(Event::Showing(paintable.clone()));
            }
        }
    });
    let watch =
        pipeline.bus().expect("a pipeline has a bus").add_watch_local({
            let weak = Rc::downgrade(shared);
            move |_, message| {
                if let Some(reason) = failure(message) {
                    stop(&weak, reason);
                }
                glib::ControlFlow::Continue
            }
        })?;
    // Stored before the state change, so that a failed start is torn down
    // by the same `Drop` as a running pipeline.
    shared
        .running
        .replace(Some(Running { pipeline: pipeline.clone(), _watch: watch }));
    if let Err(error) = pipeline.set_state(gst::State::Playing) {
        shared.running.take();
        return Err(error.into());
    }
    Ok(())
}

/// Returns a PipeWire source element for the video device at `path`.
fn source(path: &Path) -> Result<gst::Element, Error> {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Video/Source"), None);
    monitor.start()?;
    let devices = monitor.devices();
    monitor.stop();
    devices
        .iter()
        .filter(|device| {
            let node = device.properties().and_then(|properties| {
                properties.get::<String>("api.v4l2.path").ok()
            });
            node.as_deref().map(Path::new) == Some(path)
        })
        .filter_map(|device| device.create_element(None).ok())
        // The monitor can also list the device through GStreamer's own
        // V4L2 plugin.
        .find(|element| {
            element.factory().is_some_and(|f| f.name() == "pipewiresrc")
        })
        .ok_or(Error::NotListed)
}

/// Returns what to tell the user if `message` ends the stream.
fn failure(message: &gst::Message) -> Option<String> {
    match message.view() {
        gst::MessageView::Error(error) => {
            Some(format!("Preview stopped: {}", error.error().message()))
        }
        gst::MessageView::Eos(_) => {
            Some("The camera stopped sending video.".into())
        }
        _ => None,
    }
}

/// Tears the pipeline down and reports `reason`.
fn stop(shared: &Weak<Shared>, reason: String) {
    let Some(shared) = shared.upgrade() else { return };
    // Taken out before it is dropped: dropping the bus watch from inside its
    // own callback is not allowed.
    let running = shared.running.take();
    shared.emit(Event::Stopped(reason));
    if let Some(running) = running {
        glib::idle_add_local_once(move || drop(running));
    }
}
