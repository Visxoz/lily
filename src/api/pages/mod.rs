mod artist;
mod explore;
mod library;
mod next;
mod playlist;
mod replays;
mod search;
mod uploads;

use std::ops::Range;

pub(super) use explore::Genre;
pub use replays::Replays;

use super::{
    Api, Card, CardKind, CardLayout, Header, Lyrics, More, Page, QueueMode, Result, Route,
    SHELF_SONGS, Section, Track,
    convert::{card_section, library_list, track_section},
    format::playlist_meta,
    home_feed,
    import::ImportRow,
    innertube::Query,
    is_upload_page, is_video_id, lyrics,
};
use crate::http::FetchError;
use crate::i18n::{tr, tr_noop};

const HOME_SHELF: usize = 20;
const HOME_GENRES: usize = 12;

fn genre_section<'a>(
    title: &str,
    genres: impl Iterator<Item = &'a Genre>,
    layout: CardLayout,
) -> Option<Section> {
    card_section(title, genres.map(|g| g.card.clone()).collect(), layout)
}

fn sections_page(sections: Vec<Section>) -> Page {
    Page {
        sections,
        ..Default::default()
    }
}

/// Adds the cards after `token` to `cards`, answering the next token while
/// the list goes on; `Err` should the step fail, add nothing or point at
/// itself, as asking on would loop.
async fn more_cards(
    q: &Query,
    token: &str,
    kind: CardKind,
    cards: Option<&mut Vec<Card>>,
) -> std::result::Result<Option<String>, ()> {
    let (added, next) = (library::library_cards(q, token, kind).await)
        .map_err(|e| log::warn!("could not load more cards: {e}"))?;
    let stuck = added.is_empty() || next.as_deref() == Some(token);
    if let Some(cards) = cards {
        cards.extend(added);
    }
    match next {
        Some(_) if stuck => Err(()),
        next => Ok(next),
    }
}

impl Api {
    pub async fn page(&self, route: &Route, signed_in: bool) -> Result<Page> {
        let q = &self.query();
        match route {
            Route::Home => self.home(signed_in).await,
            Route::Explore => self.explore().await,
            Route::Library => self.library().await,
            Route::History => history(q).await,
            Route::Downloads | Route::LocalFiles | Route::ReleaseRadar | Route::Replay(_) => {
                Err("only on this PC".into())
            }
            Route::Search(query, None) => search::search(q, query).await,
            Route::Search(query, Some(kind)) => {
                let (page, more) = search::search_kind(q, query, *kind).await?;
                Ok(Page {
                    more: more.map(More::Search),
                    ..page
                })
            }
            Route::Uploads(list) => uploads::page(q, *list).await,
            Route::Album(id) => playlist::album(q, id).await,
            Route::Playlist(id) => {
                let (page, more) = playlist::playlist(q, id).await?;
                Ok(Page {
                    more: more.map(More::Tracks),
                    ..page
                })
            }
            Route::Podcast(id) => {
                let (page, more) = playlist::podcast(q, id).await?;
                Ok(Page {
                    more: more.map(More::Tracks),
                    ..page
                })
            }
            Route::Artist(id) if is_upload_page(id) => uploads::artist(q, id).await,
            Route::Artist(id) => artist::artist(q, id).await,
            Route::Genre(id) => explore::genre(q, id).await,
        }
    }

    /// Kept for the session; a failure isn't, so the next page asks again.
    async fn genres(&self, q: &Query) -> Result<&[Genre]> {
        let genres = self.genres.get_or_try_init(|| explore::genres(q)).await;
        genres.map(Vec::as_slice)
    }

    /// The personal feed signed in (the app picks a stand-in should it fail),
    /// else the charts. The first sends last run's visitor ID, not waiting for one.
    async fn home(&self, signed_in: bool) -> Result<Page> {
        let saved = self.saved_visitor.lock().ok().and_then(|mut v| v.take());
        if signed_in {
            // Its own retries cover refusals; a fresh ID would only delay the saved feed.
            return self.personal_home(saved.as_deref()).await;
        }
        if let Some(visitor) = saved {
            match self
                .public_home(&self.query().visitor(Some(&visitor)))
                .await
            {
                Ok(page) => return Ok(page),
                Err(e) => log::debug!("home with last run's visitor ID failed: {e}"),
            }
        }
        self.public_home(&self.query()).await
    }

