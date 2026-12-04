use std::ptr;

use windows_sys::Win32::Globalization::{
    LCMAP_SORTKEY, LCMapStringEx, LINGUISTIC_IGNORECASE, LINGUISTIC_IGNOREDIACRITIC,
    LOCALE_NAME_INVARIANT, NORM_IGNOREWIDTH, SORT_DIGITSASNUMBERS,
};

use super::{
    ArtistRef, Card, CardLayout, QueueMode, Section, Track,
    parse::{DOT, is_year},
};

pub const ROW_THUMB: u32 = 120;
pub const CARD_THUMB: u32 = 240;
pub const HEADER_THUMB: u32 = 544;

pub fn join_artists(artists: &[ArtistRef]) -> String {
    let mut names = String::new();
    for (i, artist) in artists.iter().enumerate() {
        if i > 0 {
            names.push_str(", ");
        }
        names.push_str(&artist.name);
    }
    names
}

/// Of thumbnails given as (width, URL), the smallest at least `edge`
/// pixels wide, else the largest, sized to `edge`.
pub fn fit_thumb<'a>(
    thumbs: impl Iterator<Item = (u32, &'a str)> + Clone,
    edge: u32,
) -> Option<String> {
    let (_, url) = thumbs
        .clone()
        .filter(|(width, _)| *width >= edge)
        .min_by_key(|(width, _)| *width)
        .or_else(|| thumbs.max_by_key(|(width, _)| *width))?;
    Some(resize_thumb(url, edge))
}

/// googleusercontent thumbnails render at any size given in the URL suffix.
pub fn resize_thumb(url: &str, edge: u32) -> String {
    sized(url, &format!("w{edge}-h{edge}"))
}

/// An artist's picture cut to the shape of their page's banner.
pub fn banner_thumb(url: &str) -> String {
    sized(url, "w1440-h600-p")
}

fn sized(url: &str, size: &str) -> String {
    if url.contains("googleusercontent.com")
        && let Some(eq) = url.rfind('=')
        && url[eq + 1..].starts_with('w')
    {
        return format!("{}={size}-l90-rj", &url[..eq]);
    }
    url.to_owned()
}

/// Library's section of saved albums, found by its title, which a run never
/// changes, as Library is kept only in memory.
pub(super) fn albums_title() -> &'static str {
    crate::i18n::tr!("Albums")
}

/// Library's saved albums, should `sections` hold them.
pub(super) fn saved_albums(sections: &mut [Section]) -> Option<&mut Vec<Card>> {
    sections.iter_mut().find_map(|s| match s {
        Section::Cards { title, cards, .. } if title == albums_title() => Some(cards),
        _ => None,
    })
}

/// Library's albums by artist, then title, as Windows sorts the user's
/// language; those by no one named last, ties as they came.
pub fn sort_by_artist(sections: &mut [Section]) {
    if let Some(cards) = saved_albums(sections) {
        cards.sort_by_cached_key(|c| {
            let artist = album_artist(&c.subtitle);
            (artist.is_empty(), sort_key(artist), sort_key(&c.title))
        });
    }
}

/// `text`'s sort key for the user's language, whose bytes compare as Windows
/// compares the text; empty should Windows refuse it.
fn sort_key(text: &str) -> Vec<u8> {
    let flags = LCMAP_SORTKEY
        | LINGUISTIC_IGNORECASE
        | LINGUISTIC_IGNOREDIACRITIC
        | NORM_IGNOREWIDTH
        | SORT_DIGITSASNUMBERS;
    map_string(text, flags, false)
}

/// What `map_string` fills: a sort key's bytes, or UTF-16 units.
pub(super) trait MapUnit: Copy + Default {}
impl MapUnit for u8 {}
impl MapUnit for u16 {}

/// `text` mapped by Windows with `flags`, for the invariant locale or the
/// user's; empty should Windows refuse it.
pub(super) fn map_string<T: MapUnit>(text: &str, flags: u32, invariant: bool) -> Vec<T> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let Ok(len) = i32::try_from(wide.len()) else {
        return Vec::new();
    };
    if len == 0 {
        return Vec::new();
    }
    let locale = if invariant {
        LOCALE_NAME_INVARIANT
    } else {
        ptr::null()
    };
    let unit = if flags & LCMAP_SORTKEY == 0 { 2 } else { 1 };
    let map = |out: &mut [T]| {
        let Ok(capacity) = i32::try_from(size_of_val(out) / unit) else {
            return 0;
        };
        // SAFETY: `wide` holds `len` units and `out` `capacity` of what the
        // flags count (bytes for a sort key, else units), both borrowed through
        // the call, which writes at most `capacity` and none when it is 0. The
        // locale is null (the user's) or a static null-terminated string.
        unsafe {
            LCMapStringEx(
                locale,
                flags,
                wide.as_ptr(),
                len,
                out.as_mut_ptr().cast(),
                capacity,
                ptr::null(),
                ptr::null(),
                0,
            )
        }
    };
    let mut out = vec![T::default(); usize::try_from(map(&mut [])).unwrap_or(0)];
    let written = usize::try_from(map(&mut out)).unwrap_or(0);
    if written > out.len() {
        return Vec::new();
    }
    out.truncate(written);
    out
}

