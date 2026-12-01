//! An artist's page, with the whole discography asked for beside it.

use serde::Deserialize;

use crate::api::{
    ArtistRef, Card, CardKind, CardLayout, Header, Page, QueueMode, Result, Track,
    convert::{card_section, track_section},
    err,
    format::compact,
    innertube::{Query, logged_in},
    parse::{
        Browse, Browsed, Columns, DOT, Item, List, Run, Runs, ThumbnailRenderer, TwoRow, continued,
        count, describe, is_year, parts, proto::text_field, release_type,
    },
};

/// The discography's params: every kind of release, newest first.
const NEWEST_FIRST: &str = "ggMIegYQARoCAQI%3D";

/// The page as the account sees it, for whether it is subscribed, and the
/// discography alongside it, signed out. The page's own releases stand in
/// should the discography fail or add nothing.
pub(super) async fn artist(q: &Query, id: &str) -> Result<Page> {
    let (artist, all) = tokio::join!(
        q.as_user(|q| async move { fetch(&q, id).await }),
        discography(q, id),
    );
    let mut artist = artist?;
    let shown = artist.releases.len();
    // An alias's discography is already the artist's, so it is asked again
    // only should it fail or add nothing.
    let all = match all {
        Ok(all) if all.len() > shown => Ok(all),
        _ if artist.id != id => discography(q, &artist.id).await,
        other => other,
    };
    match all {
        Ok(all) if all.len() > shown => artist.releases = all,
        Ok(_) => {}
        Err(e) => log::warn!("could not load the artist's discography: {e}"),
    }
    Ok(artist.into_page())
}

/// The page's songs alone, without the discography.
pub(super) async fn top_songs(q: &Query, id: &str) -> Result<Vec<Track>> {
    Ok(fetch(q, id).await?.songs)
}

/// The page by `id`, asked again by the artist's own ID should `id` be an
/// alias's (a secondary channel).
async fn fetch(q: &Query, id: &str) -> Result<Artist> {
    let answer = ask(q, id).await?;
    Ok(match answer.own_id().filter(|own| own != id) {
        Some(own) => ask(q, &own).await?.artist(own),
        None => answer.artist(id.to_owned()),
    })
}

async fn ask(q: &Query, id: &str) -> Result<ArtistAnswer> {
    read(&q.browse(id, None).await.map_err(err)?)
}

fn read(body: &str) -> Result<ArtistAnswer> {
    let mut answer: ArtistAnswer = serde_json::from_str(body).map_err(err)?;
    if answer
        .header
        .music_immersive_header_renderer
        .title
        .runs
        .is_empty()
    {
        return Err("YouTube sent no artist".into());
    }
    answer.signed_in = logged_in(body);
    Ok(answer)
}

/// Every album and single, a page at a time.
async fn discography(q: &Query, id: &str) -> Result<Vec<Release>> {
    let body = q
        .browse(&format!("MPAD{id}"), Some(NEWEST_FIRST))
        .await
        .map_err(err)?;
    let answer = Browsed::read(&body)?;
    let artist = answer.title().ok_or("YouTube sent no discography")?;
    let mut releases = Vec::new();
    let mut token = None;
    for grid in answer.sections()?.lists() {
        add_releases(&mut releases, &grid, &artist);
        token = token.or_else(|| grid.next());
    }
    while let Some(asked) = token {
        let body = q.continuation("browse", &asked).await.map_err(err)?;
        let grid = continued(&body)?.unwrap_or_default();
        let before = releases.len();
        add_releases(&mut releases, &grid, &artist);
        // A page adding nothing or pointing back at itself would ask for ever.
        token = grid
            .next()
            .filter(|next| releases.len() > before && *next != asked);
    }
    Ok(releases)
}

fn add_releases(releases: &mut Vec<Release>, grid: &List, artist: &str) {
    let tiles = grid
        .items()
        .filter_map(|item| tile_card(item.music_two_row_item_renderer?));
    let albums = tiles.filter(|(card, _)| card.kind == CardKind::Album);
    // A tile without a label is a single.
    releases.extend(albums.map(|(card, runs)| release(card, &runs, "Single", artist)));
}

/// An artist's page as read, before it becomes a `Page`.
struct Artist {
    /// The artist's own ID, which an alias's page leads to.
    id: String,
    header: Header,
    /// The top songs, then the videos and other songs the shelves hold.
    songs: Vec<Track>,
    releases: Vec<Release>,
    playlists: Vec<Card>,
    similar: Vec<Card>,
}