    async fn personal_home(&self, visitor: Option<&str>) -> Result<Page> {
        let q = self.user_query();
        let mut feed = home_feed::Feed::first(&q, visitor).await?;
        let mut sections = feed.release();
        while sections.is_empty() && !feed.done() {
            feed.next(&q).await?;
            sections = feed.release();
        }
        if sections.is_empty() {
            return Err("the personal home feed was empty".into());
        }
        Ok(Page {
            header: None,
            sections,
            more: (!feed.done()).then_some(More::Shelves(feed)),
            ..Default::default()
        })
    }

    async fn public_home(&self, q: &Query) -> Result<Page> {
        // Trending follows the charts without waiting on the rest.
        let charts = async {
            let charts = explore::charts(q).await?;
            // Chart lists come empty now; the Trending playlist has the tracks.
            let trending = match &charts.trending_playlist {
                Some(id) => playlist::all_tracks(q, id, SHELF_SONGS)
                    .await
                    .unwrap_or_default(),
                None => charts.trending,
            };
            Ok::<_, String>((trending, charts.artists))
        };
        let genres = async { self.genres(q).await.unwrap_or_default() };
        let (charts, new_albums, genres) =
            tokio::join!(charts, explore::new_albums(q, HOME_SHELF), genres);
        let (trending, mut artists) = charts?;
        artists.truncate(HOME_SHELF);
        let sections = [
            track_section(
                tr!("Trending"),
                trending.into_iter().take(SHELF_SONGS).collect(),
                QueueMode::Section,
            ),
            card_section(
                tr!("New releases"),
                new_albums.unwrap_or_default(),
                CardLayout::Carousel,
            ),
            card_section(tr!("Top artists"), artists, CardLayout::Carousel),
            genre_section(
                tr!("Browse moods & genres"),
                genres.iter().take(HOME_GENRES),
                CardLayout::Chips,
            ),
        ];
        Ok(sections_page(sections.into_iter().flatten().collect()))
    }

    async fn explore(&self) -> Result<Page> {
        let q = &self.query();
        let (genres, new_albums, new_videos) = tokio::join!(
            self.genres(q),
            explore::new_albums(q, usize::MAX),
            explore::new_videos(q, HOME_SHELF)
        );
        let genres = genres?;
        let sections = [
            genre_section(
                tr!("Moods & moments"),
                genres.iter().filter(|g| g.mood),
                CardLayout::Tiles,
            ),
            genre_section(
                tr!("Genres"),
                genres.iter().filter(|g| !g.mood),
                CardLayout::Tiles,
            ),
            card_section(
                tr!("New albums & singles"),
                new_albums.unwrap_or_default(),
                CardLayout::Grid,
            ),
            track_section(
                tr!("New music videos"),
                new_videos.unwrap_or_default(),
                QueueMode::Radio,
            ),
        ];
        Ok(sections_page(sections.into_iter().flatten().collect()))
    }

    async fn library(&self) -> Result<Page> {
        let q = &self.query();
        let (playlist_cards, albums, artists, podcasts) = tokio::join!(
            playlist::library_playlists(q),
            library::library_cards(q, library::ALBUMS, CardKind::Album),
            library::library_cards(q, library::ARTISTS, CardKind::Artist),
            library::library_cards(q, library::PODCASTS, CardKind::Podcast),
        );
        let mut sections: Vec<Section> =
            card_section(tr!("Playlists"), playlist_cards?, CardLayout::Grid)
                .into_iter()
                .collect();
        let lists = [
            (CardKind::Album, tr!("Albums"), albums),
            (CardKind::Artist, tr!("Artists"), artists),
            (CardKind::Podcast, tr!("Podcasts"), podcasts),
        ];
        let mut rest = Vec::new();
        for (kind, title, list) in lists {
            let (cards, next) = list.unwrap_or_default();
            // No point fetching more of a list that isn't on the page.
            if let Some(next) = next.filter(|_| !cards.is_empty()) {
                rest.push((kind, next));
            }
            sections.extend(card_section(title, cards, CardLayout::Grid));
        }
        Ok(Page {
            sections,
            albums_cut_short: rest.first().is_some_and(|(k, _)| *k == CardKind::Album),
            more: (!rest.is_empty()).then_some(More::Library(rest)),
            ..Default::default()
        })
    }

