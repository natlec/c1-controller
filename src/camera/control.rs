//! Focus and white balance commands in the form the camera's DepthAI
//! firmware reads: a `RawCameraControl` in libnop encoding, followed by the
//! message type and the encoded length.
//!
//! The layout follows c1-tune by Ryan Kirkman (MIT licence), and the tests
//! use its reference bytes. The camera ignores a message with one wrong
//! byte, so change nothing here without a reference to check against.

use super::nop::{structure, uint};
use crate::settings::{Settings, WHITE_BALANCE_MAX, WHITE_BALANCE_MIN};

// Bit positions in the command mask.
const MOVE_LENS: u32 = 4;
const AWB_MODE: u32 = 8;
const AF_MODE: u32 = 26;
const WB_COLOR_TEMP: u32 = 49;

const AF_OFF: u8 = 0;
const AF_CONTINUOUS_VIDEO: u8 = 3;
const AWB_AUTO: u8 = 1;

const MESSAGE_TYPE_CAMERA_CONTROL: u32 = 5;

/// Autofocus on, or autofocus off with the lens at the saved position.
pub fn focus(settings: &Settings) -> Vec<u8> {
    let mut message = Message::default();
    message.set_focus(settings);
    message.encode()
}

/// Automatic white balance, or the saved manual value.
pub fn white_balance(settings: &Settings) -> Vec<u8> {
    let mut message = Message::default();
    message.set_white_balance(settings);
    message.encode()
}

/// Both settings in one message.
pub fn all(settings: &Settings) -> Vec<u8> {
    both(settings).encode()
}

/// Both settings as the bare structure a pipeline takes for the camera's
/// starting state.
pub fn initial(settings: &Settings) -> Vec<u8> {
    both(settings).structure()
}

fn both(settings: &Settings) -> Message {
    let mut message = Message::default();
    message.set_focus(settings);
    message.set_white_balance(settings);
    message
}

/// The structure with no commands in it.
#[cfg(test)]
pub fn untouched() -> Vec<u8> {
    Message::default().structure()
}

/// The fields of `RawCameraControl` this app sets. The firmware only reads
/// a field when its bit in `commands` is set.
struct Message {
    commands: u64,
    focus_mode: u8,
    lens_position: u8,
    white_balance_mode: u8,
    white_balance: u16,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            commands: 0,
            focus_mode: AF_CONTINUOUS_VIDEO,
            lens_position: 0,
            white_balance_mode: 0,
            white_balance: 0,
        }
    }
}

impl Message {
    fn set_focus(&mut self, settings: &Settings) {
        self.commands |= 1 << AF_MODE;
        if settings.auto_focus {
            self.focus_mode = AF_CONTINUOUS_VIDEO;
        } else {
            self.focus_mode = AF_OFF;
            self.commands |= 1 << MOVE_LENS;
            self.lens_position = settings.lens_position;
        }
    }

    fn set_white_balance(&mut self, settings: &Settings) {
        if settings.auto_white_balance {
            self.commands |= 1 << AWB_MODE;
            self.white_balance_mode = AWB_AUTO;
        } else {
            self.commands |= 1 << WB_COLOR_TEMP;
            self.white_balance = settings.white_balance.clamp(WHITE_BALANCE_MIN, WHITE_BALANCE_MAX);
        }
    }

    /// `RawCameraControl` in libnop encoding.
    fn structure(&self) -> Vec<u8> {
        let mut out = Vec::new();
        structure(&mut out, 29);
        uint(&mut out, self.commands);
        uint(&mut out, self.focus_mode.into());
        uint(&mut out, self.lens_position.into());
        zeros(&mut out, 3); // autofocus range ends, lens limit minimum
        uint(&mut out, 255); // lens limit maximum
        structure(&mut out, 3); // manual exposure
        zeros(&mut out, 3);
        for _ in 0..2 {
            structure(&mut out, 5); // exposure region, then focus region
            zeros(&mut out, 5);
        }
        uint(&mut out, self.white_balance_mode.into());
        zeros(&mut out, 15); // scene mode through to colour denoise
        uint(&mut out, self.white_balance.into());
        zeros(&mut out, 2); // low power frame counts
        out
    }

    /// The structure as a message: followed by its type and length.
    fn encode(&self) -> Vec<u8> {
        let mut out = self.structure();
        let length = out.len() as u32;
        out.extend_from_slice(&MESSAGE_TYPE_CAMERA_CONTROL.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out
    }
}

/// Members left at zero. Zero is one byte in every integer and boolean type.
fn zeros(out: &mut Vec<u8>, count: usize) {
    out.resize(out.len() + count, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    const REGIONS: &str = "b903000000 b9050000000000 b9050000000000";

    /// DepthAI's own `setManualFocus(130)`.
    #[test]
    fn move_lens_matches_reference() {
        let message = Message {
            commands: 1 << MOVE_LENS,
            lens_position: 130,
            ..Message::default()
        };
        let zeros = "00".repeat(19);
        assert_eq!(
            message.encode(),
            hex(&format!(
                "b91d 10 03 8082 000000 80ff {REGIONS} {zeros} 05000000 31000000"
            ))
        );
    }

    /// DepthAI's own `setManualWhiteBalance(4000)`.
    #[test]
    fn manual_white_balance_matches_reference() {
        let settings = Settings {
            auto_white_balance: false,
            white_balance: 4000,
            ..Settings::default()
        };
        let zeros = "00".repeat(16);
        assert_eq!(
            white_balance(&settings),
            hex(&format!(
                "b91d 830000000000000200 03 00 000000 80ff {REGIONS} {zeros} 81a00f 0000 05000000 3a000000"
            ))
        );
    }

    #[test]
    fn manual_focus_turns_autofocus_off_and_moves_the_lens() {
        let settings = Settings {
            auto_focus: false,
            lens_position: 255,
            ..Settings::default()
        };
        let zeros = "00".repeat(19);
        assert_eq!(
            focus(&settings),
            hex(&format!(
                "b91d 8210000004 00 80ff 000000 80ff {REGIONS} {zeros} 05000000 35000000"
            ))
        );
    }

    #[test]
    fn automatic_modes() {
        let settings = Settings::default();
        let zeros = "00".repeat(19);
        assert_eq!(
            focus(&settings),
            hex(&format!(
                "b91d 8200000004 03 00 000000 80ff {REGIONS} {zeros} 05000000 34000000"
            ))
        );
        let zeros = "00".repeat(18);
        assert_eq!(
            white_balance(&settings),
            hex(&format!(
                "b91d 810001 03 00 000000 80ff {REGIONS} 01 {zeros} 05000000 32000000"
            ))
        );
    }
}
