//! Linux kernel interfaces: usbfs for the camera's vendor USB interface and
//! V4L2 for video devices.
//!
//! All `unsafe` code in the crate is in this module.

pub mod usbfs;
pub mod v4l2;
