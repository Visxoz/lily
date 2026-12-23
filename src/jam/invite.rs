//! A Jam's invite, and telling text that holds one, which is never kept,
//! logged or sent on.

use std::fmt;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use super::cipher::random;
use crate::{api::id_chars, http::percent_decode};

pub const VERSION: u8 = 1;
/// 49 bytes as unpadded base64url.
const CODE_LEN: usize = 66;
const APP_LINK: &str = "lily://jam/";
const PAGE_ORIGIN: &str = "https://visxoz.github.io";
/// Case-sensitive, unlike the origin.
const PAGE_PATH: &str = "/Lily-ios/jam/#";

/// Lets whoever holds it ask to join, so it never shows in a log.
#[derive(Clone, PartialEq, Eq)]
pub struct Invite {
    pub(super) secret: [u8; 16],
    pub(super) host_key: [u8; 32],
}

impl fmt::Debug for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Invite {
    pub(super) fn new(host_key: [u8; 32]) -> Self {
        Self {
            secret: random(),
            host_key,
        }
    }

    /// Only the exact code: decoding refuses padding, other alphabets and stray last bits.
    fn parse(code: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(code).ok()?;
        let (&version, keys) = bytes.split_first()?;
        let (secret, host_key) = keys.split_first_chunk::<16>()?;
        (version == VERSION).then_some(Self {
            secret: *secret,
            host_key: host_key.try_into().ok()?,
        })
    }

    /// From the app's own link or the share page's, and nothing around either.
    pub fn from_link(text: &str) -> Option<Self> {
        let (link, code) = text.split_at_checked(text.len().checked_sub(CODE_LEN)?)?;
        let from_page = || {
            link.split_at_checked(PAGE_ORIGIN.len())
                .is_some_and(|(origin, path)| {
                    origin.eq_ignore_ascii_case(PAGE_ORIGIN) && path == PAGE_PATH
                })
        };
        if !link.eq_ignore_ascii_case(APP_LINK) && !from_page() {
            return None;
        }
        Self::parse(code)
    }