    /// Liked music followed by the saved playlists, for the sidebar.
    pub async fn library_playlists(&self) -> Result<Vec<Card>> {
        playlist::library_playlists(&self.query()).await
    }

    /// Fetches the next step of `page.more`, leaving `more` set while another
    /// follows; keeps what arrived on a failure, and says whether all came.
    pub async fn complete(&self, mut page: Page) -> (Page, bool) {
        let q = &self.query();
        let mut whole = true;
        match page.more.take() {
            None => {}
            // The rest, up to `PLAYLIST_LIMIT`, in one go.
            Some(More::Tracks(rest)) => {
                let count = rest.count;
                let own = page.header.as_ref().is_some_and(|h| h.editable);
                let shown = page.header_tracks().len();
                let (extra, all) = playlist::playlist_rest(q, rest, shown, own).await;
                whole = all;
                if let Some(Section::Tracks { tracks, .. }) = page.sections.first_mut() {
                    tracks.extend(extra);
                }
                let meta = playlist_meta(count, page.header_tracks(), whole);
                if let Some(header) = &mut page.header {
                    header.meta = meta;
                }
            }
            // A page at a time: songs as their rows near the end, cards at once.
            Some(More::Search(token)) => {
                let Some(section) = page.sections.first_mut() else {
                    return (page, whole);
                };
                match search::search_more(q, &token, section).await {
                    Ok(next) => page.more = next.map(More::Search),
                    Err(e) => {
                        log::warn!("could not load more search results: {e}");
                        whole = false;
                        // Songs retry as rows near the end; cards would loop.
                        if let Section::Tracks { .. } = section {
                            page.more = Some(More::Search(token));
                        }
                    }
                }
            }
            Some(More::Shelves(mut feed)) => {
                if let Err(e) = feed.next(&self.user_query()).await {
                    log::warn!("could not load more of the home feed: {e}");
                    whole = false;
                }
                page.sections.extend(feed.release());
                if !feed.done() {
                    page.more = Some(More::Shelves(feed));
                }
            }
            // One page of the first list per step, so leaving Library stops it.
            Some(More::Library(mut rest)) => {
                if let Some((kind, token)) = rest.first_mut() {
                    let cards = library_list(&mut page.sections, *kind);
                    match more_cards(q, token, *kind, cards).await {
                        Ok(Some(next)) => *token = next,
                        Ok(None) => {
                            if *kind == CardKind::Album {
                                page.albums_cut_short = false;
                            }
                            rest.remove(0);
                        }
                        Err(()) => {
                            whole = false;
                            rest.clear();
                        }
                    }
                }
                page.more = (!rest.is_empty()).then_some(More::Library(rest));
            }
            Some(More::Cards(token, kind)) => {
                let cards = match page.sections.first_mut() {
                    Some(Section::Cards { cards, .. }) => Some(cards),
                    _ => None,
                };
                match more_cards(q, &token, kind, cards).await {
                    Ok(next) => page.more = next.map(|next| More::Cards(next, kind)),
                    Err(()) => whole = false,
                }
            }
        }
        (page, whole)
    }

    /// Tracks of an album, playlist or artist, for playing a card directly.
    pub async fn card_tracks(&self, kind: CardKind, id: &str) -> Result<Vec<Track>> {
        match kind {
            // `header_tracks`, taken rather than cloned.
            CardKind::Album => Ok(playlist::album(&self.query(), id)
                .await?
                .into_header_tracks()),
            CardKind::Playlist => self.playlist_tracks(id).await,
            // shortcut: an uploaded artist's first page of songs alone; load
            // the rest as its page does should people miss them.
            CardKind::Artist if is_upload_page(id) => Ok(uploads::artist(&self.query(), id)
                .await?
                .into_header_tracks()),
            // Top songs only, skipping the page's discography request.
            CardKind::Artist => artist::top_songs(&self.query(), id).await,
            // A show plays from its page, and its hundreds of hour-long
            // episodes are never downloaded at a click.
            CardKind::Genre | CardKind::Song | CardKind::Podcast => Ok(Vec::new()),
        }
    }

    /// A playlist up to `PLAYLIST_LIMIT`, as its owner sees it.
    pub async fn playlist_tracks(&self, id: &str) -> Result<Vec<Track>> {
        playlist::playlist_tracks(&self.query(), id).await
    }

    /// The releases an artist's page shows, in one signed-out request.
    pub async fn latest_releases(
        &self,
        artist_id: &str,
    ) -> std::result::Result<Vec<Card>, FetchError> {
        artist::releases(&self.query(), artist_id).await
    }

