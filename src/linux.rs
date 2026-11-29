//! Devices as Linux presents them: USB for the camera's vendor interface
//! and V4L2 for video.
//!
//! All `unsafe` code in the crate is in [`v4l2`]. USB transfers go through
//! libusb.

pub mod usb;
pub mod v4l2;