    fn code(&self) -> String {
        let bytes = [[VERSION].as_slice(), &self.secret, &self.host_key].concat();
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Opens Lily itself, as the QR code does.
    pub fn app_link(&self) -> String {
        format!("{APP_LINK}{}", self.code())
    }

    /// A web page that opens Lily, for sending to a friend.
    pub fn share_link(&self) -> String {
        format!("{PAGE_ORIGIN}{PAGE_PATH}{}", self.code())
    }

    /// The room's ID on the relay, which says nothing of the secret.
    pub(super) fn room(&self) -> [u8; 16] {
        let hash = Sha256::new()
            .chain_update(b"lily-jam room v1")
            .chain_update(self.host_key)
            .finalize();
        std::array::from_fn(|at| hash[at])
    }
}

/// Whether `text` holds an invite or a broken piece of one, so an incomplete
/// paste isn't searched for, suggested on or kept either.
pub fn is_private_text(text: &str) -> bool {
    if holds_invite(text) {
        return true;
    }
    // Some apps wrap a link twice.
    let mut wrapped = text.to_owned();
    for _ in 0..2 {
        if !wrapped.contains('%') {
            break;
        }
        wrapped = percent_decode(&wrapped);
        if holds_invite(&wrapped) {
            return true;
        }
    }
    false
}

fn holds_invite(text: &str) -> bool {
    if text.contains('/') {
        let lower = text.to_lowercase();
        let marks = [
            "lily://jam",
            "/jam#",
            "/jam/#",
            "/lily-ios/jam",
            "visxoz.github.io/jam",
        ];
        if marks.iter().any(|mark| lower.contains(mark)) {
            return true;
        }
    }
    // A bare code inside a friend's message. Its version byte narrows the
    // first two characters, and its last leaves four bits unused.
    text.as_bytes().windows(CODE_LEN).any(|code| {
        code[0] == b'A'
            && matches!(code[1], b'Q'..=b'Z' | b'a'..=b'f')
            && matches!(code[CODE_LEN - 1], b'A' | b'Q' | b'g' | b'w')
            && std::str::from_utf8(code).is_ok_and(id_chars)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::percent_encode;

    fn invite() -> Invite {
        Invite::new([7; 32])
    }

    #[test]
    fn reads_only_its_own_links() {
        let invite = invite();
        let code = invite.code();
        assert_eq!(code.len(), CODE_LEN);
        assert_eq!(
            invite.share_link(),
            format!("https://visxoz.github.io/Lily-ios/jam/#{code}")
        );
        assert_eq!(invite.app_link(), format!("lily://jam/{code}"));
        for link in [
            invite.app_link(),
            invite.share_link(),
            format!("LILY://JAM/{code}"),
            format!("HTTPS://VISXOZ.GITHUB.IO/Lily-ios/jam/#{code}"),
        ] {
            assert_eq!(Invite::from_link(&link).as_ref(), Some(&invite), "{link}");
            assert!(is_private_text(&link), "{link}");
        }
        for link in [
            format!("lily://jam/{code}?play=1"),
            format!("lily://jam/{code}/"),
            format!("https://visxoz.github.io:444/Lily-ios/jam/#{code}"),
            format!("http://visxoz.github.io/Lily-ios/jam/#{code}"),
            format!("https://visxoz.github.io.invalid/Lily-ios/jam/#{code}"),
            format!("https://me@visxoz.github.io/Lily-ios/jam/#{code}"),
            format!("https://visxoz.github.io/jam#{code}"),
            format!("https://visxoz.github.io/Lily-ios/jam#{code}"),
            format!("https://visxoz.github.io/lily-ios/jam/#{code}"),
            format!("https://visxoz.github.io/Other/jam/#{code}"),
            format!("https://visxoz.github.io/Lily-ios/jam/?code={code}"),
            format!("https://visxoz.github.io/Lily-ios/jam/index.html#{code}"),
            format!("lily://jam/{}", &code[..65]),
            format!("{}=", invite.share_link()),
            "LILY://JAM/garbage".into(),
        ] {
            assert_eq!(Invite::from_link(&link), None, "{link}");
            assert!(is_private_text(&link), "{link}");
        }
        assert_eq!(Invite::from_link(&"é".repeat(40)), None);
    }

    #[test]
    fn refuses_any_other_code_and_never_shows_one() {
        let code = "AUBBQkNERUZHSElKS0xNTk-PQMWtto8lYkrlshTqdnpuyU2CnT17XhrRum8-ITgoXw";
        let invite = Invite::parse(code).unwrap();
        assert_eq!(invite.code(), code);
        let short = &code[..65];
        let version_two = [[2].as_slice(), &invite.secret, &invite.host_key].concat();
        for bad in [
            URL_SAFE_NO_PAD.encode(version_two),
            short.to_owned(),
            format!("{code}="),
            format!("{code}A"),
            format!("{short}/"),
            format!("{short}x"),
        ] {
            assert_eq!(Invite::parse(&bad), None, "{bad}");
        }
        assert_eq!(format!("{invite:?}"), "<redacted>");
    }

    #[test]
    fn spots_an_invite_however_its_wrapped() {
        let invite = invite();
        let code = invite.code();
        let encoded = percent_encode(&invite.share_link());
        let wrapped = percent_encode(&encoded);
        for text in [
            code.clone(),
            format!(" {code}"),
            "lily://jam".into(),
            "https://visxoz.github.io/jam".into(),
            "https://visxoz.github.io/Lily-ios/jam/".into(),
            format!("join {}", invite.share_link()),
            format!("Here’s the code ({code})"),
            format!("abc{code}123"),
            "lily%3A%2F%2Fjam%2Fbroken".into(),
            "100% lily%3A%2F%2Fjam%2Fbroken".into(),
            encoded.clone(),
            format!("100% ready {wrapped}"),
            format!("https://music.youtube.com/watch?v=dQw4w9WgXcQ&invite={encoded}"),
        ] {
            assert!(is_private_text(&text), "{text}");
        }
        for text in [
            "",
            "Pearl Jam",
            "100% Pearl Jam / live",
            "https://visxoz.github.io/Lily-ios/",
            "lily://watch?v=dQw4w9WgXcQ",
        ] {
            assert!(!is_private_text(text), "{text}");
        }
    }
}
