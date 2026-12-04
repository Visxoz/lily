//! Tidal's moving album covers, found by ISRC through Deezer's keyless
//! search, as Tidal's own search wants an account.

use std::sync::atomic::{AtomicBool, Ordering};

use reqwest::StatusCode;
use serde_json::Value;
use url::Url;

use super::{get, names};
use crate::http::motion_allowed;

/// Tidal's embed player's, shipped to every visitor, which lookups by ISRC
/// take without an account.
const TOKEN: &str = "vNVdglQOjFJJGG2U";
const REFUSED: &str = "Tidal refused its embed player's token.";
/// Far past any answer, so a hostile one can't fill the memory.
const ANSWER_LIMIT: usize = 4 << 20;
/// Sharper than the square Apple sends, as the clip fills the full player.
const SHARP: &str = "1280x1280.mp4";
/// Beside the sharper one, for a cover without it.
pub const SMALL: &str = "640x640.mp4";

/// What Tidal answered for a song.
pub struct Found {
    /// The album's square cover, its sharper size.
    pub clip: Option<Url>,
    /// Whether the answer holds for the album's other songs: not when Deezer
    /// had no sure match or Tidal no edition of the album.
    pub for_album: bool,
}

pub struct Tidal {
    /// Tidal lists only the editions licensed in it.
    country: String,
    /// Tidal refused its token, so it isn't asked again this run.
    withdrawn: AtomicBool,
}

impl Tidal {
    pub fn new(country: String) -> Self {
        Self {
            country,
            withdrawn: AtomicBool::new(false),
        }
    }

    /// Err when it couldn't be asked.
    pub async fn square_cover(
        &self,
        client: &reqwest::Client,
        title: &str,
        artist: &str,
        album: &str,
        duration: Option<u32>,
    ) -> Result<Found, String> {
        // No edition's name matches it, so no song of it ever has one.
        if names::normalised(album).is_empty() {
            return Ok(Found {
                clip: None,
                for_album: true,
            });
        }
        if self.withdrawn.load(Ordering::Relaxed) {
            return Err(REFUSED.to_owned());
        }
        let none = Found {
            clip: None,
            for_album: false,
        };
        let mut search = Url::parse("https://api.deezer.com/search/track").expect("a valid URL");
        search
            .query_pairs_mut()
            .append_pair("q", &format!("{artist} {title}"))
            .append_pair("limit", "10");
        let found = read(get(client, search.as_str()).await?).await?;
        // A refusal, as a spent quota, comes as 200 with an error in place of results.
        let tracks = found["data"]
            .as_array()
            .ok_or("Deezer's search answer couldn't be read.")?;
        let Some(isrc) = isrc(tracks, title, artist, album, duration) else {
            return Ok(none);
        };
        let mut editions = Url::parse("https://api.tidal.com/v1/tracks").expect("a valid URL");
        // Every edition, as Tidal gives only 10 unless asked.
        editions
            .query_pairs_mut()
            .append_pair("isrc", &isrc)
            .append_pair("countryCode", &self.country)
            .append_pair("limit", "100");
        let request = client.get(editions).header("x-tidal-token", TOKEN);
        let response = crate::http::send_unless_busy(request)
            .await
            .map_err(|e| format!("Tidal failed: {e}"))?;
        match response.status() {
            // Tidal hasn't this recording, which says nothing of the album's others.
            StatusCode::NOT_FOUND => return Ok(none),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                self.withdrawn.store(true, Ordering::Relaxed);
                return Err(REFUSED.to_owned());
            }
            _ => {}
        }
        let response = response
            .error_for_status()
            .map_err(|e| format!("Tidal failed: {}", e.without_url()))?;
        let items = read(response).await?;
        let items = items["items"]
            .as_array()
            .ok_or("Tidal's answer couldn't be read.")?;
        let (clip, named) = cover(items, album);
        Ok(Found {
            clip,
            for_album: named,
        })
    }
}

async fn read(response: reqwest::Response) -> Result<Value, String> {
    let body = crate::http::body(response, ANSWER_LIMIT).await?;
    serde_json::from_slice(&body).map_err(|_| "A motion cover's answer isn't JSON.".to_owned())
}

/// The ISRC of Deezer's track that surely is the song, one on its album first.
fn isrc(
    tracks: &[Value],
    title: &str,
    artist: &str,
    album: &str,
    duration: Option<u32>,
) -> Option<String> {
    let text = |value: &Value, path: &str| value.pointer(path)?.as_str().map(str::to_owned);
    let candidates: Vec<names::Candidate> = tracks
        .iter()
        .filter_map(|track| {
            // Checked, as it goes into Tidal's address; Tidal finds none with spaces round it.
            let isrc = text(track, "/isrc")?.trim().to_owned();
            if isrc.len() != 12 || !isrc.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            Some(names::Candidate {
                id: isrc,
                name: text(track, "/title")?,
                artists: text(track, "/artist/name").into_iter().collect(),
                album: text(track, "/album/title"),
                seconds: track["duration"].as_f64(),
            })
        })
        .collect();
    names::sure(&candidates, title, artist, Some(album), duration)
        .into_iter()
        .next()
}

