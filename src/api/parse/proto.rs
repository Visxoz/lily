//! Just enough protobuf to read fields out of YouTube's base64 tokens.

use std::ops::Range;

use base64::{Engine as _, engine::general_purpose as gp};

fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0;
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

/// Where protobuf field `number`'s value lies.
pub fn field(bytes: &[u8], number: u64) -> Option<Range<usize>> {
    let mut at = 0;
    while at < bytes.len() {
        let key = varint(bytes, &mut at)?;
        let start = at;
        let range = match key & 7 {
            0 => {
                varint(bytes, &mut at)?;
                start..at
            }
            1 => start..start.checked_add(8)?,
            2 => {
                let len = usize::try_from(varint(bytes, &mut at)?).ok()?;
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

/// `text` decoded by the base64 engine that encodes it back exactly.
pub fn unbase64(text: &[u8]) -> Option<(Vec<u8>, &'static gp::GeneralPurpose)> {
    [
        &gp::STANDARD,
        &gp::STANDARD_NO_PAD,
        &gp::URL_SAFE,
        &gp::URL_SAFE_NO_PAD,
    ]
    .into_iter()
    .find_map(|engine| {
        let bytes = engine.decode(text).ok()?;
        (engine.encode(&bytes).as_bytes() == text).then_some((bytes, engine))
    })
}

/// Field `number` of a URL's base64 protobuf, as text.
pub fn text_field(encoded: &str, number: u64) -> Option<String> {
    let (bytes, _) = unbase64(encoded.replace("%3D", "=").as_bytes())?;
    String::from_utf8(bytes.get(field(&bytes, number)?)?.to_vec()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_text_field_from_a_token() {
        let token = "GhhVQ2xtWFBmYVloWE9Zc05uX1FVeWhlV1E%3D";
        let own = "UClmXPfaYhXOYsNn_QUyheWQ";
        assert_eq!(text_field(token, 3).as_deref(), Some(own));
        assert_eq!(text_field(token, 4), None);
        assert_eq!(text_field("not base64!", 3), None);
    }

    #[test]
    fn refuses_fields_past_the_end() {
        assert_eq!(field(&[0x1a, 0x05, b'a'], 3), None, "a length past the end");
        assert_eq!(field(&[0x1a, 0x80], 3), None, "a cut-off varint");
        assert_eq!(field(&[0x0d, 1, 2], 1), None, "a fixed32 cut short");
        assert_eq!(field(&[0x0b], 1), None, "a group, never sent");
        assert_eq!(field(&[0x08, 0x96, 0x01, 0x12, 1, b'x'], 2), Some(5..6));
    }
}
