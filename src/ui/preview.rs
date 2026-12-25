//! The live preview: a GStreamer pipeline that takes the camera's video from
//! PipeWire and draws it into a [`gdk::Paintable`].
//!
//! PipeWire owns the video device, so the preview shares the camera with
//! other PipeWire clients and never holds the device open itself.
//!
//! In a Flatpak sandbox PipeWire is reached through the camera portal (see
//! [`super::portal`]), which hands over a connection that only shows
//! cameras. Elsewhere the session's PipeWire socket is used directly.

use std::cell::{Cell, RefCell};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gst::prelude::*;
use gtk::gdk::prelude::PaintableExt;
use gtk::{gdk, glib};

use crate::linux::v4l2::{self, Pod};
use crate::strings::preview as text;

/// PipeWire lists a camera a moment after its video device appears. The
/// preview looks for it this often, this many times, before giving up.
const SEARCH_INTERVAL: Duration = Duration::from_millis(250);
const SEARCH_ATTEMPTS: u32 = 20;

/// Returns whether the application runs in a Flatpak sandbox.
pub fn sandboxed() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// How the preview reaches PipeWire.
pub enum Access {
    /// Through the session's PipeWire socket.
    Direct,
    /// Through a connection handed over by the camera portal. GStreamer
    /// duplicates the descriptor for each use, so it stays open here for as
    /// long as previews may be started.
    Portal(OwnedFd),
}

impl Access {
    fn descriptor(&self) -> Option<RawFd> {
        match self {
            Access::Direct => None,
            Access::Portal(connection) => Some(connection.as_raw_fd()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mode {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
}

impl Mode {
    pub fn label(&self) -> String {
        let format = match self.fourcc {
            v4l2::PIX_FMT_MJPEG => text::FORMAT_MJPEG.to_string(),
            other => String::from_utf8_lossy(&other.to_le_bytes()).into_owned(),
        };
        text::mode(self.width, self.height, &format)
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
    #[error("{}", text::no_gstreamer(.0))]
    Init(#[from] glib::Error),
    #[error("{}", text::NOT_LISTED)]
    NotListed,
    #[error("{}", text::NO_PROVIDER)]
    NoProvider,
    #[error("{}", text::missing_plugin(.0))]
    Element(#[from] glib::BoolError),
    #[error("{}", text::NOT_STARTED)]
    State(#[from] gst::StateChangeError),
}

/// A preview that is starting or running. Dropping it stops the stream.
pub struct Preview(Rc<Shared>);

struct Shared {
    access: Rc<Access>,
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
        access: Rc<Access>,
        path: &Path,
        mode: Mode,
        on_event: impl FnMut(Event) + 'static,
    ) -> Self {
        let shared = Rc::new(Shared {
            access,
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
            self.emit(Event::Stopped(text::unavailable(error)));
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
    let source = source(&shared.access, path)?;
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
fn source(access: &Access, path: &Path) -> Result<gst::Element, Error> {
    let provider =
        gst::DeviceProviderFactory::by_name("pipewiredeviceprovider")
            .ok_or(Error::NoProvider)?;
    let descriptor = access.descriptor();
    if let Some(descriptor) = descriptor {
        // Checked first: setting a property that does not exist panics.
        if provider.find_property("fd").is_none() {
            return Err(Error::NoProvider);
        }
        provider.set_property("fd", descriptor);
    }
    provider.start()?;
    let devices = provider.devices();
    provider.stop();

    let element = devices
        .iter()
        .filter(|device| {
            let node = device.properties().and_then(|properties| {
                properties.get::<String>("api.v4l2.path").ok()
            });
            node.as_deref().map(Path::new) == Some(path)
        })
        .find_map(|device| device.create_element(None).ok())
        .ok_or(Error::NotListed)?;
    // The element has to use the same connection the device was found on.
    if let Some(descriptor) = descriptor {
        element.set_property("fd", descriptor);
    }
    Ok(element)
}

/// Returns what to tell the user if `message` ends the stream.
fn failure(message: &gst::Message) -> Option<String> {
    match message.view() {
        gst::MessageView::Error(error) => {
            Some(text::stopped(error.error().message()))
        }
        gst::MessageView::Eos(_) => Some(text::ENDED.into()),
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

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    /// Streams the camera twice over a PipeWire connection that is passed
    /// in, as the camera portal's is, with the session's socket hidden.
    /// Needs a connected camera and PipeWire:
    ///
    /// ```text
    /// PIPEWIRE_REMOTE=/nonexistent cargo test -- --ignored --nocapture \\
    ///     passed_in_connection
    /// ```
    #[test]
    #[ignore = "needs a camera and PipeWire"]
    fn the_camera_streams_over_a_passed_in_connection() {
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
        let socket = Path::new(&runtime).join("pipewire-0");
        let connection = UnixStream::connect(socket).expect("no PipeWire");
        // With the usual socket hidden, only the passed-in connection can
        // reach PipeWire, so a pass shows that it was used.
        assert_eq!(
            std::env::var("PIPEWIRE_REMOTE").as_deref(),
            Ok("/nonexistent"),
            "run this test with PIPEWIRE_REMOTE=/nonexistent"
        );
        let access = Access::Portal(connection.into());

        gst::init().unwrap();
        let (_, path) = v4l2::capture_devices()
            .into_iter()
            .next()
            .expect("no video device");
        for round in 1..=2 {
            let source = source(&access, &path).expect("camera not found");
            source.set_property("num-buffers", 30i32);
            let filter = gst::ElementFactory::make("capsfilter")
                .property("caps", gst::Caps::builder("video/x-raw").build())
                .build()
                .unwrap();
            let sink = gst::ElementFactory::make("fakesink").build().unwrap();
            let pipeline = gst::Pipeline::new();
            let chain = [source, filter, sink];
            pipeline.add_many(&chain).unwrap();
            gst::Element::link_many(&chain).unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            let ended = pipeline.bus().unwrap().timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
            pipeline.set_state(gst::State::Null).unwrap();
            let ended = ended.expect("no frames within 20 s");
            assert!(
                matches!(ended.view(), gst::MessageView::Eos(_)),
                "round {round}: {ended:?}"
            );
            eprintln!("round {round}: 30 frames from {}", path.display());
        }
    }
}
