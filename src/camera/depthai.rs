//! The boot image uploaded to the camera's boot ROM: a header carrying the
//! board configuration, followed by the DepthAI firmware.
//!
//! The header format follows c1-tune by Ryan Kirkman (MIT licence) and is
//! tested against its reference bytes. The boot ROM gives no diagnostics for a
//! malformed image, so do not change the encoding without a reference to test
//! against.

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

/// Builds the image to upload to the boot ROM.
pub fn boot_image(firmware: &[u8]) -> Vec<u8> {
    image(&BOARD_CONFIG, firmware)
}

fn image(config: &[u8], firmware: &[u8]) -> Vec<u8> {
    const PREAMBLE: [u8; 41] = [
        0x4d, 0x41, 0x32, 0x78, 0x9a, 0xa8, 0x00, 0x32, 0x20, 0xad, 0xde, 0xd0,
        0xf1, 0x9a, 0x9c, 0x00, 0x32, 0x20, 0xff, 0xff, 0xff, 0xff, 0x9a, 0xa8,
        0x00, 0x32, 0x20, 0xad, 0xde, 0xd0, 0xf1, 0x9a, 0xa4, 0x00, 0x32, 0x20,
        0x01, 0x00, 0x00, 0x00, 0x8a,
    ];
    // The configuration is preceded by a 12-byte header of its own and padded
    // to a multiple of four bytes.
    let words = (12 + config.len()).div_ceil(4);
    let padding = words * 4 - 12 - config.len();
    let checksum = config.iter().fold(5381u32, |sum, &byte| {
        sum.wrapping_mul(33).wrapping_add(byte.into())
    });

    let mut out =
        Vec::with_capacity(PREAMBLE.len() + 6 + words * 4 + firmware.len());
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

/// Patches the firmware's UVC descriptors so the webcam advertises only
/// `(width, height)`, which must be one of the sizes it already offers. Returns
/// the number of frame descriptors rewritten.
///
/// The firmware picks its output size from the index of the frame descriptor
/// the host selects (4K, 1440p, 1080p, 720p, in that order) and only streams if
/// that matches the pipeline. Overwriting every frame descriptor with the
/// chosen one means any request selects the size the pipeline produces. The
/// firmware contains one copy of the descriptors per USB speed.
pub fn patch_frame_sizes(
    firmware: &mut [u8],
    (width, height): (u16, u16),
) -> usize {
    // The start of the NV12 format descriptor. Four frame descriptors follow
    // it.
    const FORMAT: [u8; 9] =
        [0x1b, 0x24, 0x04, 0x01, 0x04, b'N', b'V', b'1', b'2'];
    const FORMAT_LENGTH: usize = 0x1b;
    const FRAME_LENGTH: usize = 0x1e;
    // wWidth and wHeight are little-endian at offset 5 of a frame descriptor.
    let [w0, w1] = width.to_le_bytes();
    let [h0, h1] = height.to_le_bytes();
    let size = [w0, w1, h0, h1];

    let mut patched = 0;
    let mut from = 0;
    while let Some(found) = firmware[from..]
        .windows(FORMAT.len())
        .position(|window| window == FORMAT)
    {
        let format = from + found;
        from = format + FORMAT.len();
        // Collect the frame descriptors with indices 1 to 4, stopping at the
        // first that does not look like one.
        let frames: Vec<usize> = (0..4)
            .map(|index| (index, format + FORMAT_LENGTH + index * FRAME_LENGTH))
            .take_while(|&(index, at)| {
                let frame = firmware.get(at..at + FRAME_LENGTH);
                frame.is_some_and(|f| {
                    f[..3] == [0x1e, 0x24, 0x05]
                        && usize::from(f[3]) == index + 1
                })
            })
            .map(|(_, at)| at)
            .collect();
        let Some(&source) =
            frames.iter().find(|&&at| firmware[at + 5..at + 9] == size)
        else {
            continue;
        };
        for at in frames {
            if at != source {
                firmware.copy_within(source..source + FRAME_LENGTH, at);
                patched += 1;
            }
        }
    }
    patched
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> =
            text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        digits
            .chunks(2)
            .map(|pair| {
                u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16)
                    .unwrap()
            })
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

    /// A made-up descriptor block: padding, the format, then four frames.
    #[test]
    fn frame_sizes_all_become_1080p() {
        let mut firmware = vec![0xee; 64];
        firmware.extend(hex("1B2404 0104 4E563132"));
        firmware.resize(64 + 0x1b, 0);
        for (index, (width, height)) in
            [(3840u16, 2160u16), (2560, 1440), (1920, 1080), (1280, 720)]
                .into_iter()
                .enumerate()
        {
            let mut frame = [index as u8; 0x1e];
            frame[..4].copy_from_slice(&[0x1e, 0x24, 0x05, index as u8 + 1]);
            frame[5..7].copy_from_slice(&width.to_le_bytes());
            frame[7..9].copy_from_slice(&height.to_le_bytes());
            firmware.extend(frame);
        }
        let before = firmware.clone();
        let first = 64 + 0x1b;
        assert_eq!(patch_frame_sizes(&mut firmware, (1920, 1080)), 3);
        assert_eq!(firmware.len(), before.len());
        assert_eq!(firmware[..first], before[..first]);
        for frame in firmware[first..].chunks(0x1e) {
            assert_eq!(frame, &before[first + 2 * 0x1e..first + 3 * 0x1e]);
        }
        assert_eq!(patch_frame_sizes(&mut firmware, (1920, 1080)), 0);
    }

    #[test]
    fn frame_patch_survives_a_cut_off_block() {
        let mut firmware = hex("1B2404 0104 4E563132");
        assert_eq!(patch_frame_sizes(&mut firmware, (1920, 1080)), 0);
        firmware.resize(0x1b + 10, 0);
        assert_eq!(patch_frame_sizes(&mut firmware, (1920, 1080)), 0);
    }

    #[test]
    fn frame_sizes_can_become_any_size_on_offer_and_no_other() {
        let block = || {
            let mut firmware = hex("1B2404 0104 4E563132");
            firmware.resize(0x1b, 0);
            for (index, (width, height)) in
                [(3840u16, 2160u16), (2560, 1440), (1920, 1080), (1280, 720)]
                    .into_iter()
                    .enumerate()
            {
                let mut frame = [0; 0x1e];
                frame[..4].copy_from_slice(&[
                    0x1e,
                    0x24,
                    0x05,
                    index as u8 + 1,
                ]);
                frame[5..7].copy_from_slice(&width.to_le_bytes());
                frame[7..9].copy_from_slice(&height.to_le_bytes());
                firmware.extend(frame);
            }
            firmware
        };
        for (position, size) in crate::settings::SIZES.into_iter().enumerate() {
            let mut firmware = block();
            assert_eq!(patch_frame_sizes(&mut firmware, size), 3);
            // Every entry now carries the chosen one's number and size.
            for frame in firmware[0x1b..].chunks(0x1e) {
                assert_eq!(frame[3] as usize, position + 1);
                assert_eq!(frame[5..7], size.0.to_le_bytes());
            }
        }
        let mut firmware = block();
        assert_eq!(patch_frame_sizes(&mut firmware, (640, 480)), 0);
        assert_eq!(firmware, block());
    }
}
