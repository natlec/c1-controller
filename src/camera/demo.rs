//! A pretend camera for working on the UI without hardware.
//! Run with `C1_CONTROL_DEMO=1`. It mirrors what an Opal C1 on stock
//! firmware reports, including autofocus and white balance being locked.

use std::io;
use std::path::Path;

use super::{Camera, Control, Group, Kind};

pub const NAME: &str = "Demo Camera";

pub struct DemoCamera {
    controls: Vec<Control>,
}

const EXPOSURE_MODE: u32 = 3;
const EXPOSURE_TIME: u32 = 4;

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
            enabled: false,
        };
        let mut controls = vec![
            toggle(1, "Autofocus", Group::Focus),
            range(2, "Focus Distance", Group::Focus, 0, 255, 120),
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
        if id == EXPOSURE_MODE {
            let manual = value == 1;
            for c in self.controls.iter_mut().filter(|c| c.id == EXPOSURE_TIME) {
                c.enabled = manual;
            }
        }
        Ok(())
    }

    fn video_device(&self) -> Option<&Path> {
        None
    }
}