struct Release {
    card: Card,
    /// A single or EP rather than an album.
    single: bool,
}

impl Artist {
    fn add(&mut self, item: Item, shelf_type: &'static str, by: &ArtistRef) {
        let track = match (
            item.music_responsive_list_item_renderer,
            item.music_two_row_item_renderer,
        ) {
            (Some(row), _) => row.track(),
            (None, Some(tile)) if tile.navigation_endpoint.watch_endpoint.is_none() => {
                return self.add_tile(tile, shelf_type, &by.name);
            }
            (None, tile) => tile.and_then(TwoRow::card).and_then(|c| c.track),
        };
        self.songs.extend(track.map(|mut t| {
            if t.artists.is_empty() {
                t.artists.push(by.clone());
            }
            t
        }));
    }

    fn add_tile(&mut self, mut tile: TwoRow, shelf_type: &'static str, artist: &str) {
        // A podcast opens as its episodes' playlist.
        if let Some(b) = &mut tile.navigation_endpoint.browse_endpoint
            && b.page_type() == "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"
            && b.browse_id.starts_with("MPSP")
        {
            b.browse_id.replace_range(..4, "");
            let config = &mut b.browse_endpoint_context_supported_configs;
            config.browse_endpoint_context_music_config.page_type =
                "MUSIC_PAGE_TYPE_PLAYLIST".into();
        }
        let Some((mut card, runs)) = tile_card(tile) else {
            return;
        };
        match card.kind {
            CardKind::Album => self.releases.push(release(card, &runs, shelf_type, artist)),
            CardKind::Artist => {
                card.subtitle = describe(card.kind, &runs);
                self.similar.push(card);
            }
            CardKind::Playlist => {
                card.subtitle = describe(card.kind, &runs);
                self.playlists.push(card);
            }
            CardKind::Genre | CardKind::Song => {}
        }
    }

    fn into_page(self) -> Page {
        let (singles, albums): (Vec<_>, Vec<_>) = self.releases.into_iter().partition(|r| r.single);
        let cards = |releases: Vec<Release>| -> Vec<Card> {
            releases.into_iter().map(|r| r.card).collect()
        };
        let sections = [
            track_section("Songs", self.songs, QueueMode::Section),
            card_section("Albums", cards(albums), CardLayout::Carousel),
            card_section("Singles & EPs", cards(singles), CardLayout::Carousel),
            card_section("Featured on", self.playlists, CardLayout::Carousel),
            card_section("Fans might also like", self.similar, CardLayout::Carousel),
        ];
        Page {
            header: Some(self.header),
            sections: sections.into_iter().flatten().collect(),
            ..Default::default()
        }
    }
}

/// A tile's card, with its subtitle's runs to word it from.
fn tile_card(mut tile: TwoRow) -> Option<(Card, Vec<Run>)> {
    let runs = std::mem::take(&mut tile.subtitle.runs);
    Some((tile.card()?, runs))
}

/// An album tile: "Single • 2024", or the year alone under a shelf whose
/// title says what its releases are. The page's artist stands in for the
/// tile's.
fn release(mut card: Card, runs: &[Run], default: &'static str, artist: &str) -> Release {
    let words = || parts(runs).filter_map(|p| Some(p.first()?.text.as_str()));
    let kind = words().find_map(release_type).unwrap_or(default);
    let year = words().rfind(|t| is_year(t));
    let by = (!artist.is_empty()).then_some(artist);
    card.subtitle = [Some(kind), by, year]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(DOT);
    Release {
        card,
        single: matches!(kind, "Single" | "EP"),
    }
}

