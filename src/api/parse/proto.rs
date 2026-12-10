//! Just enough protobuf to read and build YouTube's base64 tokens.

use base64::{Engine as _, engine::general_purpose as gp};

pub use crate::proto::field_range as field;
use crate::proto::{decode_base64url, push_bytes_field, push_varint_field};

/// `text` decoded, with the engine that encodes it back exactly.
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

/// Builds a Library continuation token for `browse_id`, sorted recently added or A to Z.
pub fn library_token(browse_id: &str, alphabetical: bool, with_extra: bool) -> String {
    let alpha = u64::from(alphabetical);
    let mut order = Vec::with_capacity(4);
    push_varint_field(&mut order, 1, alpha);
    push_varint_field(&mut order, 2, 1 - alpha);
    let mut nested = Vec::with_capacity(order.len() + 2);
    push_bytes_field(&mut nested, 5, &order);
    let mut params = Vec::with_capacity(nested.len() + 6);
    push_bytes_field(&mut params, 48, &nested);
    if with_extra {
        push_varint_field(&mut params, 100, 1);
    }
    let params_b64 = gp::STANDARD.encode(&params);
    let mut browse = Vec::with_capacity(browse_id.len() + params_b64.len() + 8);
    push_bytes_field(&mut browse, 2, browse_id.as_bytes());
    push_bytes_field(&mut browse, 3, params_b64.as_bytes());
    let mut outer = Vec::with_capacity(browse.len() + 10);
    push_bytes_field(&mut outer, 80_226_972, &browse);
    gp::STANDARD.encode(&outer).replace('=', "%3D")
}

/// Field `number` of a URL's base64 protobuf, as text.
pub fn text_field(encoded: &str, number: u64) -> Option<String> {
    let bytes = decode_base64url(encoded.trim_end_matches("%3D"))?;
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

    #[test]
    fn builds_library_sort_tokens() {
        assert_eq!(
            library_token("FEmusic_liked_albums", false, true),
            "4qmFsgIoEhRGRW11c2ljX2xpa2VkX2FsYnVtcxoQZ2dNR0tnUUlBQkFCb0FZQg%3D%3D"
        );
        assert_eq!(
            library_token("FEmusic_library_corpus_artists", false, true),
            "4qmFsgIyEh5GRW11c2ljX2xpYnJhcnlfY29ycHVzX2FydGlzdHMaEGdnTUdLZ1FJQUJBQm9BWUI%3D"
        );
        assert_eq!(
            library_token("FEmusic_liked_playlists", false, true),
            "4qmFsgIrEhdGRW11c2ljX2xpa2VkX3BsYXlsaXN0cxoQZ2dNR0tnUUlBQkFCb0FZQg%3D%3D"
        );
        assert_eq!(
            library_token("FEmusic_library_non_music_audio_list", false, false),
            "4qmFsgI0EiRGRW11c2ljX2xpYnJhcnlfbm9uX211c2ljX2F1ZGlvX2xpc3QaDGdnTUdLZ1FJQUJBQg%3D%3D"
        );

        // Verify A-to-Z params match `"ggMGKgQIARAAoAYB"`.
        let az = library_token("FEmusic_liked_albums", true, true);
        let (outer, _) = unbase64(az.replace("%3D", "=").as_bytes()).unwrap();
        let browse = field(&outer, 80_226_972).unwrap();
        let params = field(&outer[browse.clone()], 3).unwrap();
        assert_eq!(
            &outer[browse.start + params.start..browse.start + params.end],
            b"ggMGKgQIARAAoAYB"
        );
    }
}
