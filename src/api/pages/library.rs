//! The account's library and history, asked signed in.

use crate::api::{
    Card, CardKind, Result, Track, err,
    innertube::Query,
    of_account,
    parse::{Browsed, Item, UNEXPECTED, continued, each},
    signed_in,
};

// Continuations of the library page, sorted as YouTube Music sorts them.
const ALBUMS: &str = "4qmFsgIoEhRGRW11c2ljX2xpa2VkX2FsYnVtcxoQZ2dNR0tnUUlBQkFCb0FZQg%3D%3D";
const ARTISTS: &str =
    "4qmFsgIyEh5GRW11c2ljX2xpYnJhcnlfY29ycHVzX2FydGlzdHMaEGdnTUdLZ1FJQUJBQm9BWUI%3D";
const PLAYLISTS: &str = "4qmFsgIrEhdGRW11c2ljX2xpa2VkX3BsYXlsaXN0cxoQZ2dNR0tnUUlBQkFCb0FZQg%3D%3D";
/// `FEmusic_library_non_music_audio_list`, recently added first.
const PODCASTS: &str =
    "4qmFsgI0EiRGRW11c2ljX2xpYnJhcnlfbm9uX211c2ljX2F1ZGlvX2xpc3QaDGdnTUdLZ1FJQUJBQg%3D%3D";

pub(super) async fn saved_albums(q: &Query) -> Result<(Vec<Card>, Option<String>)> {
    library_cards(q, ALBUMS, CardKind::Album).await
}

/// The first page only.
pub(super) async fn saved_artists(q: &Query) -> Result<Vec<Card>> {
    Ok(library_cards(q, ARTISTS, CardKind::Artist).await?.0)
}

/// The first page only, shows alone: the episode lists beside them aren't.
pub(super) async fn saved_podcasts(q: &Query) -> Result<Vec<Card>> {
    Ok(library_cards(q, PODCASTS, CardKind::Podcast).await?.0)
}

/// The first page only.
pub(super) async fn saved_playlists(q: &Query) -> Result<Vec<Card>> {
    Ok(library_cards(q, PLAYLISTS, CardKind::Playlist).await?.0)
}

pub(super) async fn library_cards(
    q: &Query,
    token: &str,
    kind: CardKind,
) -> Result<(Vec<Card>, Option<String>)> {
    let json = signed_in(q)?.continuation("browse", token).await;
    read_cards(&of_account(json.map_err(err)?)?, kind)
}

/// An unknown shape is an error, not an empty library.
fn read_cards(json: &str, kind: CardKind) -> Result<(Vec<Card>, Option<String>)> {
    let list = continued(json)?.ok_or(UNEXPECTED)?;
    let cards = list
        .items()
        .filter_map(Item::card)
        .filter(|c| c.kind == kind);
    Ok((cards.collect(), list.next()))
}

/// Newest first, the first page only, a shelf a day.
pub(super) async fn history(q: &Query) -> Result<Vec<Track>> {
    let q = signed_in(q)?;
    let json = q.browse("FEmusic_history", Some("oggECgIIAQ%3D%3D")).await;
    read_history(&Browsed::read(&of_account(json.map_err(err)?)?)?)
}

fn read_history(page: &Browsed) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    for day in page.sections()?.lists() {
        tracks.extend(day.contents.iter().filter_map(|row| {
            let mut track = each::<Item>([row]).next()?.track()?;
            track.set_video_id = removal_token(row.get());
            Some(track)
        }));
    }
    Ok(tracks)
}

/// A list row's menu alone, the rest skipped unread.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MenuRow {
    music_responsive_list_item_renderer: RowMenu,
}

#[derive(serde::Deserialize)]
struct RowMenu {
    menu: serde_json::Value,
}

/// A list row's menu entries.
fn menu_items(row: &str) -> Option<Vec<serde_json::Value>> {
    let mut row: MenuRow = serde_json::from_str(row).ok()?;
    let menu = &mut row.music_responsive_list_item_renderer.menu;
    match menu.pointer_mut("/menuRenderer/items")?.take() {
        serde_json::Value::Array(items) => Some(items),
        _ => None,
    }
}

/// What deleting an uploaded song's row takes, from its Delete entry's
/// confirmation; a song's alone, as an album's would delete the whole album.
pub(super) fn row_upload_entity(row: &str) -> Option<String> {
    const COMMAND: &str = "/menuNavigationItemRenderer/navigationEndpoint/confirmDialogEndpoint/content/confirmDialogRenderer/confirmButton/buttonRenderer/command/musicDeletePrivatelyOwnedEntityCommand/entityId";
    let items = menu_items(row)?;
    let entity = (items.iter())
        .filter_map(|item| item.pointer(COMMAND)?.as_str())
        .find(|id| id.starts_with(crate::api::UPLOADED_SONG))?;
    crate::api::library::checked_entity(entity)
        .ok()
        .map(str::to_owned)
}

