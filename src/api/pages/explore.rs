//! Explore's pages: moods and genres, a genre's playlists, the charts and new
//! releases, the same for every account, so asked signed out.

use serde::Deserialize;

use crate::api::{
    Card, CardKind, CardLayout, Header, Page, Result, Track,
    convert::card_section,
    err,
    innertube::Query,
    parse::{Browsed, Item, List, Navigation, Runs, Shelf, UNEXPECTED, each},
};

/// A mood's or genre's chip.
#[derive(Clone)]
pub struct Genre {
    pub card: Card,
    pub mood: bool,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ButtonItem {
    music_navigation_button_renderer: Option<GenreButton>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct GenreButton {
    button_text: Runs,
    solid: Solid,
    click_command: Navigation,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Solid {
    left_stripe_color: Option<u32>,
}

async fn browse(q: &Query, id: &str, params: Option<&str>) -> Result<Browsed> {
    Browsed::read(&q.browse(id, params).await.map_err(err)?)
}

pub(super) async fn genres(q: &Query) -> Result<Vec<Genre>> {
    read_genres(&browse(q, "FEmusic_moods_and_genres", None).await?)
}

/// The last two grids, moods first, as with three the first is picked for
/// the account; a lone grid is the moods.
fn read_genres(page: &Browsed) -> Result<Vec<Genre>> {
    let grids: Vec<List> = each::<Shelf>(&page.sections()?.contents)
        .filter_map(|s| s.grid_renderer)
        .collect();
    let last = &grids[grids.len().saturating_sub(2)..];
    let genres = last.iter().enumerate().flat_map(|(i, grid)| {
        each::<ButtonItem>(&grid.contents).filter_map(move |item| {
            let button = item.music_navigation_button_renderer?;
            let params = button.click_command.browse_endpoint?.params;
            (!params.is_empty()).then(|| Genre {
                card: Card {
                    color: button.solid.left_stripe_color,
                    ..Card::bare(CardKind::Genre, params, button.button_text.text())
                },
                mood: i == 0,
            })
        })
    });
    Ok(genres.collect())
}

/// A genre's page, by the `params` its chip's ID holds.
pub(super) async fn genre(q: &Query, id: &str) -> Result<Page> {
    read_genre(&browse(q, "FEmusic_moods_and_genres_category", Some(id)).await?)
}

/// Its shelves of playlists; shelves of anything else are left out.
fn read_genre(page: &Browsed) -> Result<Page> {
    let shelves = page.sections()?.lists().filter_map(|list| {
        let cards = list.items().filter_map(Item::card);
        let playlists = cards.filter(|c| c.kind == CardKind::Playlist).collect();
        card_section(&list.title(), playlists, CardLayout::Carousel)
    });
    Ok(Page {
        sections: shelves.collect(),
        header: Some(Header {
            label: "Genre".to_owned(),
            title: page.title().unwrap_or_default(),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[derive(Default)]
pub struct Charts {
    /// The Trending playlist, which holds the tracks chart lists now lack.
    pub trending_playlist: Option<String>,
    pub trending: Vec<Track>,
    pub artists: Vec<Card>,
}

pub(super) async fn charts(q: &Query) -> Result<Charts> {
    read_charts(&browse(q, "FEmusic_charts", Some("sgYPRkVtdXNpY19leHBsb3Jl")).await?)
}

/// Shelves whose "More" opens a playlist are chart lists, top songs then
/// trending; the rest hold the chart playlists and the top artists.
fn read_charts(page: &Browsed) -> Result<Charts> {
    let mut charts = Charts::default();
    let mut chart_lists = 0;
    for list in page.sections()?.lists() {
        if list
            .more()
            .is_some_and(|b| b.page_type() == "MUSIC_PAGE_TYPE_PLAYLIST")
        {
            chart_lists += 1;
            if chart_lists == 2 {
                charts.trending = list.items().filter_map(Item::track).collect();
            }
            continue;
        }
        for card in list.items().filter_map(Item::card) {
            match card.kind {
                CardKind::Artist => charts.artists.push(card),
                CardKind::Playlist
                    if charts.trending_playlist.is_none() && card.title.starts_with("Trending") =>
                {
                    charts.trending_playlist = Some(card.id);
                }
                _ => {}
            }
        }
    }
    Ok(charts)
}

pub(super) async fn new_albums(q: &Query) -> Result<Vec<Card>> {
    let list = first_list(&browse(q, "FEmusic_new_releases_albums", None).await?)?;
    let cards = list.items().filter_map(Item::card);
    Ok(cards.filter(|c| c.kind == CardKind::Album).collect())
}

pub(super) async fn new_videos(q: &Query) -> Result<Vec<Track>> {
    let page = browse(q, "FEmusic_new_releases_videos", None).await?;
    Ok(first_list(&page)?.items().filter_map(Item::track).collect())
}

/// New releases come as one grid.
fn first_list(page: &Browsed) -> Result<List> {
    (page.sections()?.lists().next()).ok_or_else(|| UNEXPECTED.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::parse::DOT;

    /// A browse answer holding `sections`.
    fn page(sections: &str) -> Browsed {
        Browsed::read(&format!(
            r#"{{"header":{{"musicHeaderRenderer":{{"title":{{"runs":[{{"text":"Chill"}}]}}}}}},
            "contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":
            {{"sectionListRenderer":{{"contents":[{sections}]}}}}}}}}]}}}}}}"#
        ))
        .unwrap()
    }

    fn button(name: &str, params: &str, colour: &str) -> String {
        format!(
            r#"{{"musicNavigationButtonRenderer":{{"buttonText":{{"runs":[{{"text":"{name}"}}]}},{colour}
            "clickCommand":{{"browseEndpoint":{{"browseId":"FEmusic_moods_and_genres_category","params":"{params}"}}}}}}}}"#
        )
    }

    fn grid(items: &[String]) -> String {
        format!(r#"{{"gridRenderer":{{"items":[{}]}}}}"#, items.join(","))
    }

    const RED: &str = r#""solid":{"leftStripeColor":4293020416},"#;

    #[test]
    fn splits_moods_from_genres_past_the_accounts_pick() {
        let sections = [
            grid(&[button("For you", "pick", RED)]),
            grid(&[button("Chill", "chill", RED), button("Odd", "", RED)]),
            grid(&[button("Jazz", "jazz", ""), r#"{"somethingElse":{}}"#.into()]),
        ];
        let genres = read_genres(&page(&sections.join(","))).unwrap();
        let shown: Vec<_> = (genres.iter())
            .map(|g| (g.card.id.as_str(), g.mood, g.card.color))
            .collect();
        assert_eq!(
            shown,
            [("chill", true, Some(4293020416)), ("jazz", false, None)],
            "the pick and a chip opening nothing are left out"
        );
        assert_eq!(genres[0].card.kind, CardKind::Genre);
        assert_eq!(genres[0].card.title, "Chill");

        let lone = page(&grid(&[button("Chill", "chill", RED)]));
        assert!(read_genres(&lone).unwrap()[0].mood, "a lone grid is moods");
        assert!(read_genres(&Browsed::read("{}").unwrap()).is_err());
    }

    fn tile(title: &str, subtitle: &str, browse: &str, page_type: &str) -> String {
        format!(
            r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}},"subtitle":{{"runs":[{subtitle}]}},
            "thumbnailRenderer":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"https://i.ytimg.com/{title}.jpg","width":226}}]}}}}}},
            "navigationEndpoint":{{"browseEndpoint":{{"browseId":"{browse}",
            "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page_type}"}}}}}}}}}}}}"#
        )
    }

    fn run(text: &str) -> String {
        format!(r#"{{"text":"{text}"}}"#)
    }

    fn linked(text: &str, id: &str) -> String {
        let browse = format!(r#"{{"browseEndpoint":{{"browseId":"{id}"}}}}"#);
        format!(r#"{{"text":"{text}","navigationEndpoint":{browse}}}"#)
    }

    fn shelf(title: &str, items: &[String], more: &str) -> String {
        format!(
            r#"{{"musicCarouselShelfRenderer":{{"header":{{"musicCarouselShelfBasicHeaderRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}}{more}}}}},
            "contents":[{}]}}}}"#,
            items.join(",")
        )
    }

    #[test]
    fn keeps_a_genres_playlists_alone() {
        let dot = run(DOT);
        let youtube = [run("Playlist"), dot.clone(), run("YouTube Music")].join(",");
        let community = [
            run("Playlist"),
            dot.clone(),
            linked("Zara", "UCz"),
            dot.clone(),
            run("3.2K views"),
        ];
        let album = [run("Album"), dot, linked("Tems", "UCt")].join(",");
        let featured = [run("Wizkid"), run(", "), run("Davido")].join(",");
        let grid = format!(
            r#"{{"gridRenderer":{{"header":{{"gridHeaderRenderer":{{"title":{{"runs":[{{"text":"More"}}]}}}}}},"items":[{}]}}}}"#,
            tile("Featured", &featured, "VLRDCLAK2", "PLAYLIST")
        );
        let sections = [
            shelf(
                "Coffee shop blends",
                &[
                    tile("Blend", &youtube, "VLRDCLAK1", "PLAYLIST"),
                    tile("Mine", &community.join(","), "VLPLz", "PLAYLIST"),
                    tile("Album", &album, "MPREb_1", "ALBUM"),
                ],
                "",
            ),
            shelf("Albums", &[tile("Album", &album, "MPREb_2", "ALBUM")], ""),
            grid,
        ];
        let page = read_genre(&page(&sections.join(","))).unwrap();
        assert_eq!(page.header.unwrap().title, "Chill");
        let shown: Vec<_> = (page.sections.iter())
            .map(|s| {
                let cards = s.cards().iter();
                let cards = cards.map(|c| (c.id.as_str(), c.subtitle.as_str()));
                (s.title(), cards.collect::<Vec<_>>())
            })
            .collect();
        let blends = vec![("RDCLAK1", "Playlist"), ("PLz", "Playlist • Zara")];
        assert_eq!(
            shown,
            [
                ("Coffee shop blends", blends),
                ("More", vec![("RDCLAK2", "Playlist")])
            ],
            "the album and the shelf with no playlists are left out"
        );
    }

    #[test]
    fn reads_the_charts() {
        let more = r#","moreContentButton":{"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"VLPLtop",
            "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}"#;
        let row = |id: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{id}"}},"flexColumns":[
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Song {id}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{},{},{}]}}}}}}]}}}}"#,
                linked("Lead", "UCl"),
                run(" & "),
                run("Guest")
            )
        };
        let artist = |name: &str, subtitle: &str, page_type: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"flexColumns":[
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{name}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"{subtitle}"}}]}}}}}}],
                "navigationEndpoint":{{"browseEndpoint":{{"browseId":"UC{name}",
                "browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page_type}"}}}}}}}}}}}}"#
            )
        };
        let chart = |title: &str, id: &str| tile(title, &run("Chart"), id, "PLAYLIST");
        let sections = [
            r#"{"musicShelfRenderer":{"subheaders":[]}}"#.to_owned(),
            shelf("Top songs", &[row("top_song_01")], more),
            shelf("Trending", &[row("trending_01"), row("trending_02")], more),
            shelf(
                "Video charts",
                &[
                    chart("Top 100", "VLPLa"),
                    chart("Trending 20 United Kingdom", "VLOLtrend"),
                    chart("Trending again", "VLOLlater"),
                ],
                "",
            ),
            shelf(
                "Top artists",
                &[
                    artist("Eminem", "67.6M subscribers", "ARTIST"),
                    artist("New", "", "ARTIST"),
                    artist("Someone", "12 subscribers", "USER_CHANNEL"),
                ],
                "",
            ),
        ];
        let charts = read_charts(&page(&sections.join(","))).unwrap();
        let first = charts.trending_playlist.as_deref();
        assert_eq!(first, Some("OLtrend"), "the first, without VL");
        let trending: Vec<_> = charts.trending.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(trending, ["trending_01", "trending_02"], "the second list");
        let guests = charts.trending[0].artist_names();
        assert_eq!(guests, "Lead, Guest", "unlinked guests kept");
        let artists: Vec<_> = (charts.artists.iter())
            .map(|a| (a.id.as_str(), a.subtitle.as_str()))
            .collect();
        assert_eq!(
            artists,
            [("UCEminem", "67.6M subscribers"), ("UCNew", "Artist")],
            "a profile has no page"
        );
    }

    #[test]
    fn reads_new_releases() {
        let video = format!(
            r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"Mama!"}}]}},
            "subtitle":{{"runs":[{},{},{},{},{}]}},
            "navigationEndpoint":{{"watchEndpoint":{{"videoId":"H46cu415aR4",
            "watchEndpointMusicSupportedConfigs":{{"watchEndpointMusicConfig":{{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}}}}}}}}}}}"#,
            linked("Rema", "UCr"),
            run(" & "),
            run("Guest"),
            run(DOT),
            run("38K views")
        );
        let album = tile("Album", &run("Album"), "MPREb_1", "ALBUM");
        let json = page(&grid(&[video, album]));
        let list = first_list(&json).unwrap();
        let videos: Vec<Track> = list.items().filter_map(Item::track).collect();
        assert_eq!(videos.len(), 1, "the album is no song");
        assert_eq!(videos[0].id, "H46cu415aR4");
        assert_eq!(videos[0].artist_names(), "Rema, Guest");
        assert!(videos[0].video);
        let albums: Vec<Card> = (list.items().filter_map(Item::card))
            .filter(|c| c.kind == CardKind::Album)
            .collect();
        assert_eq!(albums.len(), 1, "the video is no album");
        assert_eq!(albums[0].subtitle, "Album");
    }
}
