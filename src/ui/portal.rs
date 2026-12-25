//! The desktop's camera portal, which gives a sandboxed application a PipeWire
//! connection on which only cameras are visible.
//!
//! The user is asked once whether the application may use cameras. Without
//! the portal the application would need access to the whole PipeWire socket,
//! which also carries the microphone and every other stream in the session.

use std::cell::Cell;
use std::os::fd::OwnedFd;

use futures_channel::oneshot;
use gtk::gio::prelude::*;
use gtk::{gio, glib};

use crate::strings::preview as text;

const BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const CAMERA: &str = "org.freedesktop.portal.Camera";
const REQUEST: &str = "org.freedesktop.portal.Request";
/// The `response` value of a request the user agreed to.
const GRANTED: u32 = 0;
/// Wait as long as the reply takes. The first call waits for the user.
const NO_TIMEOUT: i32 = i32::MAX;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", text::ACCESS_DENIED)]
    Denied,
    /// The portal could not be reached or answered with something
    /// unexpected.
    #[error("{}", text::no_portal(.0))]
    Portal(String),
}

impl From<glib::Error> for Error {
    fn from(error: glib::Error) -> Self {
        Error::Portal(error.message().to_string())
    }
}

/// Asks the camera portal for access and returns a PipeWire connection that
/// shows the cameras.
///
/// Resolves once the user has answered, which the portal remembers, so later
/// calls resolve at once.
pub async fn open_camera_remote() -> Result<OwnedFd, Error> {
    let bus = gio::bus_get_future(gio::BusType::Session).await?;

    // The portal answers through a `Response` signal on a request object.
    // Its path is derived from this connection's name and a token chosen
    // here, so the signal can be subscribed to before the call is made and
    // cannot be missed.
    let unique = bus.unique_name().ok_or_else(|| unexpected("no bus name"))?;
    let sender = unique.trim_start_matches(':').replace('.', "_");
    let token = format!("c1_controller_{}", glib::random_int());
    let request = format!("{OBJECT_PATH}/request/{sender}/{token}");

    let (answer, answered) = oneshot::channel();
    let answer = Cell::new(Some(answer));
    let _subscription = bus.subscribe_to_signal(
        Some(BUS_NAME),
        Some(REQUEST),
        Some("Response"),
        Some(&request),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            // The parameters are `(ua{sv})`: the response, then details.
            let response = signal.parameters.try_child_value(0);
            if let Some(answer) = answer.take() {
                let _ = answer.send(response.and_then(|r| r.get::<u32>()));
            }
        },
    );

    let options = glib::VariantDict::new(None);
    options.insert("handle_token", token.as_str());
    bus.call_future(
        Some(BUS_NAME),
        OBJECT_PATH,
        CAMERA,
        "AccessCamera",
        Some(&glib::Variant::tuple_from_iter([options.end()])),
        None,
        gio::DBusCallFlags::NONE,
        NO_TIMEOUT,
    )
    .await?;
    match answered.await {
        Ok(Some(GRANTED)) => {}
        Ok(Some(_)) => return Err(Error::Denied),
        Ok(None) | Err(_) => return Err(unexpected("no response")),
    }

    let options = glib::VariantDict::new(None);
    let (reply, descriptors) = bus
        .call_with_unix_fd_list_future(
            Some(BUS_NAME),
            OBJECT_PATH,
            CAMERA,
            "OpenPipeWireRemote",
            Some(&glib::Variant::tuple_from_iter([options.end()])),
            None,
            gio::DBusCallFlags::NONE,
            NO_TIMEOUT,
            None::<&gio::UnixFDList>,
        )
        .await?;
    // The reply is `(h)`: an index into the descriptors that came with it.
    let index = reply
        .try_child_value(0)
        .and_then(|handle| handle.get::<glib::variant::Handle>())
        .ok_or_else(|| unexpected("no descriptor index"))?;
    let descriptors = descriptors.ok_or_else(|| unexpected("no descriptor"))?;
    Ok(descriptors.get(index.0)?)
}

fn unexpected(what: &str) -> Error {
    Error::Portal(what.to_string())
}
