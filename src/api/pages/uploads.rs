//! The account's uploads, asked signed in: its songs, albums and artists,
//! and an uploaded artist's songs, a page at a time. With none, a page is
//! its header alone.

use std::collections::HashSet;

use super::playlist;
use crate::api::{
    CardKind, CardLayout, Header, More, MoreTracks, Page, QueueMode, Result, Section, UploadList,
    convert::{card_section, track_section},
    err,
    format::playlist_meta,
    innertube::{Query, masks},
    of_account,
    parse::{Browsed, List},
    signed_in,
};
use crate::i18n::tr;

/// The selected tab's list, as Library's own tab comes first; empty should
/// it have none, as with nothing uploaded.
fn shelf(page: &Browsed) -> Result<List> {
    Ok(page.sections()?.lists().next().unwrap_or_default())
}

async fn browse(q: &Query, id: &str, mask: &'static str) -> Result<Browsed> {
    let q = signed_in(q)?.field_mask(mask);
    let body = of_account(q.browse(id, None).await.map_err(err)?)?;
    Browsed::read(&body)
}

/// `section` and the rest still to come.
fn page_of(header: Header, section: Option<Section>, more: Option<More>) -> Page {
    Page {
        header: Some(header),
        more: more.filter(|_| section.is_some()),
        sections: Vec::from_iter(section),
        ..Default::default()
    }
}

/// The first page of songs, the rest left to `Api::complete`.
fn songs_page(header: Header, list: &List, language: &str) -> Page {
    let (tracks, token) = playlist::rows_in(list, language);
    let mut seen = HashSet::new();
    let tracks = playlist::unseen(&mut seen, tracks);
    let header = Header {
        meta: playlist_meta(None, &tracks, token.is_none()),
        ..header
    };
    let more = token.map(|token| {
        More::Tracks(MoreTracks {
            token,
            count: None,
            seen,
        })
    });
    page_of(header, track_section("", tracks, QueueMode::Section), more)
}

/// The first page of albums or artists, the rest left to `Api::complete`.
fn cards_page(header: Header, list: &List, kind: CardKind, language: &str) -> Page {
    let cards = (list.items().filter_map(|item| item.card_in(language)))
        .filter(|c| c.kind == kind)
        .collect();
    let more = list.next().map(|token| More::Cards(token, kind));
    page_of(header, card_section("", cards, CardLayout::Grid), more)
}

pub(super) async fn page(q: &Query, list: UploadList) -> Result<Page> {
    let q = q.pinned();
    let lang = q.hl();
    let mask = masks::uploads(list == UploadList::Songs);
    let shelf = shelf(&browse(&q, list.browse_id(), mask).await?)?;
    let header = Header {
        label: tr!("Library").to_owned(),
        title: list.title().to_owned(),
        ..Default::default()
    };
    Ok(match list {
        UploadList::Songs => songs_page(header, &shelf, &lang),
        UploadList::Albums => cards_page(header, &shelf, CardKind::Album, &lang),
        UploadList::Artists => cards_page(header, &shelf, CardKind::Artist, &lang),
    })
}

