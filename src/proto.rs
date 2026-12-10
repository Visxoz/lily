//! Minimal protobuf wire reader/writer and base64url helper shared by API tokens,
//! SABR streaming, and Spotify canvas metadata.

use std::ops::Range;

use base64::{Engine as _, engine::general_purpose as gp};

/// Decoded wire value referencing the original input slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64(u64),
    Fixed32(u32),
}

/// Reads a protobuf base-128 varint, advancing `at`.
pub fn read_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Byte range of the first field matching `number`.
pub fn field_range(bytes: &[u8], number: u64) -> Option<Range<usize>> {
    let mut at = 0;
    while at < bytes.len() {
        let key = read_varint(bytes, &mut at)?;
        let start = at;
        let range = match key & 7 {
            0 => {
                read_varint(bytes, &mut at)?;
                start..at
            }
            1 => start..start.checked_add(8)?,
            2 => {
                let len = usize::try_from(read_varint(bytes, &mut at)?).ok()?;
                at..at.checked_add(len)?
            }
            5 => start..start.checked_add(4)?,
            _ => return None,
        };
        if range.end > bytes.len() {
            return None;
        }
        at = range.end;
        if key >> 3 == number {
            return Some(range);
        }
    }
    None
}

/// Parses every protobuf field in `bytes`, returning `None` on malformed input.
pub fn parse_fields(bytes: &[u8]) -> Option<Vec<(u64, Value<'_>)>> {
    let mut at = 0;
    let mut out = Vec::new();
    while at < bytes.len() {
        let tag = read_varint(bytes, &mut at)?;
        let field = tag >> 3;
        if field == 0 {
            return None;
        }
        let val = match tag & 7 {
            0 => Value::Varint(read_varint(bytes, &mut at)?),
            1 => {
                let end = at.checked_add(8)?;
                let raw: [u8; 8] = bytes.get(at..end)?.try_into().ok()?;
                at = end;
                Value::Fixed64(u64::from_le_bytes(raw))
            }
            2 => {
                let len = usize::try_from(read_varint(bytes, &mut at)?).ok()?;
                let end = at.checked_add(len)?;
                let slice = bytes.get(at..end)?;
                at = end;
                Value::Bytes(slice)
            }
            5 => {
                let end = at.checked_add(4)?;
                let raw: [u8; 4] = bytes.get(at..end)?.try_into().ok()?;
                at = end;
                Value::Fixed32(u32::from_le_bytes(raw))
            }
            _ => return None,
        };
        out.push((field, val));
    }
    Some(out)
}

pub fn push_varint(buf: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        buf.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

pub fn push_varint_field(buf: &mut Vec<u8>, field: u64, value: u64) {
    push_varint(buf, field << 3);
    push_varint(buf, value);
}

pub fn push_bytes_field(buf: &mut Vec<u8>, field: u64, data: &[u8]) {
    push_varint(buf, (field << 3) | 2);
    push_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

/// Decodes base64url (or standard base64), tolerating optional trailing `=` padding.
pub fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim_end_matches('=');
    gp::URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| gp::STANDARD_NO_PAD.decode(trimmed))
        .ok()
}
