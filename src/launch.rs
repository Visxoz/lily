//! What a launch asks for, from the jump list, a command line or a `lily://` link.
//! A second launch hands its arguments to the running copy, which reads them here too.

use url::Url;

use crate::api::{Route, id_chars, is_video_id};

/// The most a launch's arguments may hold, in bytes, joined by `SEPARATOR`.
pub const MAX_LEN: usize = 1024;
/// What Windows' Run key starts Lily with at sign-in.
pub const AUTOSTART: &str = "--autostart";
/// After `AUTOSTART`, starts in the tray rather than with the window open.
pub const TRAY: &str = "--tray";
/// Never in a Windows argument.
const SEPARATOR: char = '\0';
/// Far past any search typed.
const MAX_QUERY: usize = 200;
/// Far past any playlist or channel ID.
const MAX_ID: usize = 64;
/// Hosts whose watch links name a video.
const WATCH_HOSTS: &[&str] = &[
    "music.youtube.com",
    "www.youtube.com",
    "youtube.com",
    "m.youtube.com",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Empty for the search box, ready to type.
    Search(String),
    Downloads,
    /// A song or page to open, or None to play what is queued.
    Play(Option<Link>),
    /// Just the window, as a toast's click asks.
    Show,
    /// Started at sign-in; true to stay in the tray.
    Autostart(bool),
}

/// What a YouTube or YouTube Music link points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// A song by its video ID, and the second to start at.
    Song(String, u32),
    /// A playlist's, album's or artist's page.
    Page(Route),
}

impl Link {
    /// None for anything but an https link to a song or page on YouTube.
    pub fn parse(text: &str) -> Option<Self> {
        let url = Url::parse(text.trim())
            .ok()
            .filter(|url| url.scheme() == "https")?;
        let query = |key: &str| {
            url.query_pairs()
                .find_map(|(k, value)| (k == key).then_some(value))
        };
        let start = || query("t").and_then(|t| start_time(&t)).unwrap_or(0);
        let host = url.host_str()?;
        if host == "youtu.be" {
            let id = url.path().strip_prefix('/')?;
            return is_video_id(id).then(|| Self::Song(id.to_owned(), start()));
        }
        if !WATCH_HOSTS.contains(&host) {
            return None;
        }
        match url.path() {
            "/watch" => {
                let id = query("v")?;
                is_video_id(&id).then(|| Self::Song(id.into_owned(), start()))
            }
            "/playlist" => {
                playlist_id(&query("list")?).map(|id| Self::Page(Route::Playlist(id.to_owned())))
            }
            path => {
                let (kind, id) = path.strip_prefix('/')?.split_once('/')?;
                let id = page_id(id)?;
                let route = match kind {
                    "channel" if id.starts_with("UC") => Route::Artist(id.to_owned()),
                    "browse" if id.starts_with("UC") => Route::Artist(id.to_owned()),
                    "browse" if id.starts_with("MPREb_") => Route::Album(id.to_owned()),
                    "browse" => Route::Playlist(playlist_id(id.strip_prefix("VL")?)?.to_owned()),
                    _ => return None,
                };
                Some(Self::Page(route))
            }
        }
    }
}

/// A playlist, album or channel ID, as only YouTube's characters may reach a request.
fn page_id(id: &str) -> Option<&str> {
    (!id.is_empty() && id.len() <= MAX_ID && id_chars(id)).then_some(id)
}

/// Mixes (`RD…`) have no page, but YouTube's curated `RDCLAK` playlists do.
fn playlist_id(id: &str) -> Option<&str> {
    page_id(id).filter(|id| !id.starts_with("RD") || id.starts_with("RDCLAK"))
}

/// A link's `t=`, as `90`, `90s` or `1h2m3s`.
fn start_time(t: &str) -> Option<u32> {
    let (mut total, mut number) = (0u32, None::<u32>);
    for c in t.chars() {
        let unit = match c {
            '0'..='9' => {
                let digit = c.to_digit(10)?;
                number = Some(number.unwrap_or(0).checked_mul(10)?.checked_add(digit)?);
                continue;
            }
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        total = total.checked_add(number.take()?.checked_mul(unit)?)?;
    }
    // A bare number counts as seconds.
    total.checked_add(number.unwrap_or(0))
}

/// This launch's arguments, in the form a second launch hands over.
pub fn arguments() -> String {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    args.join(&SEPARATOR.to_string())
}

/// A `lily://` link Lily can't act on, which then neither starts nor focuses it.
pub fn is_bad_link(arguments: &str) -> bool {
    arguments
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("lily:"))
        && Command::parse(arguments).is_none()
}

