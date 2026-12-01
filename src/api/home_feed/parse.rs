//! The feed's shelves as sections.

use crate::api::{
    CardLayout, QueueMode, SHELF_SONGS, Section,
    convert::{card_section, track_section},
    parse::{Browsed, Continued, List, Run, Sections, Shelf, each, next_token},
};

/// A track list should the shelf hold songs in rows, else its cards.
fn section(shelf: List) -> Option<Section> {
    let title = &shelf
        .header
        .music_carousel_shelf_basic_header_renderer
        .title;
    let title = (title.runs.iter().find_map(Run::browse_id))
        .and_then(super::linked)
        .map_or_else(|| title.text(), str::to_owned);
    let mut tracks = Vec::new();
    let mut cards = Vec::new();
    // Tracks win over cards, so neither is read past the point it can count.
    for item in shelf.items() {
        if let Some(list) = item.music_responsive_list_item_renderer {
            tracks.extend(list.track());
            if tracks.len() == SHELF_SONGS {
                break;
            }
        } else if tracks.is_empty()
            && let Some(two_row) = item.music_two_row_item_renderer
        {
            cards.extend(two_row.card());
        }
    }
    track_section(&title, tracks, QueueMode::Section)
        .or_else(|| card_section(&title, cards, CardLayout::Carousel))
}

fn shelves(list: &Sections) -> (Vec<Section>, Option<String>) {
    let shelves = each::<Shelf>(&list.contents)
        .filter_map(|s| s.music_carousel_shelf_renderer)
        .filter_map(section)
        .collect();
    (shelves, next_token(&list.continuations))
}

/// A page's shelves and the continuation token of the next page.
pub(super) type Shelves = Result<(Vec<Section>, Option<String>), String>;

pub(super) fn first_page(json: &str) -> Shelves {
    Ok(shelves(Browsed::read(json)?.sections()?))
}

pub(super) fn next_page(json: &str) -> Shelves {
    let answer: Continued = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let list = answer.continuation_contents.section_list_continuation;
    Ok(list.as_ref().map(shelves).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    const PAGE: &str = r#"{"contents":{"singleColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"sectionListRenderer":{
      "contents":[
        {"musicCarouselShelfRenderer":{"header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Listen again"}]}}},
          "contents":[
            {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Matt Hardy 999"}]},
              "subtitle":{"runs":[{"text":"Song"},{"text":" • "},{"text":"Trippie Redd","navigationEndpoint":{"browseEndpoint":{"browseId":"UCa"}}},{"text":" & "},{"text":"Juice WRLD","navigationEndpoint":{"browseEndpoint":{"browseId":"UCb"}}}]},
              "thumbnailRenderer":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":"https://lh3.googleusercontent.com/x=w226-h226","width":226}]}}},
              "navigationEndpoint":{"watchEndpoint":{"videoId":"44zDzdf08s4",
                "watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}}}}},
            {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Broken"}]},
              "thumbnailRenderer":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":"x","width":"wide"}]}}},
              "navigationEndpoint":{"watchEndpoint":{"videoId":"broken"}}}},
            {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"My Supermix"}]},"subtitle":{"runs":[{"text":"Juice WRLD, MXZI"}]},
              "navigationEndpoint":{"browseEndpoint":{"browseId":"VLRDTMAK5uy_kset","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}
          ]}},
        {"musicCarouselShelfRenderer":{"header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Quick picks"}]}}},
          "contents":[
            {"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"TjsfgUkT0eg"},
              "flexColumns":[
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Plug Walk"}]}}},
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Rich The Kid","navigationEndpoint":{"browseEndpoint":{"browseId":"UCr"}}},{"text":" • 565M plays"}]}}},
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"The World Is Yours","navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_1"}}}]}}}]}}
          ]}}
      ],
      "continuations":[{"nextContinuationData":{"continuation":"TOKEN"}}]}}}}]}}}"#;

    #[test]
    fn parses_cards_and_track_shelves() {
        let (sections, token) = first_page(PAGE).unwrap();
        assert_eq!(token.as_deref(), Some("TOKEN"));
        let Section::Cards { title, cards, .. } = &sections[0] else {
            panic!("expected cards")
        };
        assert_eq!(title, "Listen again");
        assert_eq!(cards.len(), 2, "the item in an unexpected shape is skipped");
        assert_eq!(cards[0].kind, CardKind::Song);
        let track = cards[0].track.as_ref().unwrap();
        assert_eq!(track.id, "44zDzdf08s4");
        assert_eq!(track.artist_names(), "Trippie Redd, Juice WRLD");
        assert!(track.video, "an official music video");
        assert_eq!(cards[1].kind, CardKind::Playlist);
        assert_eq!(cards[1].id, "RDTMAK5uy_kset", "VL prefix is dropped");

        let Section::Tracks { title, tracks, .. } = &sections[1] else {
            panic!("expected tracks")
        };
        assert_eq!(title, "Quick picks");
        assert_eq!(tracks[0].title, "Plug Walk");
        assert_eq!(tracks[0].artist_names(), "Rich The Kid");
        assert_eq!(tracks[0].album.as_ref().unwrap().0, "MPREb_1");
        assert!(!tracks[0].video);
    }

    #[test]
    fn knows_linked_shelves_by_their_page() {
        let json = PAGE.replace(
            r#"[{"text":"Listen again"}]"#,
            r#"[{"text":"Replay","navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_listen_again"}}}]"#,
        );
        let (sections, _) = first_page(&json).unwrap();
        assert_eq!(sections[0].title(), "Listen again");
    }

    #[test]
    fn rejects_other_pages() {
        assert!(first_page("{}").is_err());
        assert!(next_page("{}").unwrap().0.is_empty());
        assert!(first_page("not json").is_err());
    }

    #[test]
    fn reads_continuation_pages() {
        let json = r#"{"continuationContents":{"sectionListContinuation":{
            "contents":[{"musicCarouselShelfRenderer":{"header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Mixed for you"}]}}},
              "contents":[{"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"My Mix 1"}]},
                "navigationEndpoint":{"browseEndpoint":{"browseId":"VLRDTMAK5uy_a","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}]}}],
            "continuations":[{"nextContinuationData":{"continuation":""}}]}}}"#;
        let (sections, token) = next_page(json).unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(token, None, "an empty token ends the feed");
    }
}
