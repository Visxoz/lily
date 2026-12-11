//! What a launch asks for, from the jump list, a command line or a `lily://` link.
//! A second launch hands its arguments to the running copy, which reads them here too.

use url::Url;

use crate::api::is_video_id;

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
/// Hosts whose watch links name a video.
const WATCH_HOSTS: &[&str] = &["music.youtube.com", "www.youtube.com", "youtube.com"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Empty for the search box, ready to type.
    Search(String),
    Downloads,
    /// A song by its video ID, or None to play what is queued.
    Play(Option<String>),
    /// Just the window, as a toast's click asks.
    Show,
    /// Started at sign-in; true to stay in the tray.
    Autostart(bool),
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
                Some(song) => video_id(song).map(|id| Self::Play(Some(id))),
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
        let id = match (url.host_str()?, path) {
            ("show", "") => return Some(Self::Show),
            ("play", id) => id
                .strip_prefix('/')
                .filter(|id| is_video_id(id))
                .map(str::to_owned),
            ("open", "") => url
                .query_pairs()
                .find_map(|(key, value)| (key == "url").then(|| video_id(&value)))?,
            _ => None,
        };
        id.map(|id| Self::Play(Some(id)))
    }
}

/// A video ID, or the one a YouTube Music or YouTube link names.
fn video_id(song: &str) -> Option<String> {
    if is_video_id(song) {
        return Some(song.to_owned());
    }
    let url = Url::parse(song)
        .ok()
        .filter(|url| url.scheme() == "https")?;
    let id = match url.host_str()? {
        "youtu.be" => url.path().strip_prefix('/')?.to_owned(),
        host if WATCH_HOSTS.contains(&host) && url.path() == "/watch" => url
            .query_pairs()
            .find_map(|(key, value)| (key == "v").then_some(value))?
            .into_owned(),
        _ => return None,
    };
    is_video_id(&id).then_some(id)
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
        let play = Some(Command::Play(Some("dQw4w9WgXcQ".into())));
        assert_eq!(parse(&["--play", "dQw4w9WgXcQ"]), play);
        for link in [
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM",
            "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=x",
        ] {
            assert_eq!(parse(&["--play", link]), play, "{link}");
        }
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
        let play = Some(Command::Play(Some("dQw4w9WgXcQ".into())));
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
}