/// The first edition named as the song's album with a moving cover, and
/// whether any edition is so named, as only then is none the album's.
fn cover(tracks: &[Value], album: &str) -> (Option<Url>, bool) {
    let album = names::normalised(album);
    let mut named = false;
    for track in tracks {
        let on_album = (track.pointer("/album/title").and_then(Value::as_str))
            .is_some_and(|name| names::normalised(name) == album);
        if !on_album {
            continue;
        }
        named = true;
        if let Some(clip) = track
            .pointer("/album/videoCover")
            .and_then(Value::as_str)
            .and_then(clip)
        {
            return (Some(clip), true);
        }
    }
    (None, named)
}

/// The sharper clip of a cover ID of five hex parts, the folders it sits in;
/// None for any other ID.
fn clip(id: &str) -> Option<Url> {
    let parts: Vec<&str> = id.split('-').collect();
    let hex = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit());
    if parts.len() != 5 || !parts.iter().all(hex) {
        return None;
    }
    let folder = parts.join("/");
    Url::parse(&format!(
        "https://resources.tidal.com/videos/{folder}/{SHARP}"
    ))
    .ok()
    .filter(motion_allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deezer(isrc: &str, title: &str, artist: &str, album: &str, seconds: u32) -> Value {
        serde_json::json!({
            "isrc": isrc, "title": title, "duration": seconds,
            "artist": {"name": artist}, "album": {"title": album},
        })
    }

    #[test]
    fn picks_the_isrc_of_the_sure_match_on_its_album() {
        let tracks = [
            deezer("USSM11600001", "Formation", "Beyoncé", "Hits", 206),
            deezer("USSM11600002", "Formation", "Beyoncé", "Lemonade", 206),
            deezer("USSM11600003", "Formation", "Beyoncé", "Lemonade", 260),
        ];
        let pick = |album, duration| isrc(&tracks, "Formation", "Beyonce", album, duration);
        assert_eq!(pick("Lemonade", Some(205)).as_deref(), Some("USSM11600002"));
        assert_eq!(pick("Other", Some(206)).as_deref(), Some("USSM11600001"));
        assert_eq!(isrc(&tracks, "Sorry", "Beyoncé", "Lemonade", None), None);
    }

    #[test]
    fn takes_only_a_well_formed_isrc() {
        let pick = |code| isrc(&[deezer(code, "A", "B", "C", 1)], "A", "B", "C", None);
        assert_eq!(pick(" USSM11600001 ").as_deref(), Some("USSM11600001"));
        for bad in [
            "",
            "USSM1160000",
            "USSM11600001X",
            "US-M11600001",
            "US&M11600001",
        ] {
            assert_eq!(pick(bad), None, "{bad:?}");
        }
    }

    fn edition(album: &str, video: Option<&str>) -> Value {
        serde_json::json!({"album": {"title": album, "videoCover": video}})
    }

    #[test]
    fn takes_the_named_editions_cover() {
        let id = "0f00d544-9d83-4455-b728-fbecd82b1917";
        let (clip, named) = cover(
            &[
                edition("Lemonade (Deluxe)", Some(id)),
                edition("LEMONADE", None),
                edition("Lemonade", Some(id)),
            ],
            "Lemonade",
        );
        assert!(named);
        assert_eq!(
            clip.unwrap().as_str(),
            "https://resources.tidal.com/videos/0f00d544/9d83/4455/b728/fbecd82b1917/1280x1280.mp4"
        );
        assert_eq!(
            cover(&[edition("Lemonade", None)], "Lemonade"),
            (None, true),
            "named without a cover: none for the album"
        );
        assert_eq!(
            cover(&[edition("Lemonade (Deluxe)", Some(id))], "Lemonade"),
            (None, false),
            "another edition says nothing of this one"
        );
    }

    #[test]
    fn makes_a_clip_only_from_five_hex_parts() {
        for bad in [
            "",
            "0f00d544-9d83-4455-b728",
            "0f00d544-9d83-4455-b728-fbecd82b1917-1",
            "0f00d544--4455-b728-fbecd82b1917",
            "0f00d544-9d83-4455-b728-../../x",
            "0f00d544-9d83-4455-b728-fbecd82b191g",
        ] {
            assert_eq!(clip(bad), None, "{bad:?}");
        }
        let sharp = clip("0f00d544-9d83-4455-b728-fbecd82b1917").unwrap();
        assert_eq!(
            sharp.join(SMALL).unwrap().as_str(),
            "https://resources.tidal.com/videos/0f00d544/9d83/4455/b728/fbecd82b1917/640x640.mp4"
        );
    }
}