    pub async fn radio(&self, radio_id: &str) -> Result<Vec<Track>> {
        next::radio(&self.query(), radio_id).await
    }

    pub async fn track_radio(&self, video_id: &str) -> Result<Vec<Track>> {
        next::track_radio(&self.query(), video_id, false).await
    }

    /// The song itself, then its radio.
    pub async fn song_radio(&self, video_id: &str) -> Result<Vec<Track>> {
        next::track_radio(&self.query(), video_id, true).await
    }

    /// A music video's song, by title and artists; uploads (slowed edits and
    /// the like) have none.
    pub async fn song_version(&self, video: &Track) -> Result<Option<Track>> {
        search::song_version(&self.query(), video).await
    }

    /// One search for `rows`, which share a title and artist, and the song
    /// each matches, if any.
    pub async fn find_songs(&self, rows: &[ImportRow]) -> Result<Vec<Option<Track>>> {
        let Some(first) = rows.first() else {
            return Ok(Vec::new());
        };
        let songs = search::songs(&self.query(), &first.query()).await?;
        Ok(rows.iter().map(|row| row.song(&songs).cloned()).collect())
    }

    /// YouTube's lyrics, or another site's better ones that agree with them,
    /// first, then the rest that agree, one per source.
    pub async fn lyrics(&self, track: &Track) -> Result<lyrics::Found> {
        // A local file's name never leaves the PC, nor an upload's YouTube,
        // and an episode has no lyrics to find.
        if !is_video_id(&track.id) || track.upload || track.is_episode() {
            return Ok(lyrics::Found::default());
        }
        let q = &self.query();
        let details = next::details(q, &track.id);
        // Only other sites need the length, and a music video never asks them.
        if track.duration.is_some() || track.video {
            let own = async { youtube_lyrics(q, details.await?.lyrics_id).await };
            return lyrics::find(track, own).await;
        }
        // Home's rows lack it, so YouTube's details come first.
        let details = details.await?;
        let track = Track {
            duration: details.duration,
            ..track.clone()
        };
        lyrics::find(&track, youtube_lyrics(q, details.lyrics_id)).await
    }

    /// Where a song is sung, by YouTube's timed lyrics; never the hub, so a
    /// song merely played starts no pass check.
    pub async fn sung(&self, id: &str) -> Result<Option<Vec<Range<f64>>>> {
        let details = next::details(&self.query(), id).await?;
        let Some(lyrics_id) = details.lyrics_id else {
            return Ok(None);
        };
        Ok(lyrics::timed(&lyrics_id)
            .await?
            .as_ref()
            .and_then(Lyrics::sung))
    }

    /// Asked signed out, as it is the same for everyone.
    pub async fn replays(&self, id: &str) -> Result<Option<Replays>> {
        replays::replays(&self.query(), id).await
    }

    pub async fn suggestions(&self, query: &str) -> Vec<String> {
        next::suggestions(&self.query(), query).await
    }
}

/// The account's history, newest first, so other devices' plays show too.
// shortcut: the first page only; follow its continuation if people scroll past it.
async fn history(q: &Query) -> Result<Page> {
    let tracks = library::history(q).await?;
    let Some(section) = track_section("", tracks, QueueMode::Section) else {
        return Err(tr_noop!("Songs you play will show up here.").into());
    };
    Ok(Page {
        header: Some(Header {
            label: tr!("Recently played").to_owned(),
            title: tr!("History").to_owned(),
            // No count: the first page's isn't the whole history's.
            ..Default::default()
        }),
        sections: vec![section],
        ..Default::default()
    })
}

/// YouTube's timed lyrics, else its plain ones.
async fn youtube_lyrics(q: &Query, lyrics_id: Option<String>) -> Result<Option<Lyrics>> {
    let Some(lyrics_id) = lyrics_id else {
        return Ok(None);
    };
    match lyrics::timed(&lyrics_id).await {
        Ok(Some(lyrics)) => return Ok(Some(lyrics)),
        Ok(None) => log::debug!("timed lyrics came in an unknown shape"),
        Err(e) => log::debug!("timed lyrics failed: {e}"),
    }
    let plain = next::lyrics(q, &lyrics_id).await?;
    Ok(plain.map(|(body, footer)| Lyrics::plain(&body, footer)))
}