impl Command {
    /// None for anything else, or anything too long.
    pub fn parse(arguments: &str) -> Option<Self> {
        if arguments.len() > MAX_LEN {
            return None;
        }
        let mut args = arguments.split(SEPARATOR);
        match args.next()? {
            "--search" => {
                // Unquoted, a query comes as several arguments.
                let query = args.collect::<Vec<_>>().join(" ");
                let query = query.trim();
                (query.chars().count() <= MAX_QUERY && !query.chars().any(char::is_control))
                    .then(|| Self::Search(query.to_owned()))
            }
            "--downloads" => Some(Self::Downloads),
            "--play" => match args.next() {
                None => Some(Self::Play(None)),
                // A bare ID only here, as the search box takes words that look like one.
                Some(id) if is_video_id(id) => Some(Self::Play(Some(Link::Song(id.to_owned(), 0)))),
                Some(link) => Link::parse(link).map(|link| Self::Play(Some(link))),
            },
            AUTOSTART => Some(Self::Autostart(args.next() == Some(TRAY))),
            link if args.next().is_none() => Self::link(link),
            _ => None,
        }
    }

    /// A `lily://` link, the only argument the shell passes with one.
    fn link(link: &str) -> Option<Self> {
        let url = Url::parse(link).ok().filter(|url| url.scheme() == "lily")?;
        // Windows can add a slash to a bare link.
        let path = url.path().strip_suffix('/').unwrap_or(url.path());
        let link = match (url.host_str()?, path) {
            ("show", "") => return Some(Self::Show),
            ("play", id) => id
                .strip_prefix('/')
                .filter(|id| is_video_id(id))
                .map(|id| Link::Song(id.to_owned(), 0)),
            ("open", "") => {
                let query =
                    |key: &str| url.query_pairs().find_map(|(k, v)| (k == key).then_some(v));
                match Link::parse(&query("url")?)? {
                    // An unencoded inner link leaves its `&t=` out here.
                    Link::Song(id, 0) => {
                        let start = query("t").and_then(|t| start_time(&t)).unwrap_or(0);
                        Some(Link::Song(id, start))
                    }
                    link => Some(link),
                }
            }
            _ => None,
        };
        link.map(|link| Self::Play(Some(link)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Option<Command> {
        Command::parse(&args.join("\0"))
    }

    #[test]
    fn reads_each_command() {
        assert_eq!(parse(&["--search"]), Some(Command::Search(String::new())));
        assert_eq!(
            parse(&["--search", " daft", "punk "]),
            Some(Command::Search("daft punk".into()))
        );
        assert_eq!(parse(&["--downloads"]), Some(Command::Downloads));
        assert_eq!(parse(&["--play"]), Some(Command::Play(None)));
        let song = |start| Some(Link::Song("dQw4w9WgXcQ".into(), start));
        assert_eq!(
            parse(&["--play", "dQw4w9WgXcQ"]),
            song(0).map(Some).map(Command::Play)
        );
        for link in [
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM",
            "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=x",
        ] {
            assert_eq!(Link::parse(link), song(0), "{link}");
            assert_eq!(parse(&["--play", link]), Some(Command::Play(song(0))));
        }
        let page = |route| Some(Command::Play(Some(Link::Page(route))));
        assert_eq!(
            parse(&["--play", "https://music.youtube.com/playlist?list=PLx-1_"]),
            page(Route::Playlist("PLx-1_".into()))
        );
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&["--quit"]), None);
        assert_eq!(parse(&["C:\\song.mp3"]), None);
    }

    #[test]
    fn refuses_what_isnt_a_song_or_a_search() {
        for song in [
            "dQw4w9WgXc",
            "dQw4w9WgXcQ/",
            "../../x/yz12",
            "http://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com@evil.com/watch?v=dQw4w9WgXcQ",
            "https://evil.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/browse?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQx",
            "https://youtu.be/dQw4w9WgXcQ/x",
            "file:///C:/dQw4w9WgXcQ",
        ] {
            assert_eq!(parse(&["--play", song]), None, "{song}");
        }
        assert_eq!(parse(&["--search", "a\nb"]), None);
        assert_eq!(parse(&["--search", &"a".repeat(MAX_QUERY + 1)]), None);
        assert!(parse(&["--search", &"é".repeat(MAX_QUERY)]).is_some());
        let long = format!("--downloads\0{}", "a".repeat(MAX_LEN));
        assert_eq!(Command::parse(&long), None);
    }

    #[test]
    fn reads_autostart() {
        assert_eq!(parse(&["--autostart"]), Some(Command::Autostart(false)));
        assert_eq!(
            parse(&["--autostart", "--tray"]),
            Some(Command::Autostart(true))
        );
        assert_eq!(
            parse(&["--autostart", "x"]),
            Some(Command::Autostart(false))
        );
    }

    #[test]
    fn reads_only_well_formed_links() {
        let play = Some(Command::Play(Some(Link::Song("dQw4w9WgXcQ".into(), 0))));
        for link in [
            "lily://play/dQw4w9WgXcQ",
            "lily://play/dQw4w9WgXcQ/",
            "LILY://play/dQw4w9WgXcQ",
            "lily://open?url=https%3A%2F%2Fmusic.youtube.com%2Fwatch%3Fv%3DdQw4w9WgXcQ",
            "lily://open?url=https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM",
            "lily://open/?url=https://youtu.be/dQw4w9WgXcQ",
        ] {
            assert_eq!(parse(&[link]), play, "{link}");
        }
        assert_eq!(
            parse(&["lily://open?url=https://music.youtube.com/playlist?list=PLx"]),
            Some(Command::Play(Some(Link::Page(Route::Playlist(
                "PLx".into()
            )))))
        );
        assert_eq!(parse(&["lily://show"]), Some(Command::Show));
        assert_eq!(parse(&["lily://show/"]), Some(Command::Show));
        for link in [
            "lily://show/x",
            "lily://PLAY/dQw4w9WgXcQ",
            "lily://play/dQw4w9WgXc",
            "lily://play/dQw4w9WgXcQ/x",
            "lily://play/%64Qw4w9WgXcQ",
            "lily://play",
            "lily://open?url=https://evil.com/watch?v=dQw4w9WgXcQ",
            "lily://open?url=dQw4w9WgXcQx",
            "lily://open/x?url=https://youtu.be/dQw4w9WgXcQ",
            "lily://open",
            "lily://quit",
            "lily:play/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert_eq!(parse(&[link]), None, "{link}");
        }
        // The shell passes a link alone.
        assert_eq!(parse(&["lily://show", "--downloads"]), None);
        assert!(is_bad_link("LILY://quit"));
        assert!(is_bad_link("lily://show\0--downloads"));
        assert!(!is_bad_link("lily://show"));
        assert!(!is_bad_link("--downloads"));
        assert!(!is_bad_link("lil"));
    }

    #[test]
    fn reads_links_with_start_times_and_pages() {
        let song = |start| Some(Link::Song("dQw4w9WgXcQ".into(), start));
        for (link, start) in [
            ("https://youtu.be/dQw4w9WgXcQ?t=90", 90),
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s", 90),
            (
                " https://music.youtube.com/watch?v=dQw4w9WgXcQ&t=1h0m5s ",
                3605,
            ),
            ("https://youtu.be/dQw4w9WgXcQ?t=junk", 0),
            ("https://youtu.be/dQw4w9WgXcQ?t=99999999999", 0),
        ] {
            assert_eq!(Link::parse(link), song(start), "{link}");
        }
        for (link, start) in [
            ("lily://open?url=https://youtu.be/dQw4w9WgXcQ&t=90", 90),
            (
                "lily://open?url=https://youtu.be/dQw4w9WgXcQ%3Ft%3D30&t=90",
                30,
            ),
            ("lily://open?url=https://youtu.be/dQw4w9WgXcQ&t=junk", 0),
        ] {
            assert_eq!(parse(&[link]), Some(Command::Play(song(start))), "{link}");
        }
        let page = |route| Some(Link::Page(route));
        for (link, route) in [
            (
                "https://music.youtube.com/browse/MPREb_abc",
                Route::Album("MPREb_abc".into()),
            ),
            (
                "https://music.youtube.com/channel/UCabc",
                Route::Artist("UCabc".into()),
            ),
            (
                "https://music.youtube.com/browse/UCabc",
                Route::Artist("UCabc".into()),
            ),
            (
                "https://music.youtube.com/browse/VLPLabc",
                Route::Playlist("PLabc".into()),
            ),
            (
                "https://www.youtube.com/playlist?list=OLAK5uy_x",
                Route::Playlist("OLAK5uy_x".into()),
            ),
            (
                "https://music.youtube.com/playlist?list=RDCLAK5uy_x",
                Route::Playlist("RDCLAK5uy_x".into()),
            ),
            (
                "https://music.youtube.com/browse/VLRDCLAK5uy_x",
                Route::Playlist("RDCLAK5uy_x".into()),
            ),
            (
                "https://m.youtube.com/playlist?list=PLx",
                Route::Playlist("PLx".into()),
            ),
        ] {
            assert_eq!(Link::parse(link), page(route), "{link}");
        }
        for link in [
            "dQw4w9WgXcQ",
            "daft punk",
            "https://music.youtube.com/playlist?list=RDAMVMx",
            "https://music.youtube.com/browse/VLRDAMVMx",
            "https://music.youtube.com/playlist?list=PL%22x",
            "https://music.youtube.com/browse/VL",
            "https://music.youtube.com/browse/FEmusic_home",
            "https://music.youtube.com/channel/abc",
            "https://music.youtube.com/browse/MPREb_a/b",
            "https://ytimg.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com.evil.com/playlist?list=PLx",
        ] {
            assert_eq!(Link::parse(link), None, "{link}");
        }
    }
}
