mod artist;
mod explore;
mod library;
mod next;
mod playlist;
mod search;

use std::ops::Range;

pub(super) use explore::Genre;

use super::{
    Api, Card, CardKind, CardLayout, Header, Lyrics, More, Page, QueueMode, Result, Route,
    SHELF_SONGS, Section, Track,
    convert::{ALBUMS, card_section, saved_albums, track_section},
    format::playlist_meta,
    home_feed,
    innertube::Query,
    is_song_version, is_video_id, lyrics, video_id,
};

const HOME_SHELF: usize = 20;
const HOME_GENRES: usize = 12;

fn chips(title: &str, genres: impl Iterator<Item = Genre>) -> Option<Section> {
    card_section(title, genres.map(|g| g.card).collect(), CardLayout::Chips)
}

fn sections_page(sections: Vec<Section>) -> Page {
    Page {
        sections,
        ..Default::default()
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
            Route::Downloads | Route::LocalFiles => Err("only on this PC".into()),
            Route::Search(query, None) => search::search(q, query).await,
            Route::Search(query, Some(kind)) => {
                let (page, more) = search::search_kind(q, query, *kind).await?;
                Ok(Page {
                    more: more.map(More::Search),
                    ..page
                })
            }
            Route::Album(id) => playlist::album(q, id).await,
            Route::Playlist(id) => {
                let (page, more) = playlist::playlist(q, id).await?;
                Ok(Page {
                    more: more.map(More::Tracks),
                    ..page
                })
            }
            Route::Artist(id) => artist::artist(q, id).await,
            Route::Genre(id) => explore::genre(q, id).await,
        }
    }

    /// The moods & genres list, kept for the session once fetched. A failure
    /// isn't kept, so the next page to want it asks again.
    async fn genres(&self, q: &Query) -> Result<Vec<Genre>> {
        self.genres
            .get_or_try_init(|| explore::genres(q))
            .await
            .cloned()
    }

    /// The personal feed when signed in, otherwise the charts. Should the feed
    /// fail before its first shelf, the app decides what stands in for it.
    ///
    /// The first Home sends last run's visitor ID rather than wait for a fresh
    /// one.
    async fn home(&self, signed_in: bool) -> Result<Page> {
        let saved = self.saved_visitor.lock().ok().and_then(|mut v| v.take());
        if signed_in {
            // The feed's retries cover refusals, so another round with a fresh
            // ID would only hold back the saved feed standing in.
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
        let genres = async { self.genres(q).await.unwrap_or_default() };
        let (charts, new_albums, genres) =
            tokio::join!(explore::charts(q), explore::new_albums(q), genres);
        let charts = charts?;
        // Chart track lists are empty nowadays; the Trending playlist has them.
        let trending = match &charts.trending_playlist {
            Some(id) => playlist::all_tracks(q, id, SHELF_SONGS)
                .await
                .unwrap_or_default(),
            None => charts.trending,
        };
        let mut new_albums = new_albums.unwrap_or_default();
        new_albums.truncate(HOME_SHELF);
        let mut artists = charts.artists;
        artists.truncate(HOME_SHELF);
        let sections = [
            track_section(
                "Trending",
                trending.into_iter().take(SHELF_SONGS).collect(),
                QueueMode::Section,
            ),
            card_section("New releases", new_albums, CardLayout::Carousel),
            card_section("Top artists", artists, CardLayout::Carousel),
            chips(
                "Browse moods & genres",
                genres.into_iter().take(HOME_GENRES),
            ),
        ];
        Ok(sections_page(sections.into_iter().flatten().collect()))
    }

    async fn explore(&self) -> Result<Page> {
        let q = &self.query();
        let (genres, new_albums, new_videos) = tokio::join!(
            self.genres(q),
            explore::new_albums(q),
            explore::new_videos(q)
        );
        let (moods, genres): (Vec<_>, Vec<_>) = genres?.into_iter().partition(|g| g.mood);
        let mut videos = new_videos.unwrap_or_default();
        videos.truncate(HOME_SHELF);
        let sections = [
            chips("Moods & moments", moods.into_iter()),
            chips("Genres", genres.into_iter()),
            card_section(
                "New albums & singles",
                new_albums.unwrap_or_default(),
                CardLayout::Grid,
            ),
            track_section("New music videos", videos, QueueMode::Radio),
        ];
        Ok(sections_page(sections.into_iter().flatten().collect()))
    }

    async fn library(&self) -> Result<Page> {
        let q = &self.query();
        let (playlist_cards, albums, artists) = tokio::join!(
            playlist::library_playlists(q),
            library::saved_albums(q),
            library::saved_artists(q),
        );
        let playlist_cards = playlist_cards?;
        // The rest is the app's to ask for or drop, as only ordering needs it.
        let (albums, rest) = albums.unwrap_or_default();
        let albums_cut_short = rest.is_some();
        // Only a list shown has a section for the rest to join.
        let more = rest.filter(|_| !albums.is_empty()).map(More::Albums);
        let sections = [
            card_section("Playlists", playlist_cards, CardLayout::Grid),
            card_section(ALBUMS, albums, CardLayout::Grid),
            card_section("Artists", artists.unwrap_or_default(), CardLayout::Grid),
        ];
        Ok(Page {
            sections: sections.into_iter().flatten().collect(),
            more,
            albums_cut_short,
            ..Default::default()
        })
    }

    /// Liked music followed by the saved playlists, for the sidebar.
    pub async fn library_playlists(&self) -> Result<Vec<Card>> {
        playlist::library_playlists(&self.query()).await
    }

    /// Fetches the next step of what `page` has still to show, and leaves
    /// `more` set while there is another. Keeps what arrived should a
    /// request fail, and says whether all of it came.
    pub async fn complete(&self, mut page: Page) -> (Page, bool) {
        let q = &self.query();
        let mut whole = true;
        match page.more.take() {
            None => {}
            // The rest of a playlist's tracks, up to `PLAYLIST_LIMIT`, in one go.
            Some(More::Tracks(rest)) => {
                let count = rest.count;
                let own = page.header.as_ref().is_some_and(|h| h.editable);
                let shown = page.header_tracks().len();
                let (extra, all) = playlist::playlist_rest(q, rest, shown, own).await;
                whole = all;
                if let Some(Section::Tracks { tracks, .. }) = page.sections.first_mut() {
                    tracks.extend(extra);
                }
                let meta = playlist_meta(count, page.header_tracks());
                if let Some(header) = &mut page.header {
                    header.meta = meta;
                }
            }
            // A page of one kind of search result at a time: songs as their
            // rows near the end, cards as each arrives.
            Some(More::Search(token)) => {
                let Some(section) = page.sections.first_mut() else {
                    return (page, whole);
                };
                match search::search_more(q, &token, section).await {
                    Ok(next) => page.more = next.map(More::Search),
                    Err(e) => {
                        log::warn!("could not load more search results: {e}");
                        whole = false;
                        // Songs ask again as rows next near the end; cards follow
                        // on at once, so would retry in a loop.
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
            // A page a step, so leaving Library stops it.
            Some(More::Albums(token)) => {
                let (added, next) = library::more_albums(q, &token).await.unwrap_or_else(|e| {
                    log::warn!("could not load more of the saved albums: {e}");
                    (Vec::new(), Some(token.clone()))
                });
                let goes_on = !added.is_empty() && next.as_ref().is_some_and(|n| *n != token);
                if let Some(cards) = saved_albums(&mut page.sections) {
                    cards.extend(added);
                }
                match next {
                    None => page.albums_cut_short = false,
                    Some(next) if goes_on => page.more = Some(More::Albums(next)),
                    // Failed, or a page that adds nothing or points back at
                    // itself, which would ask again for ever.
                    Some(_) => whole = false,
                }
            }
        }
        (page, whole)
    }

    /// Tracks of an album, playlist or artist, for playing a card directly.
    pub async fn card_tracks(&self, kind: CardKind, id: &str) -> Result<Vec<Track>> {
        match kind {
            CardKind::Album => Ok(playlist::album(&self.query(), id)
                .await?
                .header_tracks()
                .to_vec()),
            CardKind::Playlist => self.playlist_tracks(id).await,
            // The top songs only, without the discography the page fetches.
            CardKind::Artist => artist::top_songs(&self.query(), id).await,
            CardKind::Genre | CardKind::Song => Ok(Vec::new()),
        }
    }

    /// A playlist up to `PLAYLIST_LIMIT`, as its owner sees it.
    pub async fn playlist_tracks(&self, id: &str) -> Result<Vec<Track>> {
        playlist::playlist_tracks(&self.query(), id).await
    }

    pub async fn radio(&self, radio_id: &str) -> Result<Vec<Track>> {
        next::radio(&self.query(), radio_id).await
    }

    pub async fn track_radio(&self, video_id: &str) -> Result<Vec<Track>> {
        next::track_radio(&self.query(), video_id).await
    }

    /// The song a music video is the video of, found by its title and
    /// artists. Uploads, such as slowed or sped-up edits, have none.
    pub async fn song_version(&self, video: &Track) -> Result<Option<Track>> {
        let query = format!("{} {}", video.title, video.artist_names());
        let songs = search::songs(&self.query(), &query).await?;
        Ok(songs.into_iter().find(|song| is_song_version(video, song)))
    }

    /// YouTube's lyrics, or another site's better ones that agree with them.
    pub async fn lyrics(&self, track: &Track) -> Result<Option<Lyrics>> {
        // A local file has none online, and its name never leaves the PC.
        if !is_video_id(&track.id) {
            return Ok(None);
        }
        let q = &self.query();
        let details = next::details(q, &track.id);
        // Only other sites, never asked for a music video, need the length.
        if track.duration.is_some() || track.video {
            let own = async { youtube_lyrics(q, details.await?.lyrics_id).await };
            return lyrics::find(track, own).await;
        }
        // Home's rows have none, so it's read from YouTube's details first.
        let details = details.await?;
        let track = Track {
            duration: details.duration,
            ..track.clone()
        };
        lyrics::find(&track, youtube_lyrics(q, details.lyrics_id)).await
    }

    /// Where a song is sung, by YouTube's timed lyrics. Never the hub, whose
    /// pass check a song merely played shouldn't start.
    pub async fn sung(&self, id: &str) -> Result<Option<Vec<Range<f64>>>> {
        let details = next::details(&self.query(), video_id(id)?).await?;
        let Some(lyrics_id) = details.lyrics_id else {
            return Ok(None);
        };
        Ok(lyrics::timed(&lyrics_id)
            .await?
            .as_ref()
            .and_then(Lyrics::sung))
    }

    pub async fn suggestions(&self, query: &str) -> Vec<String> {
        next::suggestions(&self.query(), query).await
    }
}

/// The account's YouTube Music history, newest first, so plays on other
/// devices and the website show here too.
// shortcut: only the first page YouTube sends; follow its continuation
// if that turns out shorter than people scroll.
async fn history(q: &Query) -> Result<Page> {
    let tracks = library::history(q).await?;
    if tracks.is_empty() {
        return Err("Songs you play will show up here.".into());
    }
    Ok(Page {
        header: Some(Header {
            label: "Recently played".to_owned(),
            title: "History".to_owned(),
            // No count: with only the first page, it wouldn't be the
            // whole history's.
            ..Default::default()
        }),
        sections: vec![Section::Tracks {
            title: String::new(),
            tracks,
            mode: QueueMode::Section,
            numbered: false,
        }],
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
