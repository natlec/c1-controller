//! A fake camera for working on the UI without hardware. Selected by setting
//! `C1_CONTROL_DEMO`.
//!
//! It has the kinds of control an unlocked Opal C1 has, including controls that
//! are only enabled when another is in manual mode.

use std::path::Path;

use super::{Camera, Control, Error, Group};
use crate::strings::control as text;

pub struct DemoCamera {
    controls: Vec<Control>,
}

const EXPOSURE_MODE: u32 = 3;
const EXPOSURE_TIME: u32 = 4;
const AUTO_FOCUS: u32 = 1;
const FOCUS_DISTANCE: u32 = 2;

impl DemoCamera {
    pub fn new() -> Self {
        let range = |id, name, group, min, max, value| {
            Control::range(id, name, group, (min, max, 1), value)
        };
        let modes = vec![
            (1, text::EXPOSURE_MANUAL.into()),
            (3, text::EXPOSURE_APERTURE_PRIORITY.into()),
        ];
        let controls = vec![
            Control::toggle(AUTO_FOCUS, text::AUTOFOCUS, Group::Focus, true),
            range(
                FOCUS_DISTANCE,
                text::FOCUS_DISTANCE,
                Group::Focus,
                0,
                255,
                120,
            )
            .enabled_if(false),
            Control::choice(
                EXPOSURE_MODE,
                text::EXPOSURE_MODE,
                Group::Exposure,
                modes,
                3,
            ),
            range(
                EXPOSURE_TIME,
                text::EXPOSURE_TIME,
                Group::Exposure,
                10,
                330,
                200,
            )
            .enabled_if(false),
            range(5, text::GAIN, Group::Exposure, 100, 1600, 100),
            Control::toggle(
                6,
                text::AUTOMATIC_WHITE_BALANCE,
                Group::WhiteBalance,
                true,
            ),
            range(7, text::BRIGHTNESS, Group::Image, 0, 255, 128),
            range(8, text::CONTRAST, Group::Image, 0, 100, 50),
            range(9, text::SATURATION, Group::Image, 0, 100, 50),
            range(10, text::SHARPNESS, Group::Image, 0, 4, 1),
        ];
        Self { controls }
    }
}

impl Camera for DemoCamera {
    fn controls(&mut self) -> Result<Vec<Control>, Error> {
        Ok(self.controls.clone())
    }

    fn set(&mut self, id: u32, value: i64) -> Result<(), Error> {
        let control = self
            .controls
            .iter_mut()
            .find(|c| c.id == id && c.enabled)
            .ok_or(Error::Disabled)?;
        control.value = value;
        // A manual value is only enabled while its automatic mode is off.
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