/// An uploaded artist's songs.
pub(super) async fn artist(q: &Query, id: &str) -> Result<Page> {
    let q = q.pinned();
    let lang = q.hl();
    let page = browse(&q, id, masks::UPLOADED_ARTIST).await?;
    let header = Header {
        label: tr!("Artist").to_owned(),
        title: page.title().unwrap_or_default(),
        ..Default::default()
    };
    Ok(songs_page(header, &shelf(&page)?, &lang))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ArtistRef, parse::Item};

    const UPLOAD: &str = r#""watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK"}}"#;
    const ARTIST: &str = "FEmusic_library_privately_owned_artist_detaila_po_x";
    const ALBUM: &str = "FEmusic_library_privately_owned_release_detailb_po_y";

    fn browse(id: &str, page_type: &str) -> String {
        format!(
            r#"{{"browseEndpoint":{{"browseId":"{id}","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"{page_type}"}}}}}}}}"#
        )
    }

    fn column(runs: &str) -> String {
        format!(r#"{{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{runs}]}}}}}}"#)
    }

    /// An uploaded song's row, as the songs list has it, with its Delete
    /// entry's confirmation; the artist's link of unknown page type.
    fn song(id: &str, entity: &str) -> String {
        format!(
            r#"{{"musicResponsiveListItemRenderer":{{
            "thumbnail":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"https://i9.ytimg.com/vi_locker/{id}/locker.png?sqp=a","width":120}}]}}}}}},
            "overlay":{{"musicItemThumbnailOverlayRenderer":{{"content":{{"musicPlayButtonRenderer":{{"playNavigationEndpoint":{{"watchEndpoint":{{"videoId":"{id}",{UPLOAD}}}}}}}}}}}}},
            "flexColumns":[{},{},{}],
            "fixedColumns":[{{"musicResponsiveListItemFixedColumnRenderer":{{"text":{{"runs":[{{"text":"5:46"}}]}}}}}}],
            "menu":{{"menuRenderer":{{"items":[
            {{"menuServiceItemRenderer":{{"serviceEndpoint":{{"queueAddEndpoint":{{}}}}}}}},
            {{"menuNavigationItemRenderer":{{"navigationEndpoint":{{"confirmDialogEndpoint":{{"content":{{"confirmDialogRenderer":{{
            "confirmButton":{{"buttonRenderer":{{"command":{{"musicDeletePrivatelyOwnedEntityCommand":{{"entityId":"{entity}"}}}}}}}}}}}}}}}}}}}}]}}}},
            "playlistItemData":{{"videoId":"{id}"}}}}}}"#,
            column(&format!(
                r#"{{"text":"Paper Boats","navigationEndpoint":{{"watchEndpoint":{{"videoId":"{id}"}}}}}}"#
            )),
            column(&format!(
                r#"{{"text":"The Lanterns","navigationEndpoint":{}}}"#,
                browse(ARTIST, "MUSIC_PAGE_TYPE_UNKNOWN")
            )),
            column(&format!(
                r#"{{"text":"Harbour Lights","navigationEndpoint":{}}}"#,
                browse(ALBUM, "MUSIC_PAGE_TYPE_ALBUM")
            )),
        )
    }

    const SHUFFLE: &str = r#"{"musicResponsiveListItemRenderer":{"flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Shuffle all"}]}}}],"navigationEndpoint":{"watchPlaylistEndpoint":{"playlistId":"MLPT"}}}}"#;

    /// Library's own tab first and unselected, the uploads second.
    fn tabs(sections: &str) -> Browsed {
        let json = format!(
            r#"{{"contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[
            {{"tabRenderer":{{"title":"Library","selected":false,"content":{{"sectionListRenderer":{{"continuations":[{{"reloadContinuationData":{{"continuation":"LIBRARY"}}}}]}}}}}}}},
            {{"tabRenderer":{{"title":"Uploads","selected":true,"content":{{"sectionListRenderer":{{"contents":[{sections}]}}}}}}}}]}}}},
            "header":{{"musicHeaderRenderer":{{"title":{{"runs":[{{"text":"The Lanterns"}}]}}}}}}}}"#
        );
        Browsed::read(&json).unwrap()
    }

    #[test]
    fn reads_uploaded_songs_from_the_selected_tab() {
        let (one, album) = (song("up1", "t_po_one"), song("up2", "b_po_album"));
        let rows = [SHUFFLE, &one, &album].join(",");
        let list = shelf(&tabs(&format!(
            r#"{{"musicShelfRenderer":{{"contents":[{rows}],"continuations":[{{"nextContinuationData":{{"continuation":"NEXT"}}}}]}}}}"#
        )))
        .unwrap();
        let page = songs_page(Header::default(), &list, "en");
        let tracks = page.header_tracks();
        assert_eq!(tracks.len(), 2, "Shuffle all isn't a song");
        let track = &tracks[0];
        assert_eq!((&*track.id, &*track.title), ("up1", "Paper Boats"));
        assert_eq!(track.duration, Some(346));
        assert!(track.upload && !track.video, "no song version to swap in");
        let lanterns = ArtistRef {
            id: None,
            name: "The Lanterns".into(),
        };
        assert_eq!(track.artists, [lanterns], "no artist page of YouTube's");
        assert_eq!(track.album_id(), Some(ALBUM));
        assert!(track.thumb.as_deref().unwrap().contains("vi_locker/up1/"));
        assert_eq!(track.upload_entity(), Some("t_po_one"));
        assert_eq!(tracks[1].upload_entity(), None, "an album's, not a song's");
        let Some(More::Tracks(more)) = &page.more else {
            panic!("the rest to come");
        };
        assert_eq!(more.token, "NEXT");
    }

    #[test]
    fn reads_uploaded_albums_and_artists_as_cards() {
        let tile = format!(
            r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"Harbour Lights"}}]}},
            "subtitle":{{"runs":[{{"text":"Album"}},{{"text":" • "}},{{"text":"The Lanterns","navigationEndpoint":{}}}]}},
            "navigationEndpoint":{}}}}}"#,
            browse(ARTIST, "MUSIC_PAGE_TYPE_UNKNOWN"),
            browse(ALBUM, "MUSIC_PAGE_TYPE_ALBUM")
        );
        let grid = format!(
            r#"{{"gridRenderer":{{"items":[{tile}],"continuations":[{{"nextContinuationData":{{"continuation":"MORE"}}}}]}}}}"#
        );
        let wrapped = shelf(&tabs(&format!(
            r#"{{"itemSectionRenderer":{{"contents":[{grid}]}}}}"#
        )))
        .unwrap();
        let next = wrapped.next();
        assert_eq!(next.as_deref(), Some("MORE"), "inside an item section");
        let list = shelf(&tabs(&grid)).unwrap();
        let card = list.items().find_map(Item::card).unwrap();
        assert_eq!((card.kind, card.id.as_str()), (CardKind::Album, ALBUM));
        assert_eq!(card.subtitle, "Album • The Lanterns");
        let page = cards_page(Header::default(), &list, CardKind::Album, "en");
        assert_eq!(page.sections[0].cards().len(), 1);
        let Some(More::Cards(token, CardKind::Album)) = &page.more else {
            panic!("the rest to come a page at a time");
        };
        assert_eq!(token, "MORE");
        let artists = cards_page(Header::default(), &list, CardKind::Artist, "en");
        assert!(artists.sections.is_empty() && artists.more.is_none());

        let row = format!(
            r#"{{"musicResponsiveListItemRenderer":{{"flexColumns":[{},{}],"navigationEndpoint":{}}}}}"#,
            column(r#"{"text":"The Lanterns"}"#),
            column(r#"{"text":"11 songs"}"#),
            browse(ARTIST, "MUSIC_PAGE_TYPE_UNKNOWN")
        );
        let list = shelf(&tabs(&format!(
            r#"{{"musicShelfRenderer":{{"contents":[{row}]}}}}"#
        )))
        .unwrap();
        let card = list.items().find_map(Item::card).unwrap();
        assert_eq!((card.kind, card.id.as_str()), (CardKind::Artist, ARTIST));
        assert_eq!(card.subtitle, "11 songs", "songs, not subscribers");
    }

    #[test]
    fn nothing_uploaded_is_a_header_alone_and_an_unknown_shape_fails() {
        let none = r#"{"itemSectionRenderer":{"contents":[{"messageRenderer":{}}]}}"#;
        let list = shelf(&tabs(none)).unwrap();
        for page in [
            songs_page(Header::default(), &list, "en"),
            cards_page(Header::default(), &list, CardKind::Album, "en"),
        ] {
            assert!(page.header.is_some() && page.sections.is_empty() && page.more.is_none());
        }
        assert!(shelf(&Browsed::read("{}").unwrap()).is_err());
    }

    #[test]
    fn later_pages_keep_what_deleting_takes() {
        let json = format!(
            r#"{{"continuationContents":{{"musicShelfContinuation":{{"contents":[{}]}}}}}}"#,
            song("up3", "t_po_three")
        );
        let list = crate::api::parse::continued(&json).unwrap().unwrap();
        let (tracks, next) = playlist::rows_in(&list, "en");
        let tracks = playlist::keep_entries(tracks, false);
        assert_eq!(tracks[0].upload_entity(), Some("t_po_three"));
        assert_eq!(next, None);
    }
}
