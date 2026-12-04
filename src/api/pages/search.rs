//! Search: every kind's first results together, or one kind a page at a time.

use serde::Deserialize;
use serde_json::{json, value::RawValue};

use crate::api::{
    Card, CardKind, CardLayout, Header, PLAYLIST_LIMIT, Page, QueueMode, Result, SearchKind,
    Section, Track,
    convert::{banner_thumb, card_section, track_section},
    err,
    innertube::Query,
    is_song_version,
    parse::{
        ContinuationContents, Item, List, ListItem, Navigation, Runs, Tabs, ThumbnailRenderer,
        browse_card, each, named, parts,
    },
};

/// Under songs' cap, as a grid holds all its art outside the cache's budget.
const SEARCH_CARDS: usize = 60;

fn no_results(query: &str) -> String {
    format!("No results for \u{201c}{query}\u{201d}")
}

/// YouTube Music's own filter for `kind`.
fn params(kind: SearchKind) -> &'static str {
    match kind {
        SearchKind::Songs => "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        SearchKind::Videos => "EgWKAQIQAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        SearchKind::Artists => "EgWKAQIgAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        SearchKind::Albums => "EgWKAQIYAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
        // YouTube Music's playlists, not the community's.
        SearchKind::Playlists => "EgeKAQQoADgBahIQAxAEEAkQDhAKEAUQERAQEBU%3D",
    }
}

async fn ask(q: &Query, query: &str, kind: Option<SearchKind>) -> Result<String> {
    let mut body = json!({ "query": query });
    if let Some(kind) = kind {
        body["params"] = params(kind).into();
    }
    q.post("search", body).await.map_err(err)
}

async fn first_page(q: &Query, query: &str, kind: SearchKind) -> Result<List> {
    shelf(&ask(q, query, Some(kind)).await?)
}

/// Each kind asked for alone, all at once, as the unfiltered answer holds few
/// of each; only the songs must come.
pub(super) async fn search(q: &Query, query: &str) -> Result<Page> {
    let (top, songs, videos, artists, albums, playlists) = tokio::join!(
        async { top(&ask(q, query, None).await?) },
        first_page(q, query, SearchKind::Songs),
        first_page(q, query, SearchKind::Videos),
        first_page(q, query, SearchKind::Artists),
        first_page(q, query, SearchKind::Albums),
        first_page(q, query, SearchKind::Playlists),
    );
    let songs = tracks(&songs?).collect();
    let all = |shelf: Result<List>| shelf.map(|s| tracks(&s).collect()).unwrap_or_default();
    let carousel = |title: &str, shelf: Result<List>| {
        let cards = shelf.map(|s| cards(&s).collect()).unwrap_or_default();
        card_section(title, cards, CardLayout::Carousel)
    };
    let mut sections = Vec::new();
    let mut header = None;
    if let Ok(Some((card, artist))) = top {
        // Kept first beneath an artist's banner, so the header's tracks stay none.
        header = artist;
        sections.extend(card_section("Top result", vec![card], CardLayout::Top));
    }
    sections.extend(track_section("Songs", songs, QueueMode::Radio));
    // Uploads too, as edits, mashups and live versions are videos there.
    sections.extend(track_section("Videos", all(videos), QueueMode::Radio));
    sections.extend(carousel("Artists", artists));
    sections.extend(carousel("Albums", albums));
    sections.extend(carousel("Playlists", playlists));
    if sections.is_empty() {
        return Err(no_results(query));
    }
    Ok(Page {
        header,
        sections,
        ..Default::default()
    })
}

/// One kind's first page, and the next one's token while there is room.
pub(super) async fn search_kind(
    q: &Query,
    query: &str,
    kind: SearchKind,
) -> Result<(Page, Option<String>)> {
    let shelf = first_page(q, query, kind).await?;
    let mut section = if kind.songs() {
        Section::Tracks {
            title: String::new(),
            tracks: Vec::new(),
            mode: QueueMode::Radio,
            numbered: false,
        }
    } else {
        Section::Cards {
            title: String::new(),
            cards: Vec::new(),
            layout: CardLayout::Grid,
        }
    };
    let more = add_to(&shelf, &mut section);
    if section.is_empty() {
        return Err(no_results(query));
    }
    let page = Page {
        sections: vec![section],
        ..Default::default()
    };
    Ok((page, more))
}

/// Adds the page `token` leads to; see `add_to`.
pub(super) async fn search_more(
    q: &Query,
    token: &str,
    section: &mut Section,
) -> Result<Option<String>> {
    let json = q.continuation("search", token).await.map_err(err)?;
    Ok(add_to(&shelf(&json)?, section))
}

