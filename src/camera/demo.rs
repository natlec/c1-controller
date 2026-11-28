//! A pretend camera for working on the UI without hardware.
//! Run with `C1_CONTROL_DEMO=1`. It offers the kinds of control an unlocked
//! Opal C1 does, including ones that depend on another.

use std::io;
use std::path::Path;

use super::{Camera, Control, Group, Kind};

pub const NAME: &str = "Demo Camera";

pub struct DemoCamera {
    controls: Vec<Control>,
}

const EXPOSURE_MODE: u32 = 3;
const EXPOSURE_TIME: u32 = 4;
const AUTO_FOCUS: u32 = 1;
const FOCUS_DISTANCE: u32 = 2;

impl DemoCamera {
    pub fn new() -> Self {
        let range = |id, name: &str, group, min, max, default| Control {
            id,
            name: name.into(),
            group,
            kind: Kind::Range { min, max, step: 1 },
            value: default,
            default,
            enabled: true,
        };
        let toggle = |id, name: &str, group| Control {
            id,
            name: name.into(),
            group,
            kind: Kind::Toggle,
            value: 1,
            default: 1,
            enabled: true,
        };
        let mut controls = vec![
            toggle(AUTO_FOCUS, "Autofocus", Group::Focus),
            range(FOCUS_DISTANCE, "Focus Distance", Group::Focus, 0, 255, 120),
            Control {
                id: EXPOSURE_MODE,
                name: "Exposure Mode".into(),
                group: Group::Exposure,
                kind: Kind::Choice(vec![(1, "Manual Mode".into()), (3, "Aperture Priority Mode".into())]),
                value: 3,
                default: 3,
                enabled: true,
            },
            range(EXPOSURE_TIME, "Exposure Time", Group::Exposure, 10, 330, 200),
            range(5, "Gain", Group::Exposure, 100, 1600, 100),
            toggle(6, "Automatic White Balance", Group::WhiteBalance),
            range(7, "Brightness", Group::Image, 0, 255, 128),
            range(8, "Contrast", Group::Image, 0, 100, 50),
            range(9, "Saturation", Group::Image, 0, 100, 50),
            range(10, "Sharpness", Group::Image, 0, 4, 1),
        ];
        controls[1].enabled = false;
        controls[3].enabled = false;
        Self { controls }
    }
}

impl Camera for DemoCamera {
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        Ok(self.controls.clone())
    }

    fn set(&mut self, id: u32, value: i64) -> io::Result<()> {
        let control = self
            .controls
            .iter_mut()
            .find(|c| c.id == id && c.enabled)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EACCES))?;
        control.value = value;
        // Each manual value is only adjustable with its automatic mode off.
        let follower = match id {
            EXPOSURE_MODE => Some((EXPOSURE_TIME, value == 1)),
            AUTO_FOCUS => Some((FOCUS_DISTANCE, value == 0)),
            _ => None,
        };
        if let Some((follower, enabled)) = follower {
            for c in self.controls.iter_mut().filter(|c| c.id == follower) {
                c.enabled = enabled;
            }
        }
        Ok(())
    }

    fn video_device(&self) -> Option<&Path> {
        None
    }
}
