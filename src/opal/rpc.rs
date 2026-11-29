//! RPC requests to the DepthAI firmware.
//!
//! Requests are msgpack, encoded exactly as the firmware's own host library
//! (nlohmann::json) encodes them, so that every request is byte-identical to
//! one the firmware has been used with. Follows c1-tune by Ryan Kirkman (MIT
//! licence) and is tested against its reference bytes.

use std::collections::BTreeMap;

/// A msgpack value.
#[derive(Clone, PartialEq, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    /// Encoded as a 32-bit float when that is exact, otherwise 64-bit.
    Float(f64),
    Str(String),
    Array(Vec<Value>),
    /// Encoded with keys in byte order.
    Map(BTreeMap<&'static str, Value>),
    /// Bytes that are already valid msgpack, emitted as they are.
    Raw(Vec<u8>),
}

impl Value {
    pub fn map<const N: usize>(entries: [(&'static str, Value); N]) -> Self {
        Value::Map(BTreeMap::from(entries))
    }

    pub fn str(text: &str) -> Self {
        Value::Str(text.to_string())
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Value::Null => out.push(0xc0),
            Value::Bool(value) => out.push(if *value { 0xc3 } else { 0xc2 }),
            Value::Int(value) => integer(out, *value),
            Value::Float(value) => {
                let single = *value as f32;
                if f64::from(single) == *value {
                    out.push(0xca);
                    out.extend_from_slice(&single.to_be_bytes());
                } else {
                    out.push(0xcb);
                    out.extend_from_slice(&value.to_be_bytes());
                }
            }
            Value::Str(text) => string(out, text),
            Value::Array(items) => {
                length(out, items.len(), 0x90, 0xdc);
                for item in items {
                    item.encode(out);
                }
            }
            Value::Map(entries) => {
                length(out, entries.len(), 0x80, 0xde);
                for (key, value) in entries {
                    string(out, key);
                    value.encode(out);
                }
            }
            Value::Raw(bytes) => out.extend_from_slice(bytes),
        }
    }
}

fn integer(out: &mut Vec<u8>, value: i64) {
    if let Ok(v) = u8::try_from(value) {
        if v >= 0x80 {
            out.push(0xcc);
        }
        out.push(v);
    } else if let Ok(v) = u16::try_from(value) {
        out.push(0xcd);
        out.extend_from_slice(&v.to_be_bytes());
    } else if let Ok(v) = u32::try_from(value) {
        out.push(0xce);
        out.extend_from_slice(&v.to_be_bytes());
    } else if value >= 0 {
        out.push(0xcf);
        out.extend_from_slice(&value.to_be_bytes());
    } else if value >= -32 {
        out.push(value as u8);
    } else if let Ok(v) = i8::try_from(value) {
        out.push(0xd0);
        out.extend_from_slice(&v.to_be_bytes());
    } else if let Ok(v) = i16::try_from(value) {
        out.push(0xd1);
        out.extend_from_slice(&v.to_be_bytes());
    } else if let Ok(v) = i32::try_from(value) {
        out.push(0xd2);
        out.extend_from_slice(&v.to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

fn string(out: &mut Vec<u8>, text: &str) {
    match text.len() {
        n @ 0..32 => out.push(0xa0 | n as u8),
        n @ 32..256 => out.extend_from_slice(&[0xd9, n as u8]),
        n => {
            out.push(0xda);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
    }
    out.extend_from_slice(text.as_bytes());
}

/// Encodes the element count of an array or map. `short` and `long` are the
/// type bytes for the one-byte and three-byte forms. No request has more than
/// 65535 elements, the limit of the latter.
fn length(out: &mut Vec<u8>, count: usize, short: u8, long: u8) {
    if count < 16 {
        out.push(short | count as u8);
    } else {
        out.push(long);
        out.extend_from_slice(&(count as u16).to_be_bytes());
    }
}

/// Encodes a call to the firmware function `name`.
pub fn request(name: &str, arguments: Vec<Value>) -> Vec<u8> {
    let mut function = vec![0xcf];
    function.extend_from_slice(&hash(name).to_be_bytes());
    let arguments = if arguments.is_empty() {
        Value::Null
    } else {
        Value::Array(arguments)
    };
    let mut out = Vec::new();
    Value::Array(vec![
        Value::Int(1),
        Value::Int(1),
        Value::Raw(function),
        arguments,
    ])
    .encode(&mut out);
    out
}

/// The firmware identifies functions by this hash of their name.
fn hash(name: &str) -> u64 {
    name.bytes().fold(1125899906842597, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(byte.into())
    })
}

/// Returns whether a reply reports success: an array beginning `[1, 2, 1,
/// ...]`.
pub fn succeeded(reply: &[u8]) -> bool {
    matches!(reply, [0x93 | 0x94, _, _, 0x01, ..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_hash_matches_reference() {
        assert_eq!(hash("setLogLevel"), 0x8d4f_7389_1dca_a01d);
    }

    #[test]
    fn integers_and_floats_match_reference() {
        let mut out = Vec::new();
        let values = [-1, -33, 255, 65536].map(Value::Int).into_iter();
        Value::Array(
            values.chain([Value::Float(0.1), Value::Float(30.0)]).collect(),
        )
        .encode(&mut out);
        let expected = [
            &[0x96][..],
            &[0xff],
            &[0xd0, 0xdf],
            &[0xcc, 0xff],
            &[0xce, 0x00, 0x01, 0x00, 0x00],
            &[0xcb, 0x3f, 0xb9, 0x99, 0x99, 0x99, 0x99, 0x99, 0x9a],
            &[0xca, 0x41, 0xf0, 0x00, 0x00],
        ];
        assert_eq!(out, expected.concat());
    }

    #[test]
    fn replies() {
        assert!(succeeded(&[0x94, 0x01, 0x02, 0x01, 0xc3]));
        assert!(!succeeded(&[0x94, 0x01, 0x02, 0x00, 0xc3]));
        assert!(!succeeded(&[0x94, 0x01]));
        assert!(!succeeded(&[]));
    }
}