pub(super) async fn song_version(q: &Query, video: &Track) -> Result<Option<Track>> {
    let query = format!("{} {}", video.title, video.artist_names());
    let shelf = first_page(q, &query, SearchKind::Songs).await?;
    Ok(tracks(&shelf).find(|song| !song.video && is_song_version(video, song)))
}

/// The songs filter's first page, music videos left out.
pub(super) async fn songs(q: &Query, query: &str) -> Result<Vec<Track>> {
    let shelf = first_page(q, query, SearchKind::Songs).await?;
    Ok(tracks(&shelf).filter(|song| !song.video).collect())
}

/// Adds `new` up to `cap`; says whether it added any with room left.
fn grow<T>(list: &mut Vec<T>, new: impl Iterator<Item = T>, cap: usize) -> bool {
    let before = list.len();
    list.extend(new.take(cap.saturating_sub(before)));
    (before + 1..cap).contains(&list.len())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Response {
    contents: Contents,
    continuation_contents: ContinuationContents,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Contents {
    tabbed_search_results_renderer: Tabs,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SectionItem {
    music_shelf_renderer: Option<List>,
    music_card_shelf_renderer: Option<CardShelf>,
}

/// The unfiltered answer's top result.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CardShelf {
    title: Runs,
    subtitle: Runs,
    thumbnail: ThumbnailRenderer,
    on_tap: Navigation,
    /// Read one by one, so an odd button costs only itself.
    buttons: Vec<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ShelfButton {
    button_renderer: Command,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Command {
    icon: Icon,
    command: Navigation,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Icon {
    icon_type: String,
}

impl Response {
    /// The first section `pick` takes, parsing none past it.
    fn section<T>(&self, pick: impl FnMut(SectionItem) -> Option<T>) -> Option<T> {
        let sections = self.contents.tabbed_search_results_renderer.sections()?;
        each(&sections.contents).find_map(pick)
    }
}

/// A kind's results or a continuation's; empty for none, ending the list.
fn shelf(json: &str) -> Result<List> {
    let response: Response = serde_json::from_str(json).map_err(err)?;
    let found = response.section(|s| s.music_shelf_renderer);
    Ok(found
        .or_else(|| response.continuation_contents.list())
        .unwrap_or_default())
}

/// The top result, should it be an artist, album or playlist, with an
/// artist's banner header, which the search opens with as their page does.
fn top(json: &str) -> Result<Option<(Card, Option<Header>)>> {
    let response: Response = serde_json::from_str(json).map_err(err)?;
    let Some(c) = response.section(|s| s.music_card_shelf_renderer) else {
        return Ok(None);
    };
    let Some(card) = browse_card(&c.on_tap, Some(&c.title), Some(&c.subtitle), &c.thumbnail) else {
        return Ok(None);
    };
    let header = (card.kind == CardKind::Artist && card.thumb.is_some()).then(|| Header {
        label: "Artist".to_owned(),
        title: card.title.clone(),
        // Bare, it says only what the label does.
        subtitle: if card.subtitle == "Artist" {
            String::new()
        } else {
            card.subtitle.clone()
        },
        thumb: card.thumb.as_deref().map(banner_thumb),
        round: true,
        banner: true,
        radio_id: each::<ShelfButton>(&c.buttons)
            .map(|b| b.button_renderer)
            .find(|b| b.icon.icon_type == "MIX")
            .and_then(|b| b.command.watch_playlist_endpoint)
            .map(|w| w.playlist_id)
            .filter(|id| !id.is_empty()),
        artist_id: Some(card.id.clone()),
        ..Default::default()
    });
    Ok(Some((card, header)))
}

fn rows(list: &List) -> impl Iterator<Item = ListItem> + '_ {
    // Livestreams don't play.
    let playable =
        (list.contents.iter()).filter(|raw| !raw.get().contains("\"liveBadgeRenderer\""));
    each::<Item>(playable).filter_map(|item| item.music_responsive_list_item_renderer)
}

fn tracks(list: &List) -> impl Iterator<Item = Track> + '_ {
    rows(list).filter_map(|row| {
        let mut track = row.track()?;
        let title = row.column(0).and_then(|t| t.runs.first());
        let episode = (title.and_then(|r| r.navigation_endpoint.browse_endpoint.as_ref()))
            .is_some_and(|b| b.page_type() == "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE");
        // An episode's show comes last, after its date.
        if episode && let Some(subtitle) = row.column(1) {
            track.artists = parts(&subtitle.runs)
                .next_back()
                .map(named)
                .unwrap_or_default();
        }
        Some(track)
    })
}

fn cards(list: &List) -> impl Iterator<Item = Card> + '_ {
    rows(list).filter_map(|row| row.card())
}

/// Adds `list` to `section` up to its cap, and gives the next page's token
/// while this one added some with room left.
fn add_to(list: &List, section: &mut Section) -> Option<String> {
    let room = match section {
        Section::Tracks { tracks: t, .. } => grow(t, tracks(list), PLAYLIST_LIMIT),
        Section::Cards { cards: c, .. } => grow(c, cards(list), SEARCH_CARDS),
    };
    room.then(|| list.next()).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    fn row(title: &str, subtitle: &str, video_type: &str, extra: &str) -> String {
        format!(
            r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{title}"}}{extra},
              "overlay":{{"musicItemThumbnailOverlayRenderer":{{"content":{{"musicPlayButtonRenderer":{{"playNavigationEndpoint":
                {{"watchEndpoint":{{"videoId":"{title}","watchEndpointMusicSupportedConfigs":{{"watchEndpointMusicConfig":{{"musicVideoType":"{video_type}"}}}}}}}}}}}}}}}},
              "flexColumns":[{{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{title}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":{subtitle}}}}}}}]}}}}"#
        )
    }

    fn card_row(id: &str, page: &str, subtitle: &str) -> String {
        format!(
            r#"{{"musicResponsiveListItemRenderer":{{
              "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page}"}}}}}}}},
              "flexColumns":[{{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{id}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":{subtitle}}}}}}}]}}}}"#
        )
    }

    fn search(sections: &[String]) -> String {
        format!(
            r#"{{"contents":{{"tabbedSearchResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[{}]}}}}}}}}]}}}}}}"#,
            sections.join(",")
        )
    }

    fn shelf_of(rows: &[String], continuations: &str) -> String {
        format!(
            r#"{{"musicShelfRenderer":{{"contents":[{}],"continuations":{continuations}}}}}"#,
            rows.join(",")
        )
    }

    fn tracks_of(rows: &[String]) -> Vec<Track> {
        let json = search(&[shelf_of(rows, "[]")]);
        tracks(&shelf(&json).unwrap()).collect()
    }

    const ARTIST: &str =
        r#"{"text":"aespa","navigationEndpoint":{"browseEndpoint":{"browseId":"UCaespa"}}}"#;
    const PAK: &str = r#"{"text":"Anderson .Paak","navigationEndpoint":{"browseEndpoint":{"browseId":"UCpaak"}}}"#;
    const DOT_RUN: &str = r#"{"text":" • "}"#;
    const SONG: &str = "MUSIC_VIDEO_TYPE_ATV";

    #[test]
    fn reads_songs_and_videos() {
        let album = r#"{"text":"KISS N TELL","navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_1"}}}"#;
        let names =
            format!(r#"{ARTIST},{{"text":", "}},{PAK},{{"text":" & "}},{{"text":"Becky G"}}"#);
        let subtitle = format!(r#"[{names},{DOT_RUN},{album},{DOT_RUN},{{"text":"2:46"}}]"#);
        let song = row("w0t18LgzTSA", &subtitle, SONG, "");
        let views =
            format!(r#"[{ARTIST},{DOT_RUN},{{"text":"7.5M views"}},{DOT_RUN},{{"text":"3:58"}}]"#);
        let official = "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC";
        let video = row("HtK_HSiMDDQ", &views, official, "");
        let badge = r#","badges":[{"liveBadgeRenderer":{}}]"#;
        let live = row("liveliveliv", "[]", "MUSIC_VIDEO_TYPE_UGC", badge);
        let dated = format!(r#"[{{"text":"Dec 20, 2021"}},{DOT_RUN},{ARTIST}]"#);
        let episode = row("H69tJmsgd9I", &dated, "MUSIC_VIDEO_TYPE_PODCAST_EPISODE", "").replace(
            r#"[{"text":"H69tJmsgd9I"}]"#,
            r#"[{"text":"H69tJmsgd9I","navigationEndpoint":{"browseEndpoint":{"browseId":"MPEDH69tJmsgd9I",
              "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE"}}}}}]"#,
        );
        let tracks = tracks_of(&[song, video, live, episode]);
        assert_eq!(tracks.len(), 3, "the livestream is left out");
        let shows = tracks[2].artist_names();
        assert_eq!(shows, "aespa", "an episode's show, not its date");
        assert!(!tracks[2].video);
        assert_eq!(tracks[0].id, "w0t18LgzTSA");
        let names = tracks[0].artist_names();
        assert_eq!(names, "aespa, Anderson .Paak, Becky G", "unlinked too");
        assert_eq!(tracks[0].artists[0].id.as_deref(), Some("UCaespa"));
        assert_eq!(tracks[0].artists[2].id, None);
        let album = ("MPREb_1".into(), "KISS N TELL".into());
        assert_eq!(tracks[0].album, Some(album));
        assert_eq!(tracks[0].duration, Some(166));
        assert!(!tracks[0].video);
        assert_eq!(tracks[1].duration, Some(238), "not the view count");
        assert!(tracks[1].video, "an official source counts as a video");
    }

    #[test]
    fn words_cards_as_the_app_does() {
        let revive =
            r#"{"text":"Revive","navigationEndpoint":{"browseEndpoint":{"browseId":"UCrevive"}}}"#;
        let charts = r#"{"text":"YouTube Charts","navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_charts",
            "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_USER_CHANNEL"}}}}}"#;
        let ep = format!(
            r#"[{{"text":"EP"}},{DOT_RUN},{ARTIST},{{"text":" & "}},{PAK},{DOT_RUN},{{"text":"2026"}}]"#
        );
        let various = format!(
            r#"[{{"text":"Album"}},{DOT_RUN},{{"text":"Various Artists"}},{DOT_RUN},{{"text":"1998"}}]"#
        );
        let audience =
            format!(r#"[{{"text":"Artist"}},{DOT_RUN},{{"text":"56.2M monthly audience"}}]"#);
        let own = format!(r#"[{{"text":"YouTube Music"}},{DOT_RUN},{{"text":"1,104 songs"}}]"#);
        let theirs = format!(
            r#"[{{"text":"Playlist"}},{DOT_RUN},{revive},{DOT_RUN},{{"text":"33K views"}}]"#
        );
        let charted = format!(r#"[{charts},{DOT_RUN},{{"text":"100 songs"}}]"#);
        let rows = [
            card_row("MPREb_a", "ALBUM", &ep),
            card_row("MPREb_b", "ALBUM", &various),
            card_row("UCaespa", "ARTIST", &audience),
            card_row("UCnone", "ARTIST", r#"[{"text":"Artist"}]"#),
            card_row("VLRDCLAK5uy_own", "PLAYLIST", &own),
            card_row("VLPLtheirs", "PLAYLIST", &theirs),
            card_row("VLPLcharts", "PLAYLIST", &charted),
            card_row("UCprofile", "USER_CHANNEL", r#"[{"text":"Profile"}]"#),
        ];
        let json = search(&[shelf_of(&rows, "[]")]);
        let cards: Vec<Card> = cards(&shelf(&json).unwrap()).collect();
        let shown: Vec<(&str, &str)> = (cards.iter())
            .map(|c| (c.id.as_str(), c.subtitle.as_str()))
            .collect();
        let expected = [
            ("MPREb_a", "EP • aespa, Anderson .Paak • 2026"),
            ("MPREb_b", "Album • 1998"),
            ("UCaespa", "56.2M monthly audience"),
            ("UCnone", "Artist"),
            ("RDCLAK5uy_own", "Playlist • 1104 songs"),
            ("PLtheirs", "Playlist • Revive"),
            ("PLcharts", "Playlist • YouTube Charts • 100 songs"),
        ];
        assert_eq!(shown, expected, "a profile has no card");
        assert_eq!(cards[2].kind, CardKind::Artist);
    }

    #[test]
    fn finds_the_top_result_past_a_correction() {
        let corrected =
            r#"{"itemSectionRenderer":{"contents":[{"showingResultsForRenderer":{}}]}}"#;
        let top_shelf = |channel: &str, count: &str, on_tap: &str| {
            format!(
                r#"{{"musicCardShelfRenderer":{{"title":{{"runs":[{{"text":"Presenting aespa"}}]}},
                  "subtitle":{{"runs":[{{"text":"Playlist"}},{DOT_RUN},{{"text":"{channel}"}},{DOT_RUN},{{"text":"{count}"}}]}},
                  "thumbnail":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"https://lh3.googleusercontent.com/x=w60-h60","width":60}}]}}}}}},
                  "onTap":{on_tap}}}}}"#
            )
        };
        let playlist = r#"{"browseEndpoint":{"browseId":"VLRDCLAK5uy_n4","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}"#;
        let own = top_shelf("YouTube Music", "104 songs", playlist);
        let (card, header) = top(&search(&[corrected.to_owned(), own])).unwrap().unwrap();
        assert_eq!(card.kind, CardKind::Playlist);
        assert_eq!(card.id, "RDCLAK5uy_n4");
        assert_eq!(card.title, "Presenting aespa");
        assert_eq!(card.subtitle, "Playlist • 104 songs");
        assert!(card.thumb.unwrap().ends_with("=w240-h240-l90-rj"));
        assert!(header.is_none(), "only an artist leads with a banner");

        let theirs = top_shelf("Someone", "33K views", playlist);
        let (card, _) = top(&search(&[theirs])).unwrap().unwrap();
        assert_eq!(card.subtitle, "Playlist", "views aren't songs");

        let song = top_shelf("", "", r#"{"watchEndpoint":{"videoId":"w0t18LgzTSA"}}"#);
        let none = top(&search(&[song])).unwrap();
        assert!(none.is_none(), "a song leads no card");
        assert!(top(&search(&[])).unwrap().is_none());
    }

    #[test]
    fn an_artist_leads_with_their_banner() {
        let shelf = |subtitle: &str| {
            let button = |icon: &str, id: &str| {
                format!(
                    r#"{{"buttonRenderer":{{"icon":{{"iconType":"{icon}"}},"command":{{"watchPlaylistEndpoint":{{"playlistId":"{id}"}}}}}}}}"#
                )
            };
            format!(
                r#"{{"musicCardShelfRenderer":{{"title":{{"runs":[{{"text":"aespa"}}]}},
                  "subtitle":{{"runs":{subtitle}}},
                  "thumbnail":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"https://yt3.googleusercontent.com/x=w120-h120-p-l90-rj","width":120}}]}}}}}},
                  "buttons":[{{"buttonRenderer":{{"icon":{{"iconType":7}}}}}},{},{}],
                  "onTap":{{"browseEndpoint":{{"browseId":"UCaespa","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ARTIST"}}}}}}}}}}}}"#,
                button("MUSIC_SHUFFLE", "RDAOaespa"),
                button("MIX", "RDEMaespa"),
            )
        };
        let audience =
            format!(r#"[{{"text":"Artist"}},{DOT_RUN},{{"text":"56.3M monthly audience"}}]"#);
        let (card, header) = top(&search(&[shelf(&audience)])).unwrap().unwrap();
        assert_eq!(card.kind, CardKind::Artist, "the card stays for its menus");
        let header = header.unwrap();
        assert_eq!(header.title, "aespa");
        assert_eq!(header.subtitle, "56.3M monthly audience");
        assert_eq!(
            header.thumb.as_deref(),
            Some("https://yt3.googleusercontent.com/x=w1440-h600-p-l90-rj"),
            "cut to a banner"
        );
        assert!(header.banner);
        assert_eq!(
            header.radio_id.as_deref(),
            Some("RDEMaespa"),
            "the mix, past a button that won't read"
        );
        assert_eq!(header.artist_id.as_deref(), Some("UCaespa"));

        let (_, header) = top(&search(&[shelf(r#"[{"text":"Artist"}]"#)]))
            .unwrap()
            .unwrap();
        assert_eq!(header.unwrap().subtitle, "", "not the label again");
    }

    #[test]
    fn follows_continuations() {
        let rows: Vec<String> = (0..3)
            .map(|i| row(&format!("song{i}"), &format!("[{ARTIST}]"), SONG, ""))
            .collect();
        let next = r#"[{"nextContinuationData":{"continuation":"NEXT"}}]"#;
        let first = search(&[shelf_of(&rows, next)]);
        let more = format!(
            r#"{{"continuationContents":{{"musicShelfContinuation":{{"contents":[{}],"continuations":{next}}}}}}}"#,
            rows.join(",")
        );
        let mut section = Section::Tracks {
            title: String::new(),
            tracks: Vec::new(),
            mode: QueueMode::Radio,
            numbered: false,
        };
        for json in [first, more] {
            let token = add_to(&shelf(&json).unwrap(), &mut section);
            assert_eq!(token.as_deref(), Some("NEXT"));
        }
        let Section::Tracks { tracks, .. } = &section else {
            unreachable!()
        };
        assert_eq!(tracks.len(), 6);

        let empty = r#"{"continuationContents":{"musicShelfContinuation":{"contents":[]}}}"#;
        let ended = add_to(&shelf(empty).unwrap(), &mut section);
        assert_eq!(ended, None, "nothing added ends the list");
        assert!(shelf("{}").unwrap().contents.is_empty(), "no results");
        assert!(shelf("not json").is_err());
    }

    #[test]
    fn results_stop_at_the_cap() {
        let mut list = vec![0, 1];
        assert!(grow(&mut list, 2..4, 5), "added, with room left");
        assert!(!grow(&mut list, 4..14, 5), "full");
        assert_eq!(list, [0, 1, 2, 3, 4], "never past the cap");
        assert!(!grow(&mut list, 5..6, 5), "nothing added");
    }
}