/// "59.3M" as "59.3M subscribers", reworded as the app words every count.
fn subscribers(text: &str) -> Option<String> {
    count(text).map(|n| format!("{} subscribers", compact(n)))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArtistAnswer {
    header: ArtistHeaderWrap,
    contents: Columns,
    #[serde(skip)]
    signed_in: bool,
}

impl ArtistAnswer {
    /// The artist's own ID, field 3 of the share button's protobuf, which
    /// differs from the one asked for on an alias's page.
    fn own_id(&self) -> Option<String> {
        let share = &self.header.music_immersive_header_renderer.share_endpoint;
        text_field(&share.share_entity_endpoint.serialized_share_entity, 3)
    }

    fn artist(self, id: String) -> Artist {
        let header = self.header.music_immersive_header_renderer;
        let name = header.title.text();
        let subscription = header.subscription_button.subscribe_button_renderer;
        let radio = header
            .start_radio_button
            .button_renderer
            .navigation_endpoint;
        let by = ArtistRef {
            id: Some(id.clone()),
            name: name.clone(),
        };
        let mut artist = Artist {
            header: Header {
                label: "Artist".to_owned(),
                title: name,
                subtitle: (subscription.as_ref())
                    .and_then(|s| subscribers(&s.subscriber_count_text.text()))
                    .unwrap_or_default(),
                // Wide banners must keep their aspect, so the largest as is.
                thumb: header
                    .thumbnail
                    .music_thumbnail_renderer
                    .thumbnail
                    .largest(),
                round: true,
                banner: true,
                // In `watchPlaylistEndpoint` for this client version, `watchEndpoint` for older ones.
                radio_id: (radio.watch_endpoint.or(radio.watch_playlist_endpoint))
                    .map(|w| w.playlist_id)
                    .filter(|id| !id.is_empty()),
                // Signed out, YouTube says false whatever the account does.
                subscribed: (subscription.as_ref())
                    .filter(|_| self.signed_in)
                    .map(|s| s.subscribed),
                channel_id: subscription
                    .map(|s| s.channel_id)
                    .filter(|id| !id.is_empty()),
                artist_id: Some(id.clone()),
                ..Default::default()
            },
            id,
            songs: Vec::new(),
            releases: Vec::new(),
            playlists: Vec::new(),
            similar: Vec::new(),
        };
        let sections = self
            .contents
            .single_column_browse_results_renderer
            .sections();
        for shelf in sections.into_iter().flat_map(|s| s.lists()) {
            if artist.header.shuffle_playlist.is_none() {
                // The top songs' "Show all", their playlist.
                let all = shelf
                    .bottom_endpoint
                    .browse_endpoint
                    .as_ref()
                    .and_then(Browse::card);
                artist.header.shuffle_playlist =
                    all.and_then(|(kind, id)| (kind == CardKind::Playlist).then_some(id));
            }
            let shelf_type = release_type(&shelf.title()).unwrap_or("Album");
            for item in shelf.items() {
                artist.add(item, shelf_type, &by);
            }
        }
        artist
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistHeaderWrap {
    #[serde(alias = "musicVisualHeaderRenderer")]
    music_immersive_header_renderer: ArtistHeader,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ArtistHeader {
    title: Runs,
    subscription_button: SubscriptionButton,
    thumbnail: ThumbnailRenderer,
    share_endpoint: ShareEndpoint,
    start_radio_button: RadioButton,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SubscriptionButton {
    subscribe_button_renderer: Option<Subscription>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Subscription {
    subscriber_count_text: Runs,
    subscribed: bool,
    channel_id: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ShareEndpoint {
    share_entity_endpoint: ShareEntity,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ShareEntity {
    serialized_share_entity: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RadioButton {
    button_renderer: RadioRenderer,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RadioRenderer {
    navigation_endpoint: RadioEndpoint,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RadioEndpoint {
    watch_endpoint: Option<PlaylistRef>,
    watch_playlist_endpoint: Option<PlaylistRef>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PlaylistRef {
    playlist_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Section;

    const OWN: &str = "UClmXPfaYhXOYsNn_QUyheWQ";
    /// Field 3 holding `OWN`, as an alias's share button carries it.
    const SHARED: &str = "GhhVQ2xtWFBmYVloWE9Zc05uX1FVeWhlV1E%3D";

    fn page(logged_in: &str, share: &str) -> String {
        let browse = |id: &str, page: &str| {
            format!(
                r#"{{"browseEndpoint":{{"browseId":"{id}","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"MUSIC_PAGE_TYPE_{page}"}}}}}}}}"#
            )
        };
        let tile = |title: &str, subtitle: &str, nav: &str| {
            format!(
                r#"{{"musicTwoRowItemRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}},"subtitle":{{"runs":{subtitle}}},"navigationEndpoint":{nav}}}}}"#
            )
        };
        let carousel = |title: &str, tiles: &[String]| {
            format!(
                r#"{{"musicCarouselShelfRenderer":{{"header":{{"musicCarouselShelfBasicHeaderRenderer":{{"title":{{"runs":[{{"text":"{title}"}}]}}}}}},"contents":[{}]}}}}"#,
                tiles.join(",")
            )
        };
        let row = |id: &str, artist: &str| {
            format!(
                r#"{{"musicResponsiveListItemRenderer":{{"playlistItemData":{{"videoId":"{id}"}},"flexColumns":[
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{{"text":"Song {id}"}}]}}}}}},
                {{"musicResponsiveListItemFlexColumnRenderer":{{"text":{{"runs":[{artist}]}}}}}}]}}}}"#
            )
        };
        let dot = r#"{"text":" • "}"#;
        let sections = [
            format!(
                r#"{{"musicShelfRenderer":{{"contents":[{},{}],"bottomEndpoint":{}}}}}"#,
                row(
                    "aaaaaaaaaaa",
                    &format!(
                        r#"{{"text":"Ed Sheeran","navigationEndpoint":{}}}"#,
                        browse(OWN, "ARTIST")
                    )
                ),
                row("bbbbbbbbbbb", ""),
                browse("VLOLAK5uy_top", "PLAYLIST"),
            ),
            carousel(
                "Albums",
                &[tile(
                    "Divide",
                    r#"[{"text":"2017"}]"#,
                    &browse("MPREb_a", "ALBUM"),
                )],
            ),
            carousel(
                "Singles & EPs",
                &[
                    tile(
                        "Sapphire",
                        &format!(r#"[{{"text":"Single"}},{dot},{{"text":"2025"}}]"#),
                        &browse("MPREb_s", "ALBUM"),
                    ),
                    tile(
                        "No.5",
                        &format!(r#"[{{"text":"EP"}},{dot},{{"text":"2019"}}]"#),
                        &browse("MPREb_e", "ALBUM"),
                    ),
                    tile(
                        "Perfect",
                        r#"[{"text":"2017"}]"#,
                        &browse("MPREb_y", "ALBUM"),
                    ),
                ],
            ),
            carousel(
                "Videos",
                &[tile(
                    "Shape of You",
                    r#"[{"text":"Ed Sheeran"}]"#,
                    r#"{"watchEndpoint":{"videoId":"JGwWNGJdvx8","watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}}}"#,
                )],
            ),
            carousel(
                "Featured on",
                &[
                    tile(
                        "Hits",
                        &format!(r#"[{{"text":"Playlist"}},{dot},{{"text":"YouTube Music"}}]"#),
                        &browse("VLRDCLAK5uy_hits", "PLAYLIST"),
                    ),
                    tile(
                        "Mine",
                        &format!(
                            r#"[{{"text":"Playlist"}},{dot},{{"text":"Ed Sheeran","navigationEndpoint":{}}},{dot},{{"text":"82M views"}}]"#,
                            browse(OWN, "ARTIST")
                        ),
                        &browse("VLPLmine", "PLAYLIST"),
                    ),
                ],
            ),
            carousel(
                "Podcasts",
                &[tile(
                    "Talks",
                    r#"[{"text":"Ed"}]"#,
                    &browse("MPSPPLtalks", "PODCAST_SHOW_DETAIL_PAGE"),
                )],
            ),
            carousel(
                "Fans might also like",
                &[
                    tile(
                        "Lewis",
                        r#"[{"text":"3.83M monthly audience"}]"#,
                        &browse("UClewis", "ARTIST"),
                    ),
                    tile("New", r#"[]"#, &browse("UCnew", "ARTIST")),
                    tile("Channel", r#"[]"#, &browse("UCchannel", "USER_CHANNEL")),
                ],
            ),
        ];
        format!(
            r#"{{"responseContext":{{"serviceTrackingParams":[{{"params":[{{"key":"logged_in","value":"{logged_in}"}}]}}]}},
            "header":{{"musicImmersiveHeaderRenderer":{{"title":{{"runs":[{{"text":"Ed Sheeran"}}]}},
              "subscriptionButton":{{"subscribeButtonRenderer":{{"subscriberCountText":{{"runs":[{{"text":"59.3M"}}]}},"subscribed":true,"channelId":"UC0C-alias"}}}},
              "thumbnail":{{"musicThumbnailRenderer":{{"thumbnail":{{"thumbnails":[{{"url":"small","width":540}},{{"url":"wide","width":2880}},{{"url":"mid","width":1440}}]}}}}}},
              "shareEndpoint":{{"shareEntityEndpoint":{{"serializedShareEntity":"{share}"}}}},
              "startRadioButton":{{"buttonRenderer":{{"navigationEndpoint":{{"watchPlaylistEndpoint":{{"playlistId":"RDEM_ed"}}}}}}}}}}}},
            "contents":{{"singleColumnBrowseResultsRenderer":{{"tabs":[{{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[{}]}}}}}}}}]}}}}}}"#,
            sections.join(",")
        )
    }

    fn built(logged_in: &str) -> Page {
        read(&page(logged_in, SHARED))
            .unwrap()
            .artist(OWN.to_owned())
            .into_page()
    }

    fn cards<'a>(page: &'a Page, title: &str) -> Vec<(&'a str, &'a str)> {
        page.sections
            .iter()
            .find_map(|s| match s {
                Section::Cards {
                    title: t, cards, ..
                } if t == title => Some(
                    cards
                        .iter()
                        .map(|c| (c.id.as_str(), c.subtitle.as_str()))
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn reads_the_header() {
        let page = built("1");
        let header = page.header.as_ref().unwrap();
        assert_eq!(header.title, "Ed Sheeran");
        assert_eq!(header.subtitle, "59.3M subscribers");
        assert_eq!(
            header.thumb.as_deref(),
            Some("wide"),
            "the widest banner as is"
        );
        assert!(header.round && header.banner);
        assert_eq!(header.shuffle_playlist.as_deref(), Some("OLAK5uy_top"));
        assert_eq!(header.radio_id.as_deref(), Some("RDEM_ed"));
        assert_eq!(header.subscribed, Some(true));
        assert_eq!(header.channel_id.as_deref(), Some("UC0C-alias"));
        assert_eq!(header.artist_id.as_deref(), Some(OWN));
    }

    #[test]
    fn knows_no_subscription_from_an_answer_served_signed_out() {
        assert_eq!(built("0").header.unwrap().subscribed, None);
    }

    #[test]
    fn rejects_an_answer_with_no_artist() {
        assert!(read("{}").is_err());
    }

    #[test]
    fn follows_the_top_songs_with_the_videos() {
        let page = built("1");
        let Section::Tracks { title, tracks, .. } = &page.sections[0] else {
            panic!("songs first")
        };
        assert_eq!(title, "Songs");
        let ids: Vec<_> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb", "JGwWNGJdvx8"]);
        assert_eq!(
            tracks[1].artists[0].id.as_deref(),
            Some(OWN),
            "the page's artist stands in"
        );
        assert_eq!(tracks[1].artist_names(), "Ed Sheeran");
        assert!(tracks[2].video);
    }

    #[test]
    fn splits_singles_and_eps_from_albums() {
        let page = built("1");
        assert_eq!(
            cards(&page, "Albums"),
            [("MPREb_a", "Album • Ed Sheeran • 2017")]
        );
        assert_eq!(
            cards(&page, "Singles & EPs"),
            [
                ("MPREb_s", "Single • Ed Sheeran • 2025"),
                ("MPREb_e", "EP • Ed Sheeran • 2019"),
                ("MPREb_y", "Single • Ed Sheeran • 2017")
            ],
            "a year alone takes the shelf's kind"
        );
    }

    #[test]
    fn words_playlists_and_artists_as_their_cards() {
        let page = built("1");
        assert_eq!(
            cards(&page, "Featured on"),
            [
                ("RDCLAK5uy_hits", "Playlist"),
                ("PLmine", "Playlist • Ed Sheeran"),
                ("PLtalks", "Playlist")
            ],
            "a podcast as its episodes' playlist"
        );
        assert_eq!(
            cards(&page, "Fans might also like"),
            [("UClewis", "3.83M monthly audience"), ("UCnew", "Artist")],
            "the artist's channel is left out"
        );
    }

    #[test]
    fn finds_an_alias_s_own_id() {
        assert_eq!(
            read(&page("0", SHARED)).unwrap().own_id().as_deref(),
            Some(OWN)
        );
        assert_eq!(read(&page("0", "")).unwrap().own_id(), None);
    }

    #[test]
    fn labels_discography_tiles_by_their_own_type() {
        let grid: List = serde_json::from_str(
            r#"{"items":[{"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Play"}]},
                  "subtitle":{"runs":[{"text":"Album"},{"text":" • "},{"text":"2025"}]},
                  "navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_p","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}},
                {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Untyped"}]},
                  "subtitle":{"runs":[{"text":"2020"}]},
                  "navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_u","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}}}}}}]}"#,
        )
        .unwrap();
        let mut releases = Vec::new();
        add_releases(&mut releases, &grid, "Ed Sheeran");
        let read: Vec<_> = releases
            .iter()
            .map(|r| (r.card.subtitle.as_str(), r.single))
            .collect();
        assert_eq!(
            read,
            [
                ("Album • Ed Sheeran • 2025", false),
                ("Single • Ed Sheeran • 2020", true)
            ]
        );
    }
}
