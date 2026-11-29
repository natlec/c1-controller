//! An encoder for libnop, the serialization DepthAI firmware uses for messages
//! and node properties.
//!
//! Each value is a prefix byte followed by a little-endian payload, using the
//! smallest encoding that holds the value. Follows c1-tune by Ryan Kirkman (MIT
//! licence) and is tested against its reference bytes.

pub fn uint(out: &mut Vec<u8>, value: u64) {
    if let Ok(v) = u8::try_from(value) {
        if v >= 0x80 {
            out.push(0x80);
        }
        out.push(v);
    } else if let Ok(v) = u16::try_from(value) {
        out.push(0x81);
        out.extend_from_slice(&v.to_le_bytes());
    } else if let Ok(v) = u32::try_from(value) {
        out.push(0x82);
        out.extend_from_slice(&v.to_le_bytes());
    } else {
        out.push(0x83);
        out.extend_from_slice(&value.to_le_bytes());
    }
}

pub fn sint(out: &mut Vec<u8>, value: i64) {
    if (-64..0x80).contains(&value) {
        out.push(value as u8);
    } else if let Ok(v) = i8::try_from(value) {
        out.push(0x84);
        out.extend_from_slice(&v.to_le_bytes());
    } else if let Ok(v) = i16::try_from(value) {
        out.push(0x85);
        out.extend_from_slice(&v.to_le_bytes());
    } else if let Ok(v) = i32::try_from(value) {
        out.push(0x86);
        out.extend_from_slice(&v.to_le_bytes());
    } else {
        out.push(0x87);
        out.extend_from_slice(&value.to_le_bytes());
    }
}

pub fn boolean(out: &mut Vec<u8>, value: bool) {
    out.push(value.into());
}

pub fn float(out: &mut Vec<u8>, value: f32) {
    out.push(0x88);
    out.extend_from_slice(&value.to_le_bytes());
}

pub fn string(out: &mut Vec<u8>, value: &str) {
    out.push(0xbd);
    uint(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

/// Encodes a structure header. The caller encodes the `members` that follow.
pub fn structure(out: &mut Vec<u8>, members: u8) {
    out.extend_from_slice(&[0xb9, members]);
}

/// Encodes a map from integers to integers.
pub fn int_map(out: &mut Vec<u8>, entries: &[(i64, i64)]) {
    out.push(0xbb);
    uint(out, entries.len() as u64);
    for &(key, value) in entries {
        sint(out, key);
        sint(out, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_widths_match_reference() {
        let mut out = Vec::new();
        for value in [-64, -65, 127, 128, -129, 40000] {
            sint(&mut out, value);
        }
        for value in [127, 128, 70000] {
            uint(&mut out, value);
        }
        let expected = [
            &[0xc0][..],
            &[0x84, 0xbf],
            &[0x7f],
            &[0x85, 0x80, 0x00],
            &[0x85, 0x7f, 0xff],
            &[0x86, 0x40, 0x9c, 0x00, 0x00],
            &[0x7f],
            &[0x80, 0x80],
            &[0x82, 0x70, 0x11, 0x01, 0x00],
        ];
        assert_eq!(out, expected.concat());
    }
}
