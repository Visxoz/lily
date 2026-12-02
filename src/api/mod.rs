mod account;
mod convert;
mod format;
mod history;
mod home_feed;
mod innertube;
mod library;
pub mod lyrics;
mod model;
mod pages;
mod parse;

use std::sync::Arc;

use tokio::sync::OnceCell;

pub use convert::{resize_thumb, sort_by_artist};
pub use format::{format_duration, playlist_meta, songs};
pub use history::{Watched, Watchtime, forget_tracking, keep_tracking};
pub use home_feed::{add_recent, arrange as arrange_home};
pub use library::{PlaylistOption, Rating};
pub use lyrics::Lyrics;
pub use model::*;

/// Longest playlist loaded in one go.
const PLAYLIST_LIMIT: usize = 500;
/// Most songs in a Home song shelf: five columns.
const SHELF_SONGS: usize = 20;
const VIDEO_ID_LEN: usize = 11;

pub type Result<T> = std::result::Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Requests carrying the sign-in, or an error without one, for what is the account's alone.
fn signed_in(q: &innertube::Query) -> Result<innertube::Query> {
    let q = q.clone().signed_in();
    if q.is_signed_in() {
        Ok(q)
    } else {
        Err("not signed in".into())
    }
}

/// `body`, unless answered signed out, so neither changed nor read the account.
fn of_account(body: String) -> Result<String> {
    if innertube::answered_signed_out(&body) {
        Err("signed out".into())
    } else {
        Ok(body)
    }
}

/// Whether `id` holds only the characters of YouTube's IDs.
fn id_chars(id: &str) -> bool {
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `id` is a YouTube video's, as a local file's path never is.
pub fn is_video_id(id: &str) -> bool {
    id.len() == VIDEO_ID_LEN && id_chars(id)
}

/// `id`, should it be a video's. Every call that sends a track's ID to
/// YouTube takes it through here, so a local file's path never leaves.
fn video_id(id: &str) -> Result<&str> {
    if is_video_id(id) {
        Ok(id)
    } else {
        Err("not a YouTube song".into())
    }
}

/// Only the same title by one of the same artists counts, so an edit is
/// never swapped for the original or a namesake by someone else.
fn is_song_version(video: &Track, song: &Track) -> bool {
    let same_artist = |a: &ArtistRef, b: &ArtistRef| {
        (a.id.is_some() && a.id == b.id) || a.name.eq_ignore_ascii_case(&b.name)
    };
    fn folded(title: &str) -> impl Iterator<Item = char> + '_ {
        title.trim().chars().flat_map(char::to_lowercase)
    }
    folded(&song.title).eq(folded(&video.title))
        && song
            .artists
            .iter()
            .any(|s| video.artists.iter().any(|v| same_artist(s, v)))
}

#[derive(Clone)]
pub struct Api {
    tube: innertube::InnerTube,
    /// Moods & genres, asked for once a session: the list is the same for
    /// every account and barely changes, and Home and Explore both show it.
    genres: Arc<OnceCell<Vec<pages::Genre>>>,
    /// Last run's visitor ID, which the first Home request takes.
    saved_visitor: Arc<std::sync::Mutex<Option<String>>>,
}

impl Api {
    pub fn new() -> Self {
        Self::in_dir(
            &crate::settings::data_dir(),
            crate::settings::load_visitor(),
        )
    }

    /// A client keeping its sign-in in `dir`.
    fn in_dir(dir: &std::path::Path, visitor: Option<String>) -> Self {
        Self {
            tube: innertube::InnerTube::new(dir),
            genres: Default::default(),
            saved_visitor: Arc::new(std::sync::Mutex::new(visitor)),
        }
    }

    /// Requests sent signed out.
    fn query(&self) -> innertube::Query {
        self.tube.query()
    }

    /// Requests sending the sign-in cookie, should there be one.
    fn user_query(&self) -> innertube::Query {
        self.tube.query().signed_in()
    }

    /// A YouTube visitor ID, which the player endpoint wants.
    pub async fn visitor_data(&self, fresh: bool) -> Result<String> {
        self.tube.visitor(fresh).await.map_err(err)
    }

    /// Like `visitor_data`, also reporting whether a connection error stopped it.
    pub async fn visitor_data_checked(
        &self,
        fresh: bool,
    ) -> std::result::Result<String, (String, bool)> {
        self.tube
            .visitor(fresh)
            .await
            .map_err(|e| (err(&e), matches!(e, innertube::Error::Connection(_))))
    }

    /// Drops a visitor ID YouTube refused, so later songs don't send it.
    pub fn forget_visitor(&self, visitor: &str) {
        self.tube.forget_visitor(visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, title: &str, artists: &[(&str, &str)]) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: artists
                .iter()
                .map(|(id, name)| ArtistRef {
                    id: (!id.is_empty()).then(|| (*id).into()),
                    name: (*name).into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn matches_a_music_video_to_its_song() {
        let video = track(
            "mqEZcXdtAUA",
            "Fever",
            &[("UCbuck", "Buckshot"), ("UCfake", "fakemink")],
        );
        let song = track(
            "FDzYuXpyUTI",
            "Fever",
            &[("UCbuck", "Buckshot"), ("UCfake", "fakemink")],
        );
        assert!(is_song_version(&video, &song));
        let by_name = track("x", "fever ", &[("", "FAKEMINK")]);
        assert!(is_song_version(&video, &by_name));
    }

    #[test]
    fn keeps_edits_and_namesakes() {
        let video = track("mqEZcXdtAUA", "Fever", &[("UCbuck", "Buckshot")]);
        let solo = track("f61jlvSDYRc", "Fever (Solo)", &[("UCbuck", "Buckshot")]);
        assert!(!is_song_version(&video, &solo));
        let namesake = track("x", "Fever", &[("UCpeggy", "Peggy Lee")]);
        assert!(!is_song_version(&video, &namesake));

        let upload = track(
            "STX02ldQjJ4",
            "Cult Member - U Weren't Here I Really Miss You (ORIGINAL SONG + BEST PART + SLOWED)",
            &[("UCupload", "some uploader")],
        );
        let original = track(
            "x",
            "U Weren't Here I Really Miss You",
            &[("UCcult", "Cult Member")],
        );
        assert!(!is_song_version(&upload, &original));
    }
}