/// The row's Remove from history token, found by its icon as the entries
/// vary; only sane base64, as it goes into an edit.
fn removal_token(row: &str) -> Option<String> {
    let items = menu_items(row)?;
    let token = (items.iter())
        .map(|item| &item["menuServiceItemRenderer"])
        .find(|item| item["icon"]["iconType"] == "REMOVE_FROM_HISTORY")?
        .pointer("/serviceEndpoint/feedbackEndpoint/feedbackToken")?
        .as_str()?;
    let base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b);
    ((1..=1024).contains(&token.len()) && token.bytes().all(base64)).then(|| token.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: &str, artist: &str) -> String {
        format!(
            r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"Album {id}"}}]}},
            "subtitle":{{"runs":[{{"text":"Album"}},{{"text":" • "}},{{"text":"{artist}","navigationEndpoint":{{"browseEndpoint":{{"browseId":"UC{artist}"}}}}}},{{"text":" • "}},{{"text":"2019"}}]}},
            "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}",
            "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}}}}}}}}"#
        )
    }

    fn artist(id: &str, subtitle: &str) -> String {
        format!(
            r#"{{"musicResponsiveListItemRenderer":{{"flexColumns":[
            {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Artist {id}"}}]}}}}}},
            {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{subtitle}"}}]}}}}}}],
            "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}",
            "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_ARTIST"}}}}}}}}}}}}"#
        )
    }

    const NEXT: &str = r#"{"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"NEXT"}}}}"#;

    fn shown(page: &(Vec<Card>, Option<String>)) -> (Vec<(&str, &str)>, Option<&str>) {
        let cards = page.0.iter().map(|c| (c.id.as_str(), c.subtitle.as_str()));
        (cards.collect(), page.1.as_deref())
    }

    #[test]
    fn reads_the_first_page_of_saved_albums() {
        let json = format!(
            r#"{{"continuationContents":{{"sectionListContinuation":{{"contents":[{{"gridRenderer":{{
            "items":[{},{}],"continuations":[{{"reloadContinuationData":{{"continuation":"RELOAD"}}}},
            {{"nextContinuationData":{{"continuation":"NEXT"}}}}]}}}}],
            "continuations":[{{"reloadContinuationData":{{"continuation":"RELOAD"}}}}]}}}}}}"#,
            album("MPREb_1", "Beck"),
            artist("UCx", "1 song")
        );
        let page = read_cards(&json, CardKind::Album).unwrap();
        assert_eq!(
            shown(&page),
            (vec![("MPREb_1", "Album • Beck • 2019")], Some("NEXT")),
            "albums alone, and the next page rather than a reload"
        );
    }

    #[test]
    fn reads_saved_shows_but_not_the_episode_lists_beside_them() {
        let tile = |id: &str, page: &str, subtitle: &str| {
            format!(
                r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{id}"}}]}},
                "subtitle":{{"runs":[{{"text":"{subtitle}"}}]}},
                "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}",
                "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page}"}}}}}}}}}}}}"#
            )
        };
        let json = format!(
            r#"{{"continuationContents":{{"gridContinuation":{{"items":[{},{}]}}}}}}"#,
            tile("VLSE", "PLAYLIST", "Auto playlist"),
            tile("MPSPPLquiet", "PODCAST_SHOW_DETAIL_PAGE", "Harbour Radio")
        );
        let page = read_cards(&json, CardKind::Podcast).unwrap();
        assert_eq!(
            shown(&page),
            (vec![("PLquiet", "Podcast • Harbour Radio")], None)
        );
    }

    #[test]
    fn reads_later_pages_in_each_shape() {
        let grid = format!(
            r#"{{"continuationContents":{{"gridContinuation":{{"items":[{},{NEXT}]}}}}}}"#,
            album("MPREb_2", "Air")
        );
        let page = read_cards(&grid, CardKind::Album).unwrap();
        let air = vec![("MPREb_2", "Album • Air • 2019")];
        assert_eq!(shown(&page), (air, Some("NEXT")));

        let shelf = format!(
            r#"{{"continuationContents":{{"musicShelfContinuation":{{"contents":[{},{}]}}}}}}"#,
            artist("UCa", "1.2M subscribers"),
            artist("UCb", "")
        );
        let page = read_cards(&shelf, CardKind::Artist).unwrap();
        assert_eq!(
            shown(&page),
            (vec![("UCa", "1.2M subscribers"), ("UCb", "Artist")], None),
            "the last page"
        );

        let appended = format!(
            r#"{{"onResponseReceivedActions":[{{"appendContinuationItemsAction":{{"continuationItems":[{},{NEXT}]}}}}]}}"#,
            album("MPREb_3", "Zed")
        );
        let page = read_cards(&appended, CardKind::Album).unwrap();
        let zed = vec![("MPREb_3", "Album • Zed • 2019")];
        assert_eq!(shown(&page), (zed, Some("NEXT")));
    }

    #[test]
    fn reads_saved_playlists() {
        let tile = |id: &str, subtitle: &str| {
            format!(
                r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{id}"}}]}},"subtitle":{{"runs":[{subtitle}]}},
                "navigationEndpoint":{{"browseEndpoint":{{"browseId":"VL{id}",
                "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}}}}}}}"#
            )
        };
        let auto = r#"{"text":"Auto playlist"}"#;
        let owned = r#"{"text":"Playlist"},{"text":" • "},{"text":"Maker","navigationEndpoint":{"browseEndpoint":{"browseId":"UCmaker"}}},{"text":" • "},{"text":"12 tracks"}"#;
        let new = r#"{"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"New playlist"}]},"navigationEndpoint":{"createPlaylistEndpoint":{}}}}"#;
        let json = format!(
            r#"{{"continuationContents":{{"gridContinuation":{{"items":[{new},{},{},{}]}}}}}}"#,
            tile("LM", auto),
            tile("PLmine", owned),
            tile("SE", auto)
        );
        let page = read_cards(&json, CardKind::Playlist).unwrap();
        let want = vec![
            ("LM", "Playlist"),
            ("PLmine", "Playlist • Maker • 12 songs"),
            ("SE", "Playlist"),
        ];
        assert_eq!(shown(&page), (want, None), "left for the caller to drop");
    }

    #[test]
    fn an_empty_library_has_nothing_more() {
        let json = r#"{"continuationContents":{"sectionListContinuation":{
            "contents":[{"itemSectionRenderer":{"contents":[{"messageRenderer":{"text":{"runs":[{"text":"No albums yet"}]}}}]}}],
            "continuations":[{"reloadContinuationData":{"continuation":"RELOAD"}}]}}}"#;
        let empty = read_cards(json, CardKind::Album).unwrap();
        assert_eq!(empty, (Vec::new(), None));
        let unknown = read_cards("{}", CardKind::Album);
        assert!(unknown.is_err(), "an unknown shape");
        assert!(read_cards("<html>", CardKind::Album).is_err());
    }

    #[test]
    fn reads_history_across_its_days() {
        let row = |id: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{id}"}},
                "flexColumns":[{{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Song"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[
                {{"text":"Lead","navigationEndpoint":{{"browseEndpoint":{{"browseId":"UCl"}}}}}},{{"text":" & "}},{{"text":"Guest"}},
                {{"text":" • "}},{{"text":"38K views"}}]}}}}}}],
                "fixedColumns":[{{"musicResponsiveListItemFixedColumnRenderer":{{"text":{{"runs":[{{"text":"3:21"}}]}}}}}}]}}}}"#
            )
        };
        let views = r#"{"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"ddddddddddd"},
            "overlay":{"musicItemThumbnailOverlayRenderer":{"content":{"musicPlayButtonRenderer":{"playNavigationEndpoint":
            {"watchEndpoint":{"videoId":"ddddddddddd","watchEndpointMusicSupportedConfigs":
            {"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_UGC"}}}}}}}},
            "flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Clip"}]}}},
            {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"1.2M views"}]}}}]}}"#;
        let greyed = r#"{"musicResponsiveListItemRenderer":{"flexColumns":[]}}"#;
        let day = |title: &str, rows: &[&str]| {
            format!(
                r#"{{"musicShelfRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}},"contents":[{}]}}}}"#,
                rows.join(",")
            )
        };
        let json = format!(
            r#"{{"contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[{},{}]}}}}}}}}]}}}}}}"#,
            day("Today", &[&row("aaaaaaaaaaa"), greyed]),
            day("Yesterday", &[&row("bbbbbbbbbbb"), views])
        );
        let tracks = read_history(&Browsed::read(&json).unwrap()).unwrap();
        let ids: Vec<_> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            ["aaaaaaaaaaa", "bbbbbbbbbbb", "ddddddddddd"],
            "newest first, greyed out left out"
        );
        assert_eq!(tracks[0].duration, Some(201));
        let guests = tracks[0].artist_names();
        assert_eq!(guests, "Lead, Guest", "never the view count");
        let views = &tracks[2].artists;
        assert!(views.is_empty(), "a view count alone names no one");
    }

    #[test]
    fn keeps_each_plays_removal_token() {
        let row = |token: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"aaaaaaaaaaa"}},
                "menu":{{"menuRenderer":{{"items":[
                {{"menuServiceItemRenderer":{{"icon":{{"iconType":"QUEUE_PLAY_NEXT"}},"serviceEndpoint":{{"queueAddEndpoint":{{}}}}}}}},
                {{"menuServiceItemRenderer":{{"icon":{{"iconType":"REMOVE_FROM_HISTORY"}},
                "serviceEndpoint":{{"feedbackEndpoint":{{"feedbackToken":"{token}"}}}}}}}}]}}}}}}}}"#
            )
        };
        assert_eq!(
            removal_token(&row("AB9zfp-_+/=")).as_deref(),
            Some("AB9zfp-_+/=")
        );
        assert_eq!(removal_token(&row(r#"A\"B"#)), None, "not base64");
        assert_eq!(removal_token(&row("")), None);
        assert_eq!(removal_token(&row(&"A".repeat(1025))), None, "too long");
        let no_menu = r#"{"musicResponsiveListItemRenderer":{}}"#;
        assert_eq!(removal_token(no_menu), None);
    }
}
