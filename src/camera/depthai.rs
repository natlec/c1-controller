//! What the boot ROM is given: a short header carrying the board
//! configuration, then the DepthAI firmware.
//!
//! The header follows c1-tune by Ryan Kirkman (MIT licence), and the test
//! uses its reference bytes. Change nothing here without a reference to
//! check against.

/// `BoardConfig` in libnop encoding.
const BOARD_CONFIG: [u8; 29] = [
    0xb9, 0x08, // structure of 8
    0xb9, 0x05, // USB: structure of 5
    0x81, 0xe7, 0x03, // vendor ID 03e7
    0x81, 0x3b, 0xf6, // product ID f63b
    0x81, 0xe7, 0x03, // vendor ID when booted from flash
    0x81, 0x3d, 0xf6, // product ID when booted from flash
    0x04, // SuperSpeed
    0xb9, 0x01, 0x00, // network: structure of 1, default MTU
    0xba, 0x00, // no sysctl settings
    0xbe, // watchdog timeout: the firmware's default
    0xbe, // watchdog initial delay: the firmware's default
    0xbb, 0x00, // no GPIO settings
    0xbb, 0x00, // no UART settings
    0x01, // present as a UVC webcam
];

/// The image to upload to the boot ROM.
pub fn boot_image(firmware: &[u8]) -> Vec<u8> {
    image(&BOARD_CONFIG, firmware)
}

fn image(config: &[u8], firmware: &[u8]) -> Vec<u8> {
    const PREAMBLE: [u8; 41] = [
        0x4d, 0x41, 0x32, 0x78, 0x9a, 0xa8, 0x00, 0x32, 0x20, 0xad, 0xde, 0xd0, 0xf1, 0x9a, 0x9c, 0x00, 0x32, 0x20,
        0xff, 0xff, 0xff, 0xff, 0x9a, 0xa8, 0x00, 0x32, 0x20, 0xad, 0xde, 0xd0, 0xf1, 0x9a, 0xa4, 0x00, 0x32, 0x20,
        0x01, 0x00, 0x00, 0x00, 0x8a,
    ];
    // The configuration follows twelve bytes of its own header and is padded
    // to whole 32-bit words.
    let words = (12 + config.len()).div_ceil(4);
    let padding = words * 4 - 12 - config.len();
    let checksum = config
        .iter()
        .fold(5381u32, |sum, &byte| sum.wrapping_mul(33).wrapping_add(byte.into()));

    let mut out = Vec::with_capacity(PREAMBLE.len() + 6 + words * 4 + firmware.len());
    out.extend_from_slice(&PREAMBLE);
    out.extend_from_slice(&0x7801_0000u32.to_le_bytes());
    out.extend_from_slice(&(words as u16).to_le_bytes());
    out.extend_from_slice(&0x21ea_17e6u32.to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(&(config.len() as u32).to_le_bytes());
    out.extend_from_slice(config);
    out.resize(out.len() + padding, 0);
    out.extend_from_slice(firmware);
    out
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

    /// c1-tune's reference: UVC on and the watchdog off (a timeout of zero).
    /// This program keeps the watchdog, which is the only byte that differs.
    #[test]
    fn header_matches_reference() {
        let mut watchdog_off = BOARD_CONFIG;
        assert_eq!(watchdog_off[22], 0xbe);
        watchdog_off[22] = 0x00;
        assert_eq!(
            image(&watchdog_off, &[]),
            hex(
                "4D4132789AA8003220ADDED0F19A9C003220FFFFFFFF9AA8003220ADDED0F19AA4003220010000008A00000178
                 0B00E617EA21CD856B041D000000B908B90581E703813BF681E703813DF604B90100BA0000BEBB00BB0001000000"
            )
        );
    }

    #[test]
    fn firmware_follows_the_padded_header() {
        let image = boot_image(&[0xaa, 0xbb]);
        assert_eq!(image.len(), 41 + 6 + 44 + 2);
        assert_eq!(image[image.len() - 5..], [0, 0, 0, 0xaa, 0xbb]);
    }
}
