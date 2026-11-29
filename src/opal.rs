//! The Opal C1's vendor USB interface: boot stage detection, firmware
//! loading, and the session with running DepthAI firmware.
//!
//! The camera is built around an Intel Movidius Myriad X. Each boot stage
//! enumerates as a different USB product, with a new device number each
//! time:
//!
//! ```text
//! factory app --reboot request--> bootloader --USB_ROM_BOOT--> boot ROM
//!      ^                              |                           |
//!      +-------(12 s timeout)---------+                    (upload image)
//!                                                                 v
//!                                                             firmware
//! ```
//!
//! Nothing here writes to the camera's flash. The firmware runs from RAM and
//! is gone after a power cycle.
//!
//! [`stage`] finds the camera and loads firmware into it, [`session`] talks
//! to the running firmware, and [`mod@hand_back`] returns the camera to its
//! factory app. The other submodules are the protocol underneath: [`xlink`]
//! is the transport, and [`image`], [`pipeline`], [`rpc`], [`control`] and
//! [`libnop`] encode what is sent over it.

use std::io;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

mod control;
mod hand_back;
pub mod image;
mod libnop;
mod pipeline;
mod rpc;
mod session;
mod stage;
mod xlink;

pub use hand_back::{
    NotRestored, hand_back, leave_firmware, repair, restore_factory_unless,
};
// Used from outside this module only by tests.
#[cfg(test)]
pub use hand_back::{restore_factory, start_stream};
pub use session::Session;
#[cfg(test)]
pub use stage::Stage;
pub use stage::{
    Reboots, VIDEO_NAME, find, load_firmware, reboot_to_bootloader,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A device node could not be opened, or a transfer outside an XLink
    /// connection failed.
    #[error("USB error")]
    Usb(#[from] io::Error),
    #[error(transparent)]
    Link(#[from] xlink::Error),
    #[error("could not connect to the firmware")]
    Connect(#[source] Box<Error>),
    #[error("the bootloader did not restart into the boot ROM")]
    StillBootloader,
    #[error(
        "the camera did not reach its boot ROM; unplug it and plug it back in"
    )]
    NoBootRom,
    #[error("the camera did not start the firmware")]
    NoFirmware,
    /// The firmware acknowledged the pipeline but never logged
    /// `CAMERA_STARTED`.
    ///
    /// In this state no video is produced and the firmware reboots when a
    /// UVC stream is next stopped. Loading the firmware again clears it.
    #[error("the firmware did not start its camera")]
    Stalled,
    /// The firmware answered an RPC with a failure. `text` is whatever
    /// printable text the reply held.
    #[error("the camera refused {call}: {text}")]
    Refused { call: &'static str, text: String },
}

impl Error {
    /// Returns the error from the system call that failed, if one did.
    fn os(&self) -> Option<&io::Error> {
        match self {
            Error::Usb(error) | Error::Link(xlink::Error::Usb(error)) => {
                Some(error)
            }
            _ => None,
        }
    }

    /// Returns whether the user lacks access to the camera's USB device
    /// node.
    pub fn permission_denied(&self) -> bool {
        self.os().is_some_and(|error| {
            error.kind() == io::ErrorKind::PermissionDenied
        })
    }

    /// Returns whether this is an error a USB device produces as it
    /// disconnects.
    pub fn disconnected(&self) -> bool {
        let code = self.os().and_then(io::Error::raw_os_error);
        matches!(code, Some(libc::ESHUTDOWN | libc::ENODEV | libc::EPROTO))
    }

    /// Returns whether this is an error a device can produce while it is
    /// appearing or disconnecting, and that may not recur on a retry.
    fn transient(&self) -> bool {
        use io::ErrorKind::{NotFound, PermissionDenied, TimedOut};
        if matches!(self, Error::Link(xlink::Error::TimedOut)) {
            return true;
        }
        let Some(error) = self.os() else { return false };
        matches!(error.kind(), TimedOut | NotFound | PermissionDenied)
            || matches!(
                error.raw_os_error(),
                Some(
                    libc::ESHUTDOWN
                        | libc::ENODEV
                        | libc::EPROTO
                        | libc::EIO
                        | libc::ENXIO
                        | libc::EBUSY
                )
            )
    }
}

/// How long a newly enumerated device is allowed to fail in transient ways.
///
/// A device that has just appeared can reject transfers (`ESHUTDOWN`), and
/// for an unprivileged user udev has not yet applied the access rule to its
/// node (`EACCES`).
const GRACE: Duration = Duration::from_secs(5);
const POLL_PAUSE: Duration = Duration::from_millis(50);

/// Prints a timestamped line to stderr if `C1_CONTROLLER_TRACE` is set.
/// `what` is only evaluated when tracing is on.
fn trace(what: impl FnOnce() -> String) {
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    let start = START.get_or_init(|| {
        std::env::var_os("C1_CONTROLLER_TRACE").map(|_| Instant::now())
    });
    if let Some(start) = start {
        eprintln!(
            "c1-controller: [{:8.3}] {}",
            start.elapsed().as_secs_f32(),
            what()
        );
    }
}

/// Fault injection for tests.
#[cfg(test)]
pub mod faults {
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::Error;

    /// The number of upcoming attempts to connect to the firmware that fail
    /// with `ESHUTDOWN`.
    pub static REFUSED_CONNECTIONS: AtomicU32 = AtomicU32::new(0);
    /// The number of upcoming firmware starts reported as stalled.
    pub static STALLED_STARTS: AtomicU32 = AtomicU32::new(0);

    /// Decrements `counter` if it is non-zero and returns whether it was.
    fn take(counter: &AtomicU32) -> bool {
        counter
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }

    pub fn stalled_start() -> bool {
        take(&STALLED_STARTS)
    }

    pub fn connection() -> Result<(), Error> {
        if take(&REFUSED_CONNECTIONS) {
            Err(Error::Usb(io::Error::from_raw_os_error(libc::ESHUTDOWN)))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
