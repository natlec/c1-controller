//! The user interface: the window, its status icon and the live preview.
//!
//! Nothing here knows about a particular camera. The window is built from
//! what [`crate::camera`] reports.

mod convert;
pub mod preview;
mod tray;
mod window;

pub use window::{APP_ID, build};