/// The artist in an album card's "Album • Artist • 2024", between type and year.
// shortcut: a four-digit artist without a year reads as one; Card has no artist.
fn album_artist(subtitle: &str) -> &str {
    let Some((_, rest)) = subtitle.split_once(DOT) else {
        return "";
    };
    match rest.rsplit_once(DOT) {
        Some((artist, year)) if is_year(year) => artist,
        None if is_year(rest) => "",
        _ => rest,
    }
}

pub fn track_section(title: &str, tracks: Vec<Track>, mode: QueueMode) -> Option<Section> {
    (!tracks.is_empty()).then(|| Section::Tracks {
        title: title.to_owned(),
        tracks,
        mode,
        numbered: false,
    })
}

pub fn card_section(title: &str, cards: Vec<Card>, layout: CardLayout) -> Option<Section> {
    (!cards.is_empty()).then(|| Section::Cards {
        title: title.to_owned(),
        cards,
        layout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    #[test]
    fn picks_smallest_sufficient_thumbnail() {
        let thumbs = [(60, "a"), (226, "b"), (544, "c")];
        assert_eq!(fit_thumb(thumbs.into_iter(), 120).as_deref(), Some("b"));
        assert_eq!(fit_thumb(thumbs.into_iter(), 1000).as_deref(), Some("c"));
        assert_eq!(fit_thumb([].into_iter(), 120), None);
    }

    #[test]
    fn resizes_googleusercontent_thumbnails() {
        assert_eq!(
            resize_thumb("https://lh3.googleusercontent.com/abc=w60-h60-l90-rj", 360),
            "https://lh3.googleusercontent.com/abc=w360-h360-l90-rj"
        );
        let ytimg = "https://i.ytimg.com/vi/x/hqdefault.jpg";
        assert_eq!(resize_thumb(ytimg, 360), ytimg);
    }

    #[test]
    fn orders_albums_by_artist_then_title() {
        let card = |kind, id: &str, title: &str, subtitle: &str| Card {
            subtitle: subtitle.to_owned(),
            ..Card::bare(kind, id, title)
        };
        let album =
            |id: &str, subtitle: &str| card(CardKind::Album, id, &format!("Album {id}"), subtitle);
        fn ids(section: &Section) -> Vec<&str> {
            match section {
                Section::Cards { cards, .. } => cards.iter().map(|c| c.id.as_str()).collect(),
                Section::Tracks { .. } => Vec::new(),
            }
        }
        let others = card_section(
            "Albums for you",
            vec![album("z", "Album • Zed"), album("y", "Album • Abba")],
            CardLayout::Grid,
        );
        let albums = card_section(
            albums_title(),
            vec![
                album("c", "Album • 2015"),
                album("d", "EP • Tame Impala • 2019"),
                album("a", "Single • Beck"),
                card(CardKind::Album, "j", "Vol 10", "Album • Beck"),
                card(CardKind::Album, "i", "Vol 2", "Album • Beck"),
                album("b", "Album • Tame Impala • 2015"),
                album("e", "Album • air • 1998"),
                card(CardKind::Playlist, "p", "Mix", "Playlist • Zed"),
                card(CardKind::Album, "g", "lemonade", "Album • BEYONCE"),
                card(CardKind::Album, "f", "Lemonade", "Album • Beyoncé • 2016"),
                album("h", "Album • Tyler, The Creator & Kali Uchis • 2017"),
            ],
            CardLayout::Grid,
        );
        let mut sections: Vec<Section> = others.into_iter().chain(albums).collect();
        sort_by_artist(&mut sections);
        assert_eq!(ids(&sections[0]), ["z", "y"], "only Library's own albums");
        assert_eq!(
            ids(&sections[1]),
            ["e", "a", "i", "j", "g", "f", "b", "d", "h", "p", "c"],
            "by artist whatever the case or accents, then title with numbers by value, ties as \
             they came, a stray card too, and no artist last"
        );
    }
}
