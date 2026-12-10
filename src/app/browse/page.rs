use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::Reverse,
    collections::HashSet,
    rc::Rc,
    time::{Duration, Instant},
};

use icu_normalizer::{
    ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed,
    properties::CanonicalCombiningClassMapBorrowed,
};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use crate::app::{
    App, State,
    browse::items::{
        bare_card, card_item, folder_card_item, local_playlist_card_item, local_playlist_thumb,
        track_item_with, track_row_with, track_select_key,
    },
    library::{
        local_library::local_library_page,
        pins::{PINNED, pinned_cards},
    },
    opaque, s,
};
use crate::{
    Api as ApiGlobal, AppWindow, CardItem, PageJump, PageSelection, RowItem, RowKind, Rows, Theme,
    TrackItem,
    api::{
        self, Card, CardKind, CardLayout, Header, LibraryList, LibrarySort, More, Page, QueueMode,
        ReplayPeriod, Route, Section, Track,
    },
    i18n::{self, tr},
    images,
    settings::{LibraryLayout, NewReleases},
};

/// Synthetic row sections outside `page.sections`.
const FOLDERS: i32 = -2;
const LOCAL_PLAYLISTS: i32 = -3;
const NAV_CHIPS: i32 = -4;

/// Preview caps on Library when using Compact or List layouts.
const PREVIEW_COMPACT: usize = 12;
const PREVIEW_LIST: usize = 8;
/// Cap on Explore's "New music videos" after "Your artists" filtering.
const EXPLORE_VIDEOS: usize = 20;
/// Minimum sorted items in a single-section list before enabling the letter HUD.
const LETTER_SCROLLER_MIN: usize = 60;
/// How long cached Release Radar cards stay fresh for Explore filtering.
const RADAR_FRESH_FOR: Duration = Duration::from_secs(5 * 60);

struct ExploreRadarCache {
    account: u64,
    loaded_at: Instant,
    cards: Vec<Card>,
}

thread_local! {
    /// Non-blocking cache of Release Radar's 60-day cards for Explore's "Your artists" filter.
    static EXPLORE_RADAR: RefCell<Option<ExploreRadarCache>> = const { RefCell::new(None) };
}

pub(super) fn explore_radar_fresh(account: u64) -> bool {
    EXPLORE_RADAR.with_borrow(|slot| {
        slot.as_ref()
            .is_some_and(|c| c.account == account && c.loaded_at.elapsed() < RADAR_FRESH_FOR)
    })
}

pub(super) fn store_explore_radar(account: u64, cards: Vec<Card>) {
    EXPLORE_RADAR.with_borrow_mut(|slot| {
        *slot = Some(ExploreRadarCache {
            account,
            loaded_at: Instant::now(),
            cards,
        });
    });
}

pub(super) fn clear_explore_radar() {
    EXPLORE_RADAR.with_borrow_mut(|slot| *slot = None);
}

fn explore_radar_cards(account: u64) -> Vec<Card> {
    EXPLORE_RADAR.with_borrow(|slot| {
        slot.as_ref()
            .filter(|c| c.account == account)
            .map(|c| c.cards.clone())
            .unwrap_or_default()
    })
}

/// Carries `live`'s saved and subscribed flags onto `page`, fetched from an
/// older copy and so maybe stale.
pub(in crate::app) fn keep_library_state(page: &mut Page, live: Option<&Page>) {
    if let (Some(header), Some(live)) = (page.header.as_mut(), live.and_then(|p| p.header.as_ref()))
    {
        header.saved = live.saved;
        header.subscribed = live.subscribed;
    }
}

/// A page of `tracks` built on this PC, or `None` without any.
pub(in crate::app) fn track_list_page(
    label: &str,
    title: &str,
    tracks: Vec<Track>,
) -> Option<Page> {
    (!tracks.is_empty()).then(|| Page {
        header: Some(Header {
            label: label.to_owned(),
            title: title.to_owned(),
            meta: api::songs(tracks.len() as u64),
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

/// Grids longer than this hold art only near the screen: about what the 32 MB
/// artwork cache holds of card covers at 150% scale.
const LAZY_GRID: usize = 120;

/// A lazy grid's cards from `first` up to `end` are near the screen; those
/// past a quarter as many again either side let go of their art.
fn grid_keeps(first: usize, end: usize) -> std::ops::Range<usize> {
    let margin = end.saturating_sub(first) / 4;
    first.saturating_sub(margin)..end + margin
}

/// A lazy grid's cards `first` up to `end` not near the screen as it last
/// said, `was`, so not yet asked for.
fn newly_near(
    first: usize,
    end: usize,
    was: Option<(usize, usize)>,
) -> impl Iterator<Item = usize> {
    let asked = was.map_or(0..0, |(first, end)| first..end);
    (first..end).filter(move |i| !asked.contains(i))
}

/// Where Library scrolls to as its Pinned rows change by `added` (0 as they
/// go); none once its first row is off screen, as Slint keeps it still then.
fn pins_scroll(first_shown: bool, scroll: f32, added: f32) -> Option<f32> {
    if !first_shown || scroll >= 0.0 {
        // At the very top, rows added show where they go.
        None
    } else if added > 0.0 {
        Some(scroll - added)
    } else {
        // What was below can't sit lower than the top.
        Some(0.0)
    }
}

/// About a page of search results: rows this near a paused list's end ask
/// for its next.
const MORE_AHEAD: usize = 20;

/// Long enough for a frame or two to lay out a page's first rows.
const RESEEK_AFTER: Duration = Duration::from_millis(60);

/// A model's items' artwork URLs, in its order, at an edge.
type ModelArt<T> = (ModelRc<T>, Vec<Option<String>>, u32);

/// Whether the page shown is still the one loaded as `generation`, so art
/// for a page left behind is neither downloaded nor put in its rows, and the
/// window is shown, as hidden it holds none.
fn on_page(generation: u64) -> impl Fn(&Rc<App>) -> bool + Copy {
    move |app| app.state.borrow().page_generation == generation && !app.art_hidden.get()
}

fn card_edge(layout: &CardLayout) -> u32 {
    match layout {
        CardLayout::Top => images::TOP,
        _ => images::CARD,
    }
}

/// Whether a card section is a grid long enough (or scroll-paged) to report viewport lines.
fn is_lazy(cards: &[Card], row_kind: RowKind, scroll_paged: bool) -> bool {
    row_kind == RowKind::Grid && (cards.len() > LAZY_GRID || scroll_paged)
}

/// A card as its section shows it: a lazy grid's without art until near the screen.
fn section_card(card: &Card, layout: &CardLayout, lazy: bool, local_playlist: bool) -> CardItem {
    let mut item = if lazy {
        bare_card(card)
    } else {
        card_item(card, card_edge(layout))
    };
    if local_playlist {
        item.kind = s("local-playlist");
    }
    item
}

fn card_model(
    cards: &[Card],
    layout: &CardLayout,
    lazy: bool,
    local_playlist: bool,
) -> ModelRc<CardItem> {
    let items: Vec<_> = cards
        .iter()
        .map(|c| section_card(c, layout, lazy, local_playlist))
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn card_thumbs(cards: &[Card]) -> Vec<Option<String>> {
    cards.iter().map(|c| c.thumb.clone()).collect()
}

fn track_thumbs(tracks: &[Track]) -> Vec<Option<String>> {
    tracks.iter().map(|t| t.thumb.clone()).collect()
}

fn header_edge(header: Option<&Header>) -> u32 {
    match header {
        Some(h) if h.banner => images::BANNER,
        _ => images::HEADER,
    }
}

/// Lowercased and accent-stripped artist name for case/diacritic-insensitive matching.
pub(super) fn fold_artist_name(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let marks = CanonicalCombiningClassMapBorrowed::new();
    let mut plain: String = DecomposingNormalizerBorrowed::new_nfkd()
        .normalize_iter(text.chars())
        .filter(|&c| marks.get_u8(c) == 0)
        .flat_map(char::to_lowercase)
        .collect();
    if plain.contains(['ß', 'ς']) {
        plain = plain.replace('ß', "ss").replace('ς', "σ");
    }
    if let Cow::Owned(composed) = ComposingNormalizerBorrowed::new_nfc().normalize(&plain) {
        plain = composed;
    }
    plain
}

/// Matches any contiguous run between `", "` and `" & "` separators against `known` folded names,
/// keeping names like `"Tyler, The Creator"` and `"Simon & Garfunkel"` intact.
fn matches_artist_credit(artists: &str, known: &HashSet<String>) -> bool {
    if known.is_empty() {
        return false;
    }
    let folded = fold_artist_name(artists);
    if folded.is_empty() {
        return false;
    }
    if known.contains(&folded) {
        return true;
    }
    let mut starts = vec![0usize];
    let mut ends = Vec::new();
    let mut i = 0;
    while i < folded.len() {
        if folded[i..].starts_with(", ") {
            ends.push(i);
            i += 2;
            if folded[i..].starts_with("& ") {
                i += 2;
            }
            starts.push(i);
        } else if folded[i..].starts_with(" & ") {
            ends.push(i);
            i += 3;
            starts.push(i);
        } else {
            i += folded[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    ends.push(folded.len());
    for &start in &starts {
        for &end in &ends {
            if start < end {
                let slice = folded[start..end].trim();
                if !slice.is_empty() && known.contains(slice) {
                    return true;
                }
            }
        }
    }
    false
}

/// Initial letter shown in the fast scrollbar HUD: uppercase Latin A-Z, non-Latin letter, or `#`.
fn letter_for(text: &str) -> char {
    let Some(first) = text.trim_start().chars().next() else {
        return '#';
    };
    if !first.is_alphabetic() {
        return '#';
    }
    let marks = CanonicalCombiningClassMapBorrowed::new();
    let base = DecomposingNormalizerBorrowed::new_nfkd()
        .normalize_iter(std::iter::once(first))
        .find(|&c| marks.get_u8(c) == 0)
        .unwrap_or(first);
    if base.is_ascii_alphabetic() {
        base.to_ascii_uppercase()
    } else if base.is_alphabetic() {
        base.to_uppercase().next().unwrap_or(base)
    } else {
        '#'
    }
}

/// Sorts dated episodes ascending while keeping undated episodes in their original slots.
fn sort_episodes_oldest_first(tracks: &mut [Track]) {
    let mut dated: Vec<(usize, i64, Track)> = Vec::new();
    for (i, track) in tracks.iter().enumerate() {
        if let Some(published) = track.episode.as_deref().and_then(|e| e.published) {
            dated.push((i, published, track.clone()));
        }
    }
    if dated.len() < 2 {
        return;
    }
    let slots: Vec<usize> = dated.iter().map(|(i, ..)| *i).collect();
    dated.sort_by_key(|&(orig, published, _)| (published, orig));
    for (slot, (_, _, track)) in slots.into_iter().zip(dated) {
        tracks[slot] = track;
    }
}

fn sort_label(sort: LibrarySort) -> &'static str {
    match sort {
        LibrarySort::Added => tr!("Recently added"),
        LibrarySort::Title => tr!("Title"),
        LibrarySort::Artist => tr!("Artist"),
        LibrarySort::Year => tr!("Year"),
    }
}

fn library_list_target(list: LibraryList) -> &'static str {
    match list {
        LibraryList::Playlists => "playlists",
        LibraryList::Albums => "albums",
        LibraryList::Artists => "artists",
        LibraryList::Songs => "songs",
        LibraryList::Podcasts => "podcasts",
    }
}

fn library_list_from_target(target: &str) -> Option<LibraryList> {
    match target {
        "playlists" => Some(LibraryList::Playlists),
        "albums" => Some(LibraryList::Albums),
        "artists" => Some(LibraryList::Artists),
        "songs" => Some(LibraryList::Songs),
        "podcasts" => Some(LibraryList::Podcasts),
        _ => None,
    }
}

fn library_more_route(list: LibraryList) -> &'static str {
    match list {
        LibraryList::Playlists => "library-playlists",
        LibraryList::Albums => "library-albums",
        LibraryList::Artists => "library-artists",
        LibraryList::Songs => "library-songs",
        LibraryList::Podcasts => "library-podcasts",
    }
}

fn list_card_kind(list: LibraryList) -> Option<CardKind> {
    match list {
        LibraryList::Playlists => Some(CardKind::Playlist),
        LibraryList::Albums => Some(CardKind::Album),
        LibraryList::Artists => Some(CardKind::Artist),
        LibraryList::Podcasts => Some(CardKind::Podcast),
        LibraryList::Songs => None,
    }
}

fn route_library_list(route: &Route) -> Option<LibraryList> {
    match route {
        Route::LibraryPlaylists => Some(LibraryList::Playlists),
        Route::LibraryAlbums => Some(LibraryList::Albums),
        Route::LibraryArtists => Some(LibraryList::Artists),
        Route::LibrarySongs => Some(LibraryList::Songs),
        Route::LibraryPodcasts => Some(LibraryList::Podcasts),
        _ => None,
    }
}

fn section_library_list(route: &Route, section: &Section) -> Option<LibraryList> {
    if let Some(list) = route_library_list(route) {
        return match (list, section) {
            (LibraryList::Podcasts, Section::Tracks { .. }) => None,
            _ => Some(list),
        };
    }
    if *route != Route::Library {
        return None;
    }
    match section {
        Section::Cards { title, cards, .. } => match cards.first().map(|c| c.kind) {
            Some(CardKind::Playlist) => Some(LibraryList::Playlists),
            Some(CardKind::Album) => Some(LibraryList::Albums),
            Some(CardKind::Artist) => Some(LibraryList::Artists),
            Some(CardKind::Podcast) => Some(LibraryList::Podcasts),
            _ if title == tr!("Playlists") => Some(LibraryList::Playlists),
            _ if title == tr!("Albums") => Some(LibraryList::Albums),
            _ if title == tr!("Artists") => Some(LibraryList::Artists),
            _ if title == tr!("Podcasts") => Some(LibraryList::Podcasts),
            _ => None,
        },
        Section::Tracks { .. } => None,
    }
}

/// True when `kind`'s list (or the whole page when `kind` is `None`) has no pending continuations.
fn more_complete(more: Option<&More>, kind: Option<CardKind>) -> bool {
    match (more, kind) {
        (None, _) => true,
        (Some(More::Library(rest)), Some(k)) => !rest.iter().any(|(rk, _)| *rk == k),
        _ => false,
    }
}

fn section_complete(page: &Page, kind: Option<CardKind>) -> bool {
    more_complete(page.more.as_ref(), kind)
}

fn sort_cards(cards: &mut [Card], list: LibraryList, sort: LibrarySort) {
    match sort {
        LibrarySort::Added | LibrarySort::Artist => {}
        LibrarySort::Title => {
            let keep_lm = list == LibraryList::Playlists;
            cards.sort_by_cached_key(|c| (keep_lm && c.id != "LM", api::sort_key(&c.title)));
        }
        LibrarySort::Year => {
            cards.sort_by_cached_key(|c| {
                let year = c.year();
                (
                    year.is_none(),
                    Reverse(year.unwrap_or(i32::MIN)),
                    api::sort_key(&c.title),
                )
            });
        }
    }
}

fn sort_tracks(tracks: &mut [Track], sort: LibrarySort) {
    match sort {
        LibrarySort::Added | LibrarySort::Year => {}
        LibrarySort::Title => {
            tracks.sort_by_cached_key(|t| api::sort_key(&t.title));
        }
        LibrarySort::Artist => {
            tracks.sort_by_cached_key(|t| {
                let artist = t.artist_names();
                (
                    artist.is_empty(),
                    api::sort_key(&artist),
                    api::sort_key(&t.title),
                )
            });
        }
    }
}

fn section_display_order(
    route: &Route,
    sections: &[Section],
    albums_first: bool,
    led: bool,
) -> Vec<usize> {
    let mut order: Vec<usize> = (usize::from(led)..sections.len()).collect();
    if matches!(route, Route::Artist(_)) && albums_first {
        let albums_title = tr!("Albums");
        if let Some(pos) = order.iter().position(|&idx| {
            matches!(
                sections.get(idx),
                Some(Section::Cards { title, .. }) if title == albums_title
            )
        }) && pos > 0
        {
            let albums_idx = order.remove(pos);
            order.insert(0, albums_idx);
        }
    }
    order
}

/// Builds signed-in Library's top `NavChips` items and the row index each jump chip targets.
fn build_nav_chips(rows: impl Iterator<Item = (usize, RowItem)>) -> (Vec<CardItem>, Vec<usize>) {
    let mut chips = Vec::new();
    let mut scroll_rows = Vec::new();
    chips.push(CardItem {
        kind: s("playlist"),
        id: s("LM"),
        title: s(tr!("Liked music")),
        icon: s("heart"),
        ..Default::default()
    });
    scroll_rows.push(0);
    for (row_index, row) in rows {
        if row.kind == RowKind::Title && !row.title.is_empty() {
            chips.push(CardItem {
                kind: s("jump"),
                title: row.title,
                ..Default::default()
            });
            scroll_rows.push(row_index);
        }
    }
    for (kind, label, icon) in [
        ("release-radar", tr!("Release Radar"), "sparkle"),
        ("replay", tr!("Replay"), "trending-up"),
        ("uploads", tr!("Uploads"), "cloud-upload"),
    ] {
        chips.push(CardItem {
            kind: s(kind),
            title: s(label),
            icon: s(icon),
            ..Default::default()
        });
        scroll_rows.push(0);
    }
    (chips, scroll_rows)
}

/// Podcast shows under 500 episodes support oldest-first sorting.
fn podcast_can_sort_oldest(page: &Page) -> bool {
    let raw_count = match page.sections.first() {
        Some(Section::Tracks { tracks, .. }) => tracks.len() as u64,
        _ => 0,
    };
    page.header
        .as_ref()
        .and_then(|h| h.count)
        .unwrap_or(0)
        .max(raw_count)
        < 500
}

/// True when a scroll-paged route must still drain all batches up front.
pub(super) fn needs_full_page_with(
    route: &Route,
    page: &Page,
    oldest_first: bool,
    songs_by_artist: bool,
) -> bool {
    match route {
        // Own playlists need every entry's `set_video_id` for edit, dedup and reorder.
        Route::Playlist(_) => page.header.as_ref().is_some_and(|h| h.editable),
        Route::Podcast(_) => oldest_first && podcast_can_sort_oldest(page),
        // Added and Title are server-sorted by YouTube; only Artist requires full local sort.
        Route::LibrarySongs => songs_by_artist,
        _ => false,
    }
}

fn needs_full_page_for(route: &Route, page: &Page, settings: &crate::settings::Settings) -> bool {
    let oldest_first = matches!(
        route,
        Route::Podcast(id) if settings.oldest_first_shows.contains(id)
    );
    let songs_by_artist = *route == Route::LibrarySongs
        && settings.library_sort(LibraryList::Songs) == LibrarySort::Artist;
    needs_full_page_with(route, page, oldest_first, songs_by_artist)
}

/// True when `route` scroll-pages a track list rather than a card grid.
fn scroll_pages_tracks(route: &Route) -> bool {
    match route {
        Route::Playlist(_) | Route::LibrarySongs | Route::Podcast(_) => true,
        Route::Search(_, Some(kind)) => kind.songs(),
        _ => false,
    }
}

fn visible_track_count(page: &Page) -> usize {
    page.sections
        .iter()
        .map(|s| match s {
            Section::Tracks { tracks, .. } => tracks.len(),
            Section::Cards { .. } => 0,
        })
        .sum()
}

/// Whether `follow_more` waits for scroll rather than fetching the next batch at once.
fn should_pause_more(
    route: &Route,
    page: &Page,
    settings: &crate::settings::Settings,
    more: bool,
    auto_fill: bool,
) -> bool {
    let track_shortfall =
        auto_fill && scroll_pages_tracks(route) && visible_track_count(page) < MORE_AHEAD;
    more && route.pages_on_scroll()
        && !needs_full_page_for(route, page, settings)
        && !track_shortfall
}

/// Computes the alphabetical HUD index when a single-section page is loaded whole and long.
fn compute_letter_index(route: &Route, page: &Page, state: &State) -> Vec<char> {
    if matches!(route, Route::Library) || page.more.is_some() || page.sections.len() != 1 {
        return Vec::new();
    }
    let Some(section) = page.sections.first() else {
        return Vec::new();
    };
    let letters: Vec<char> = match (route, section) {
        (
            Route::LibraryPlaylists | Route::LibraryArtists | Route::LibraryPodcasts,
            Section::Cards { cards, .. },
        ) if route_library_list(route)
            .is_some_and(|l| state.settings.library_sort(l) == LibrarySort::Title) =>
        {
            cards.iter().map(|c| letter_for(&c.title)).collect()
        }
        (Route::LibraryAlbums, Section::Cards { cards, .. }) => {
            match state.settings.library_sort(LibraryList::Albums) {
                LibrarySort::Title => cards.iter().map(|c| letter_for(&c.title)).collect(),
                LibrarySort::Artist => cards
                    .iter()
                    .map(|c| letter_for(api::album_artist(&c.subtitle)))
                    .collect(),
                _ => Vec::new(),
            }
        }
        (Route::LibrarySongs, Section::Tracks { tracks, .. }) => {
            match state.settings.library_sort(LibraryList::Songs) {
                LibrarySort::Title => tracks.iter().map(|t| letter_for(&t.title)).collect(),
                LibrarySort::Artist => tracks
                    .iter()
                    .map(|t| letter_for(&t.artist_names()))
                    .collect(),
                _ => Vec::new(),
            }
        }
        (Route::LocalFiles, Section::Tracks { tracks, .. }) => tracks
            .iter()
            .map(|t| letter_for(&t.artist_names()))
            .collect(),
        _ => Vec::new(),
    };
    if letters.len() > LETTER_SCROLLER_MIN {
        letters
    } else {
        Vec::new()
    }
}

struct Transformed {
    page: Page,
    can_sort_oldest: bool,
    podcasts_new_episodes: Option<usize>,
    explore_empty_note: Option<&'static str>,
    podcast_all_listened: bool,
}

/// Applies all display-only filters and sorts without ever touching `state.page_cache`.
fn transform_page(state: &State, mut page: Page) -> Transformed {
    let route = &state.route;
    let hides_podcasts = state.settings.hides_podcasts;
    let hides_explicit = state.settings.explicit_filter.hides_explicit();

    // Recent plays mix in at display time so cached Home stays YouTube's copy.
    if *route == Route::Home && state.signed_in {
        let recent = state.history.heard().filter(|t| {
            !t.is_local() && !(hides_podcasts && t.is_episode()) && !(hides_explicit && t.explicit)
        });
        api::add_recent(&mut page.sections, recent);
    }

    if hides_podcasts && matches!(route, Route::Home | Route::Library | Route::Search(..)) {
        for section in &mut page.sections {
            match section {
                Section::Cards { cards, .. } => cards.retain(|c| !c.is_podcast()),
                Section::Tracks { tracks, .. } => tracks.retain(|t| !t.is_episode()),
            }
        }
        page.sections.retain(|s| !s.is_empty());
    }

    let editable_own = page.header.as_ref().is_some_and(|h| h.editable);
    if hides_explicit && !editable_own && !matches!(route, Route::LocalPlaylist(_)) {
        for section in &mut page.sections {
            match section {
                Section::Tracks { tracks, .. } => tracks.retain(|t| !t.explicit),
                Section::Cards { cards, .. } => {
                    cards.retain(|c| !c.track.as_ref().is_some_and(|t| t.explicit));
                }
            }
        }
        if *route != Route::Explore {
            page.sections.retain(|s| !s.is_empty());
        }
    }

    let mut can_sort_oldest = false;
    let mut podcast_all_listened = false;
    if let Route::Podcast(id) = route {
        can_sort_oldest = podcast_can_sort_oldest(&page);
        let oldest_first = state.settings.oldest_first_shows.contains(id);
        if let Some(Section::Tracks { tracks, .. }) = page.sections.first_mut() {
            if oldest_first && page.more.is_none() && can_sort_oldest {
                sort_episodes_oldest_first(tracks);
            }
            if state.settings.hides_listened {
                let had = !tracks.is_empty();
                tracks.retain(|t| !state.episodes.is_listened(&t.id));
                podcast_all_listened = had && tracks.is_empty() && page.more.is_none();
            }
        }
        page.sections.retain(|s| !s.is_empty());
    }

    let mut podcasts_new_episodes = None;
    if *route == Route::LibraryPodcasts {
        let continue_title = tr!("Continue listening");
        page.sections
            .retain(|s| !matches!(s, Section::Tracks { title, .. } if title == continue_title));
        let mut continue_ids = HashSet::new();
        let continue_tracks: Vec<Track> = state
            .history
            .heard()
            .filter(|t| {
                t.is_episode()
                    && state.episodes.place(&t.id).is_some()
                    && !state.episodes.is_listened(&t.id)
                    && !(hides_explicit && t.explicit)
                    && continue_ids.insert(t.id.clone())
            })
            .take(10)
            .cloned()
            .collect();
        let new_ep_title = tr!("New episodes");
        for section in &mut page.sections {
            match section {
                Section::Tracks { title, tracks, .. } if title == new_ep_title => {
                    tracks.retain(|t| {
                        !continue_ids.contains(&t.id) && !state.episodes.is_listened(&t.id)
                    });
                    tracks.truncate(10);
                }
                Section::Cards { cards, .. } => {
                    cards.retain(|c| !matches!(c.id.as_str(), "RDPN" | "SE"));
                    if page.more.is_none() {
                        sort_cards(
                            cards,
                            LibraryList::Podcasts,
                            state.settings.library_sort(LibraryList::Podcasts),
                        );
                    }
                }
                _ => {}
            }
        }
        page.sections.retain(|s| !s.is_empty());
        if !continue_tracks.is_empty() {
            page.sections.insert(
                0,
                Section::Tracks {
                    title: continue_title.to_owned(),
                    tracks: continue_tracks,
                    mode: QueueMode::Section,
                    numbered: false,
                },
            );
        }
        podcasts_new_episodes = page
            .sections
            .iter()
            .position(|s| matches!(s, Section::Tracks { title, .. } if title == new_ep_title));
    }

    if (*route == Route::Library && state.signed_in)
        || matches!(
            route,
            Route::LibraryPlaylists
                | Route::LibraryAlbums
                | Route::LibraryArtists
                | Route::LibrarySongs
        )
    {
        let filed: HashSet<&str> = state
            .settings
            .folders
            .iter()
            .flat_map(|f| &f.playlists)
            .filter(|c| c.kind == CardKind::Playlist)
            .map(|c| c.id.as_str())
            .collect();
        let mut sort_albums_by_artist = false;
        let more = page.more.as_ref();
        for section in &mut page.sections {
            let Some(list) = section_library_list(route, section) else {
                continue;
            };
            let sort = state.settings.library_sort(list);
            let complete = more_complete(more, list_card_kind(list));
            match section {
                Section::Cards { cards, .. } => {
                    if list == LibraryList::Playlists {
                        cards.retain(|c| {
                            !filed.contains(c.id.as_str())
                                && !(*route == Route::Library && c.id == "LM")
                        });
                    }
                    if complete {
                        if list == LibraryList::Albums && sort == LibrarySort::Artist {
                            sort_albums_by_artist = true;
                        } else {
                            sort_cards(cards, list, sort);
                        }
                    }
                }
                Section::Tracks { tracks, .. } if complete => {
                    sort_tracks(tracks, sort);
                }
                _ => {}
            }
        }
        if sort_albums_by_artist {
            api::sort_by_artist(&mut page.sections);
        }
        // Keep Playlists title row on signed-in Library so its action bar stays reachable.
        let playlists_title = tr!("Playlists");
        page.sections.retain(|s| {
            !s.is_empty()
                || (*route == Route::Library
                    && matches!(s, Section::Cards { title, .. } if title == playlists_title))
        });
    }

    let mut explore_empty_note = None;
    if *route == Route::Explore {
        let filter_artists =
            state.signed_in && state.settings.new_releases == NewReleases::YourArtists;
        let albums_title = tr!("New albums & singles");
        let videos_title = tr!("New music videos");
        if filter_artists {
            explore_empty_note = Some(if super::navigation::explore_artists_loading() {
                tr!("Loading releases from your artists\u{2026}")
            } else {
                tr!("No new releases from your artists yet.")
            });
            let has_lib = state
                .library_artists_rev
                .is_none_or(|(acc, _)| acc == state.account);
            let has_liked = state
                .liked_artists_rev
                .is_none_or(|(acc, _)| acc == state.account);
            let known_name = |name: &str| {
                (has_lib && matches_artist_credit(name, &state.library_artists_names))
                    || (has_liked && matches_artist_credit(name, &state.liked_artist_names))
            };
            let known_id = |id: &str| {
                (has_lib && state.library_artists_ids.contains(id))
                    || (has_liked && state.liked_artist_ids.contains(id))
            };
            let radar_cards = explore_radar_cards(state.account);
            for section in &mut page.sections {
                match section {
                    Section::Cards { title, cards, .. } if title == albums_title => {
                        let mut seen = HashSet::new();
                        let mut merged = Vec::new();
                        for card in &radar_cards {
                            if seen.insert(card.id.clone()) {
                                merged.push(card.clone());
                            }
                        }
                        for card in cards.drain(..) {
                            if known_name(api::album_artist(&card.subtitle))
                                && seen.insert(card.id.clone())
                            {
                                merged.push(card);
                            }
                        }
                        *cards = merged;
                    }
                    Section::Tracks { title, tracks, .. } if title == videos_title => {
                        tracks.retain(|t| {
                            t.artists.iter().any(|a| {
                                a.id.as_deref().is_some_and(known_id) || known_name(&a.name)
                            })
                        });
                        tracks.truncate(EXPLORE_VIDEOS);
                    }
                    _ => {}
                }
            }
        } else {
            for section in &mut page.sections {
                if let Section::Tracks { title, tracks, .. } = section
                    && title == videos_title
                {
                    tracks.truncate(EXPLORE_VIDEOS);
                }
            }
            page.sections.retain(|s| !s.is_empty());
        }
    }

    Transformed {
        page,
        can_sort_oldest,
        podcasts_new_episodes,
        explore_empty_note,
        podcast_all_listened,
    }
}

struct TitleMeta {
    title: String,
    sort_labels: Vec<SharedString>,
    sort_index: i32,
    sort_target: &'static str,
    more_route: String,
    action_bar: bool,
    can_create_playlist: bool,
    empty_note: Option<&'static str>,
    card_limit: Option<usize>,
    use_library_layout: bool,
    local_playlist_cards: bool,
}

fn title_meta_for(
    route: &Route,
    state: &State,
    transformed: &Transformed,
    section_index: usize,
    section: &Section,
) -> TitleMeta {
    let translate = matches!(route, Route::Home | Route::Genre(_));
    let mut meta = TitleMeta {
        title: if translate {
            api::shelf_title(section.title()).to_owned()
        } else {
            section.title().to_owned()
        },
        sort_labels: Vec::new(),
        sort_index: -1,
        sort_target: "",
        more_route: String::new(),
        action_bar: false,
        can_create_playlist: false,
        empty_note: None,
        card_limit: None,
        use_library_layout: false,
        local_playlist_cards: false,
    };

    let fill_library_sort = |meta: &mut TitleMeta, list: LibraryList| {
        let sorts = list.sorts();
        let current = state.settings.library_sort(list);
        meta.sort_labels = sorts.iter().map(|&opt| s(sort_label(opt))).collect();
        meta.sort_index = sorts.iter().position(|&opt| opt == current).unwrap_or(0) as i32;
        meta.sort_target = library_list_target(list);
    };

    match route {
        Route::Explore => {
            let is_release = section.title() == tr!("New albums & singles")
                || section.title() == tr!("New music videos");
            if state.signed_in && is_release {
                meta.sort_labels = vec![tr!("Everyone").into(), tr!("Your artists").into()];
                meta.sort_index = state.settings.new_releases.index();
                meta.sort_target = "explore-releases";
                meta.empty_note = transformed.explore_empty_note;
            }
        }
        Route::Library if state.signed_in => {
            if let Some(list) = section_library_list(route, section) {
                fill_library_sort(&mut meta, list);
                meta.use_library_layout = true;
                meta.card_limit = match state.settings.library_layout {
                    LibraryLayout::Compact => Some(PREVIEW_COMPACT),
                    LibraryLayout::List => Some(PREVIEW_LIST),
                    LibraryLayout::Grid => None,
                };
                let len = section.cards().len();
                let truncated = meta.card_limit.is_some_and(|cap| len > cap);
                let complete = section_complete(&transformed.page, list_card_kind(list));
                if list == LibraryList::Podcasts || truncated || !complete || len > PREVIEW_COMPACT
                {
                    meta.more_route = library_more_route(list).to_owned();
                }
                if list == LibraryList::Playlists {
                    meta.action_bar = true;
                    meta.can_create_playlist = true;
                }
            }
        }
        Route::Library => {
            meta.use_library_layout = true;
            if section.title() == tr!("Playlists on this PC") {
                meta.can_create_playlist = true;
                meta.local_playlist_cards = true;
            } else if section_index == 0 && state.local_library.playlists().is_empty() {
                meta.can_create_playlist = true;
            }
        }
        Route::LibraryPlaylists
        | Route::LibraryAlbums
        | Route::LibraryArtists
        | Route::LibrarySongs => {
            if let Some(list) = route_library_list(route) {
                fill_library_sort(&mut meta, list);
                meta.use_library_layout = *route != Route::LibrarySongs;
                if *route == Route::LibraryPlaylists
                    && !state.settings.folders.is_empty()
                    && meta.title.is_empty()
                {
                    meta.title = tr!("Playlists").to_owned();
                }
            }
        }
        Route::LibraryPodcasts => {
            if transformed.podcasts_new_episodes == Some(section_index) {
                meta.more_route = "playlist:RDPN".to_owned();
            } else if matches!(section, Section::Cards { .. }) {
                fill_library_sort(&mut meta, LibraryList::Podcasts);
                meta.use_library_layout = true;
            }
        }
        Route::Folder(_) => {
            meta.use_library_layout = true;
        }
        _ => {}
    }

    meta
}

#[derive(Default)]
struct Built {
    rows: Vec<RowItem>,
    card_art: Vec<ModelArt<CardItem>>,
    track_art: Vec<ModelArt<TrackItem>>,
    /// Home's titled song sections become shelves that scroll sideways.
    shelves: bool,
    /// Card grids on scroll-paged routes stay lazy so `on_grid_lines` drives `more_near`.
    scroll_paged: bool,
}

impl Built {
    fn new(route: &Route) -> Self {
        Self {
            shelves: *route == Route::Home,
            scroll_paged: route.pages_on_scroll(),
            ..Default::default()
        }
    }

    fn section(&mut self, section_index: usize, section: &Section, meta: TitleMeta, state: &State) {
        let has_title_row = !meta.title.is_empty()
            || !meta.sort_labels.is_empty()
            || !meta.more_route.is_empty()
            || meta.action_bar
            || meta.can_create_playlist;
        if has_title_row {
            let sort_index = if meta.sort_labels.is_empty() {
                -1
            } else {
                meta.sort_index
            };
            self.rows.push(RowItem {
                kind: RowKind::Title,
                title: s(&meta.title),
                sort_labels: ModelRc::new(VecModel::from(meta.sort_labels)),
                sort_index,
                sort_target: s(meta.sort_target),
                more_route: s(&meta.more_route),
                action_bar: meta.action_bar,
                can_create_playlist: meta.can_create_playlist,
                ..Default::default()
            });
        }
        if section.is_empty() {
            if let Some(note) = meta.empty_note {
                self.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(note),
                    section: section_index as i32,
                    ..Default::default()
                });
            }
            return;
        }
        match section {
            // A shelf makes all its rows, in view or not, so its art loads up
            // front as a card row's does.
            Section::Tracks { tracks, .. } if self.shelves && !meta.title.is_empty() => {
                let model = ModelRc::new(VecModel::from(
                    tracks
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            track_item_with(
                                t,
                                i + 1,
                                &state.downloads,
                                &state.episodes,
                                &state.page_selected,
                            )
                        })
                        .collect::<Vec<_>>(),
                ));
                self.track_art
                    .push((model.clone(), track_thumbs(tracks), images::ROW));
                self.rows.push(RowItem {
                    kind: RowKind::Songs,
                    tracks: model,
                    section: section_index as i32,
                    ..Default::default()
                });
            }
            Section::Tracks {
                tracks, numbered, ..
            } => {
                // Album, playlist and Library Songs track lists get column labels.
                if section.title().is_empty() {
                    self.rows.push(RowItem {
                        kind: RowKind::Columns,
                        show_album: !*numbered,
                        ..Default::default()
                    });
                }
                for (i, track) in tracks.iter().enumerate() {
                    self.rows.push(track_row_with(
                        track,
                        i,
                        *numbered,
                        section_index,
                        &state.downloads,
                        &state.episodes,
                        &state.page_selected,
                    ));
                }
            }
            Section::Cards { cards, layout, .. } => {
                let shown = match meta.card_limit {
                    Some(cap) if cards.len() > cap => &cards[..cap],
                    _ => cards.as_slice(),
                };
                let (row_kind, compact_grid) =
                    if meta.use_library_layout && *layout == CardLayout::Grid {
                        match state.settings.library_layout {
                            LibraryLayout::Grid => (RowKind::Grid, false),
                            LibraryLayout::Compact => (RowKind::Grid, true),
                            LibraryLayout::List => (RowKind::CardList, false),
                        }
                    } else {
                        (
                            match layout {
                                CardLayout::Carousel => RowKind::Carousel,
                                CardLayout::Grid => RowKind::Grid,
                                CardLayout::Chips => RowKind::Chips,
                                CardLayout::Tiles => RowKind::Tiles,
                                CardLayout::Top => RowKind::Top,
                            },
                            false,
                        )
                    };
                let lazy = is_lazy(shown, row_kind, self.scroll_paged);
                let model = card_model(shown, layout, lazy, meta.local_playlist_cards);
                if !lazy {
                    self.card_art
                        .push((model.clone(), card_thumbs(shown), card_edge(layout)));
                }
                self.rows.push(RowItem {
                    kind: row_kind,
                    cards: model,
                    lazy_art: lazy,
                    compact_grid,
                    section: section_index as i32,
                    ..Default::default()
                });
            }
        }
    }

    /// Library's Pinned row, kept out of the page so the cache never holds it.
    fn pins(&mut self, state: &State, sections: &[Section]) {
        let mut cards = pinned_cards(&state.settings.pinned, sections);
        if state.settings.hides_podcasts {
            cards.retain(|c| !c.is_podcast());
        }
        if cards.is_empty() {
            return;
        }
        let pinned = Section::Cards {
            title: tr!("Pinned").to_owned(),
            cards,
            layout: CardLayout::Carousel,
        };
        let meta = TitleMeta {
            title: tr!("Pinned").to_owned(),
            sort_labels: Vec::new(),
            sort_index: -1,
            sort_target: "",
            more_route: String::new(),
            action_bar: false,
            can_create_playlist: false,
            empty_note: None,
            card_limit: None,
            use_library_layout: false,
            local_playlist_cards: false,
        };
        let start = self.rows.len();
        self.section(0, &pinned, meta, state);
        for row in &mut self.rows[start..] {
            row.section = PINNED;
        }
    }

    /// Local playlist folders carousel shown below Pinned on Library and Playlists.
    fn folders(&mut self, state: &State) {
        if state.settings.folders.is_empty() {
            return;
        }
        self.rows.push(RowItem {
            kind: RowKind::Title,
            title: s(tr!("Folders")),
            sort_index: -1,
            section: FOLDERS,
            ..Default::default()
        });
        let items: Vec<CardItem> = state
            .settings
            .folders
            .iter()
            .map(folder_card_item)
            .collect();
        self.rows.push(RowItem {
            kind: RowKind::Carousel,
            cards: ModelRc::new(VecModel::from(items)),
            section: FOLDERS,
            ..Default::default()
        });
    }

    /// On-device playlists section appended to signed-in Library when any exist.
    fn local_playlists(&mut self, state: &State) {
        let playlists = state.local_library.playlists();
        if playlists.is_empty() {
            return;
        }
        self.rows.push(RowItem {
            kind: RowKind::Title,
            title: s(tr!("Playlists on this PC")),
            sort_index: -1,
            section: LOCAL_PLAYLISTS,
            ..Default::default()
        });
        let items: Vec<CardItem> = playlists.iter().map(local_playlist_card_item).collect();
        let thumbs: Vec<Option<String>> = playlists.iter().map(local_playlist_thumb).collect();
        let model = ModelRc::new(VecModel::from(items));
        self.card_art.push((model.clone(), thumbs, images::CARD));
        let (kind, compact_grid) = match state.settings.library_layout {
            LibraryLayout::Grid => (RowKind::Grid, false),
            LibraryLayout::Compact => (RowKind::Grid, true),
            LibraryLayout::List => (RowKind::CardList, false),
        };
        self.rows.push(RowItem {
            kind,
            cards: model,
            compact_grid,
            section: LOCAL_PLAYLISTS,
            ..Default::default()
        });
    }
}

/// Content width inside `PageView` matching `PageRow.inner` for row height calculations.
fn page_inner_width(ui: &AppWindow) -> f32 {
    let theme = ui.global::<Theme>();
    let gap = theme.get_gap();
    let sidebar = if ui.get_sidebar_collapsed() {
        theme.get_sidebar_narrow()
    } else {
        theme.get_sidebar_wide()
    };
    let panel = if ui.get_panel_open() {
        theme.get_right_panel() + gap
    } else {
        0.0
    };
    let scale = ui.window().scale_factor().max(1.0);
    let logical = ui.window().size().width as f32 / scale;
    let page_width = logical - 2.0 * gap - sidebar - gap - panel;
    (page_width - 2.0 * theme.get_page_padding()).max(200.0)
}

impl App {
    pub(in crate::app) fn show_page(self: &Rc<Self>, page: Page) {
        let transformed = transform_page(&self.state.borrow(), page);
        self.show_transformed(transformed);
    }

    /// Redraws the open page in place from its raw cached copy (or local source) after a toggle.
    pub(in crate::app) fn reshow_page(self: &Rc<Self>) {
        if self.ui().get_page_loading() {
            return;
        }
        let (route, signed_in, cached, current_whole) = {
            let state = self.state.borrow();
            let cached = state
                .page_cache
                .get(&state.route)
                .map(|(page, _)| page.clone());
            let current_whole = state.page.more.is_none().then(|| state.page.clone());
            (state.route.clone(), state.signed_in, cached, current_whole)
        };
        match route {
            Route::Library if !signed_in => {
                let page = local_library_page(&self.state.borrow().local_library);
                self.prepare_reshow();
                self.show_or_empty(
                    page,
                    tr!("Sign in to see your playlists, albums and artists."),
                );
            }
            Route::Folder(id) => {
                self.prepare_reshow();
                self.show_folder_page(&id);
            }
            Route::LocalPlaylist(id) => {
                self.prepare_reshow();
                self.show_local_playlist(&id);
            }
            _ => {
                if let Some(page) = cached.or(current_whole) {
                    self.prepare_reshow();
                    self.show_page(page);
                }
            }
        }
    }

    /// Shows `transformed` after display-only filtering and sorting.
    fn show_transformed(self: &Rc<Self>, transformed: Transformed) {
        let (generation, route, signed_in) = {
            let state = self.state.borrow();
            (state.page_generation, state.route.clone(), state.signed_in)
        };
        let mut built = Built::new(&route);

        if route == Route::Home {
            let (date, greeting) = greeting();
            built.rows.push(RowItem {
                kind: RowKind::Greeting,
                label: s(&date),
                title: s(greeting),
                ..Default::default()
            });
        }

        let page = &transformed.page;
        let header_edge = header_edge(page.header.as_ref());
        let (section_scroll_rows, letter_index) = {
            let state = self.state.borrow();
            let has_nav_chips = route == Route::Library && signed_in;
            if has_nav_chips {
                built.rows.push(RowItem {
                    kind: RowKind::NavChips,
                    section: NAV_CHIPS,
                    ..Default::default()
                });
                built.pins(&state, &page.sections);
                built.folders(&state);
            }
            let downloads = &state.downloads;
            // A search's header is its top artist's banner, standing for its card.
            let led = matches!(route, Route::Search(..)) && page.header.is_some();
            if let Some(header) = &page.header {
                let tracks = page.header_tracks();
                let has_tracks = !tracks.is_empty();
                let local_save = (!state.signed_in)
                    .then(|| match &route {
                        Route::Album(id) if !api::is_upload_page(id) => {
                            Some((CardKind::Album, id.as_str()))
                        }
                        Route::Playlist(id) if !api::is_upload_page(id) => {
                            Some((CardKind::Playlist, id.as_str()))
                        }
                        _ => None,
                    })
                    .flatten();
                let can_save = local_save.is_some()
                    || (header.saved.is_some() && header.save_id.is_some() && !header.editable);
                let saved = match local_save {
                    Some((kind, id)) => state.local_library.is_saved(kind, id),
                    None => header.saved == Some(true),
                };
                let oldest_first = matches!(
                    &route,
                    Route::Podcast(id) if state.settings.oldest_first_shows.contains(id)
                );
                let is_podcast_show = matches!(route, Route::Podcast(_));
                built.rows.push(RowItem {
                    kind: RowKind::Header,
                    label: s(&header.label),
                    title: s(&header.title),
                    subtitle: s(&header.subtitle),
                    meta: s(&header.meta),
                    description: s(header.description.as_deref().unwrap_or("")),
                    art: images::cached_or_empty(header.thumb.as_deref(), header_edge),
                    round: header.round,
                    banner: header.banner,
                    icon: s(match route {
                        Route::History => "history",
                        Route::Downloads => "downloads",
                        Route::Replay(_) => "replay",
                        _ => "",
                    }),
                    // The artist's songs load on Play or Shuffle.
                    can_play: has_tracks || led,
                    can_shuffle: has_tracks || led || header.shuffle_playlist.is_some(),
                    can_radio: header.radio_id.is_some(),
                    can_story: has_tracks && matches!(route, Route::Replay(ReplayPeriod::Year(_))),
                    can_clear: matches!(route, Route::Replay(_)),
                    // Never a whole show at a click; its episodes download one by one.
                    can_download: has_tracks
                        && matches!(route, Route::Album(_) | Route::Playlist(_)),
                    can_share: header.link(&route).is_some(),
                    opens_artist: led,
                    downloaded: has_tracks && tracks.iter().all(|t| downloads.contains(&t.id)),
                    can_save,
                    saved,
                    can_subscribe: header.subscribed.is_some() && header.channel_id.is_some(),
                    subscribed: header.subscribed == Some(true),
                    can_dedup: state.signed_in
                        && matches!(route, Route::Playlist(_))
                        && header.editable
                        && page.more.is_none(),
                    can_upload: matches!(route, Route::Uploads(_)),
                    can_create_playlist: route == Route::LibraryPlaylists,
                    can_save_to_youtube: matches!(route, Route::LocalPlaylist(_))
                        && state.signed_in,
                    can_manage_local: matches!(route, Route::LocalPlaylist(_)),
                    can_manage_folder: matches!(route, Route::Folder(_)),
                    is_podcast_show,
                    oldest_first,
                    hides_listened: is_podcast_show && state.settings.hides_listened,
                    can_sort_oldest: is_podcast_show && transformed.can_sort_oldest,
                    ..Default::default()
                });
            }

            if route == Route::LibraryPlaylists {
                built.folders(&state);
            }

            let order =
                section_display_order(&route, &page.sections, state.settings.albums_by_artist, led);
            for &section_index in &order {
                let section = &page.sections[section_index];
                let meta = title_meta_for(&route, &state, &transformed, section_index, section);
                built.section(section_index, section, meta, &state);
            }

            if matches!(route, Route::Folder(_)) && page.sections.is_empty() {
                built.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(tr!("No playlists in this folder yet.")),
                    ..Default::default()
                });
            } else if matches!(route, Route::Uploads(_)) && page.sections.is_empty() {
                built.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(tr!("Music you upload to YouTube Music shows up here.")),
                    ..Default::default()
                });
            } else if transformed.podcast_all_listened {
                built.rows.push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: s(tr!("All episodes listened.")),
                    ..Default::default()
                });
            }

            if has_nav_chips {
                built.local_playlists(&state);
            }

            let scroll_rows = if has_nav_chips {
                let (chips, scroll_rows) =
                    build_nav_chips(built.rows.iter().cloned().enumerate().skip(1));
                built.rows[0].cards = ModelRc::new(VecModel::from(chips));
                scroll_rows
            } else {
                Vec::new()
            };
            let letters = compute_letter_index(&route, page, &state);
            (scroll_rows, letters)
        };

        let page = transformed.page;
        let ui = self.ui();
        let header_thumb = page.header.as_ref().and_then(|h| h.thumb.clone());
        ui.set_page_title(s(page.header.as_ref().map_or("", |h| h.title.as_str())));
        ui.set_page_can_play(!page.header_tracks().is_empty());
        let tint = header_thumb
            .as_deref()
            .and_then(|url| images::accent(url, header_edge))
            .unwrap_or_else(|| route_tint(&route));
        ui.set_accent(tint);
        ui.global::<ApiGlobal>()
            .set_letter_scroller(!letter_index.is_empty());

        let more = page.more.is_some();
        let restore = {
            let mut state = self.state.borrow_mut();
            state.page = page;
            state.section_scroll_rows = section_scroll_rows;
            state.letter_index = letter_index;
            state.restore_scroll.take()
        };
        self.offer_edits();
        let Built {
            rows,
            card_art,
            track_art,
            ..
        } = built;
        // Shown again in place, as a refresh does, the rows keep their model.
        // Any other page gets a new one, as Slint's ListView keeps where the old
        // rows were scrolled through a reset and can open it part-way down.
        let in_place = restore.is_some() && self.rows_route.borrow().as_ref() == Some(&route);
        self.row_art.reset();
        // Rows are made afresh either way, so lazy grids say their lines again.
        self.grid_lines.borrow_mut().clear();
        if in_place {
            self.rows().set_vec(rows);
        } else {
            let model = Rc::new(VecModel::from(rows));
            *self.rows.borrow_mut() = Rc::clone(&model);
            ui.set_rows(ModelRc::from(model));
        }
        ui.set_page_scroll(restore.unwrap_or(0.0));
        *self.rows_route.borrow_mut() = Some(route.clone());
        self.mark_pins();
        if !self.state.borrow().page_selected.is_empty() {
            self.refresh_page_selection_ui();
        }
        // A new model's first layout measures only its first row, the header,
        // and seeks by it; once real rows are measured, the same seek lands.
        if let Some(scroll) = restore.filter(|&s| !in_place && s != 0.0) {
            let weak = Rc::downgrade(self);
            slint::Timer::single_shot(RESEEK_AFTER, move || {
                if let Some(app) = weak.upgrade()
                    && app.state.borrow().page_generation == generation
                {
                    app.ui().set_page_scroll(scroll);
                }
            });
        }

        self.load_header_art(header_thumb, header_edge, generation);
        self.load_art(card_art, track_art, generation);
        self.follow_more(route, generation, more, true);
    }

    /// Saves a Library section sort or Explore's "Your artists" toggle, skipping refetch when possible.
    pub(in crate::app) fn set_section_sort(self: &Rc<Self>, target: &str, index: usize) {
        if target == "explore-releases" {
            let choice = NewReleases::from_index(index as i32);
            if self.state.borrow().settings.new_releases == choice {
                return;
            }
            self.update_settings(|s| s.new_releases = choice);
            if choice == NewReleases::YourArtists {
                let generation = self.state.borrow().page_generation;
                self.ensure_explore_artists(generation);
            }
            self.reshow_page();
            return;
        }
        let Some(list) = library_list_from_target(target) else {
            return;
        };
        let Some(&new_sort) = list.sorts().get(index) else {
            return;
        };
        let (old_sort, route, whole) = {
            let state = self.state.borrow();
            let old = state.settings.library_sort(list);
            if old == new_sort {
                return;
            }
            let whole = state
                .page_cache
                .get(&state.route)
                .is_some_and(|(p, _)| section_complete(p, list_card_kind(list)));
            (old, state.route.clone(), whole)
        };
        self.update_settings(|s| {
            s.library_sorts.insert(list, new_sort);
        });
        // Switching to Title on a list already loaded whole sorts identically on this PC.
        let server_changed = list.sorted_by_youtube(old_sort) != list.sorted_by_youtube(new_sort);
        let needs_refetch = server_changed && (new_sort != LibrarySort::Title || !whole);
        if server_changed {
            let other = if route == Route::Library {
                list.route()
            } else {
                Route::Library
            };
            let drop_other = new_sort != LibrarySort::Title
                || self
                    .state
                    .borrow()
                    .page_cache
                    .get(&other)
                    .is_some_and(|(p, _)| !section_complete(p, list_card_kind(list)));
            if drop_other {
                self.forget_page(&other);
            }
        }
        if needs_refetch {
            self.forget_page(&route);
            self.navigate(route, false);
            return;
        }
        self.reshow_page();
        self.drain_if_needed();
    }

    /// Toggles oldest-first ordering for the open podcast show.
    pub(in crate::app) fn toggle_podcast_order(self: &Rc<Self>) {
        let id = match &self.state.borrow().route {
            Route::Podcast(id) => id.clone(),
            _ => return,
        };
        self.update_settings(|s| {
            if !s.oldest_first_shows.remove(&id) {
                s.oldest_first_shows.insert(id);
            }
        });
        self.reshow_page();
        self.drain_if_needed();
    }

    /// Toggles hiding listened episodes on podcast show pages.
    pub(in crate::app) fn toggle_hide_listened(self: &Rc<Self>) {
        self.update_settings(|s| s.hides_listened = !s.hides_listened);
        self.reshow_page();
    }

    /// Smoothly scrolls `PageView` to the Library section targeted by nav chip `chip_index`.
    pub(in crate::app) fn jump_to_section(&self, chip_index: usize) {
        let target_row = {
            let state = self.state.borrow();
            let Some(&row) = state.section_scroll_rows.get(chip_index) else {
                return;
            };
            row
        };
        let ui = self.ui();
        let inner = page_inner_width(&ui);
        let rows_global = ui.global::<Rows>();
        let rows = self.rows();
        let mut y = 0.0f32;
        for i in 0..target_row.min(rows.row_count()) {
            if let Some(row) = rows.row_data(i) {
                y += rows_global.invoke_height(row, inner);
            }
        }
        let jump = ui.global::<PageJump>();
        jump.set_target_y(-y);
        jump.set_seq(jump.get_seq().wrapping_add(1));
    }

    /// Maps scrollbar drag `fraction` (0..=1) to the active letter HUD character.
    pub(in crate::app) fn scroll_letter_at(&self, fraction: f32) -> SharedString {
        let state = self.state.borrow();
        let len = state.letter_index.len();
        if len == 0 {
            return SharedString::new();
        }
        let clamped = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let idx = ((clamped * (len - 1) as f32).round() as usize).min(len - 1);
        let mut buf = [0u8; 4];
        SharedString::from(state.letter_index[idx].encode_utf8(&mut buf) as &str)
    }

    /// Clears page multi-select state and hides the selection action bar.
    pub(in crate::app) fn clear_page_selection(&self) {
        let had = {
            let mut state = self.state.borrow_mut();
            let had = !state.page_selected.is_empty();
            state.page_selected.clear();
            state.page_select_anchor = None;
            had
        };
        if had {
            self.refresh_page_selection_ui();
        } else {
            let ui = self.ui();
            let sel = ui.global::<PageSelection>();
            sel.set_active(false);
            sel.set_count(0);
            sel.set_can_remove(false);
            sel.set_can_download(false);
            sel.set_can_save(false);
            sel.set_all_downloaded(false);
        }
    }

    /// Syncs `TrackItem.selected` across visible rows and updates the `PageSelection` action bar.
    pub(in crate::app) fn refresh_page_selection_ui(&self) {
        let rows = self.rows();
        let (
            row_updates,
            shelf_updates,
            active,
            count,
            can_remove,
            can_download,
            can_save,
            all_downloaded,
        ) = {
            let state = self.state.borrow();
            let mut row_updates = Vec::new();
            let mut shelf_updates = Vec::new();

            for i in 0..rows.row_count() {
                let Some(mut row) = rows.row_data(i) else {
                    continue;
                };
                if row.section < 0 {
                    continue;
                }
                match row.kind {
                    RowKind::Track => {
                        let selected = match state.page.sections.get(row.section as usize) {
                            Some(Section::Tracks { tracks, .. }) => tracks
                                .get(row.index as usize)
                                .is_some_and(|t| state.page_selected.contains(track_select_key(t))),
                            _ => false,
                        };
                        if row.track.selected != selected {
                            row.track.selected = selected;
                            row_updates.push((i, row));
                        }
                    }
                    RowKind::Songs => {
                        if let Some(Section::Tracks { tracks, .. }) =
                            state.page.sections.get(row.section as usize)
                        {
                            for j in 0..row.tracks.row_count() {
                                let Some(mut item) = row.tracks.row_data(j) else {
                                    continue;
                                };
                                let selected = tracks.get(j).is_some_and(|t| {
                                    state.page_selected.contains(track_select_key(t))
                                });
                                if item.selected != selected {
                                    item.selected = selected;
                                    shelf_updates.push((row.tracks.clone(), j, item));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            let mut count = 0usize;
            let mut downloadable = 0usize;
            let mut downloaded = 0usize;
            let mut can_save = false;
            let mut in_section_zero = false;
            if !state.page_selected.is_empty() {
                let mut seen: HashSet<&str> = HashSet::with_capacity(state.page_selected.len());
                for (sec_idx, section) in state.page.sections.iter().enumerate() {
                    if let Section::Tracks { tracks, .. } = section {
                        for track in tracks {
                            let key = track_select_key(track);
                            if state.page_selected.contains(key) && seen.insert(key) {
                                count += 1;
                                if sec_idx == 0 {
                                    in_section_zero = true;
                                }
                                if api::is_video_id(&track.id) {
                                    downloadable += 1;
                                    if state.downloads.contains(&track.id) {
                                        downloaded += 1;
                                    }
                                }
                                let saveable = if state.signed_in {
                                    api::is_video_id(&track.id)
                                } else {
                                    !track.id.is_empty() && !track.is_episode()
                                };
                                can_save |= saveable;
                            }
                        }
                    }
                }
            }
            let own_playlist = state.signed_in
                && state.page.more.is_none()
                && state.page.header.as_ref().is_some_and(|h| h.editable);
            let local_playlist = matches!(state.route, Route::LocalPlaylist(_));
            let active = count > 0;
            let can_remove = active && in_section_zero && (own_playlist || local_playlist);
            let can_download = downloadable > 0;
            let all_downloaded = can_download && downloaded == downloadable;
            (
                row_updates,
                shelf_updates,
                active,
                count as i32,
                can_remove,
                can_download,
                can_save,
                all_downloaded,
            )
        };

        for (i, row) in row_updates {
            rows.set_row_data(i, row);
        }
        for (model, j, item) in shelf_updates {
            model.set_row_data(j, item);
        }
        let ui = self.ui();
        let sel = ui.global::<PageSelection>();
        sel.set_active(active);
        sel.set_count(count);
        sel.set_can_remove(can_remove);
        sel.set_can_download(can_download);
        sel.set_can_save(can_save);
        sel.set_all_downloaded(all_downloaded);
    }

    fn load_header_art(self: &Rc<Self>, thumb: Option<String>, edge: u32, generation: u64) {
        // Only called with an image, so with a URL.
        let url = thumb.clone().unwrap_or_default();
        self.load_image_while(thumb, edge, on_page(generation), move |app, image| {
            // Shown again while the next page loads, the old one's header is
            // reloaded under the new page's generation.
            let shown = app
                .state
                .borrow()
                .page
                .header
                .as_ref()
                .and_then(|h| h.thumb.clone());
            if !on_page(generation)(app) || shown.as_deref() != Some(url.as_str()) {
                return;
            }
            if let Some(color) = images::accent(&url, edge) {
                app.ui().set_accent(color);
            }
            if let Some(index) = app.find_row(RowKind::Header) {
                let mut row = app.rows().row_data(index).unwrap_or_default();
                row.art = image;
                row.backdrop = images::backdrop(&url, edge).unwrap_or_default();
                app.rows().set_row_data(index, row);
            }
        });
    }

    /// Loads the shown page's header, card and shelf art again, as the page first
    /// did, once the window that let go of it is shown.
    pub(in crate::app) fn load_page_art(self: &Rc<Self>) {
        let (generation, thumb, edge) = {
            let state = self.state.borrow();
            let header = state.page.header.as_ref();
            let thumb = header.and_then(|h| h.thumb.clone());
            (state.page_generation, thumb, header_edge(header))
        };
        let (mut card_art, mut track_art) = (Vec::new(), Vec::new());
        {
            let state = self.state.borrow();
            for row in self.rows().iter() {
                if row.section == LOCAL_PLAYLISTS && row.cards.row_count() > 0 && !row.lazy_art {
                    let thumbs: Vec<Option<String>> = state
                        .local_library
                        .playlists()
                        .iter()
                        .take(row.cards.row_count())
                        .map(local_playlist_thumb)
                        .collect();
                    card_art.push((row.cards, thumbs, images::CARD));
                    continue;
                }
                if row.section < 0 {
                    continue;
                }
                match state.page.sections.get(row.section as usize) {
                    Some(Section::Cards { cards, layout, .. })
                        if row.cards.row_count() > 0 && !row.lazy_art =>
                    {
                        let n = row.cards.row_count().min(cards.len());
                        card_art.push((row.cards, card_thumbs(&cards[..n]), card_edge(layout)));
                    }
                    Some(Section::Tracks { tracks, .. }) if row.kind == RowKind::Songs => {
                        track_art.push((row.tracks, track_thumbs(tracks), images::ROW));
                    }
                    _ => {}
                }
            }
        }
        self.load_header_art(thumb, edge, generation);
        self.load_art(card_art, track_art, generation);
        self.load_grids();
        self.show_pins();
    }

    /// Shows Library's Pinned row as the pins now are, in place, so the rest
    /// of the page keeps its rows and where it is scrolled.
    pub(in crate::app) fn show_pins(self: &Rc<Self>) {
        if self.rows_route.borrow().as_ref() != Some(&Route::Library)
            || !self.state.borrow().signed_in
        {
            return;
        }
        let mut built = Built::new(&Route::Library);
        let generation = {
            let state = self.state.borrow();
            built.pins(&state, &state.page.sections);
            state.page_generation
        };
        let rows = self.rows();
        let start = usize::from(
            rows.row_data(0)
                .is_some_and(|r| r.kind == RowKind::NavChips),
        );
        let old = (start..rows.row_count())
            .take_while(|&i| rows.row_data(i).is_some_and(|r| r.section == PINNED))
            .count();
        let new = built.rows.len();
        if old == new && new > 0 {
            // The same title and a carousel, so nothing moves.
            if let Some(carousel) = built.rows.pop() {
                rows.set_row_data(start + new - 1, carousel);
            }
        } else if old != new {
            // Slint keeps rows on screen still through rows changed above them,
            // so only while the page's first row shows does the page scroll.
            let ui = self.ui();
            let scroll = ui.get_page_scroll();
            let height = |row: RowItem| ui.global::<Rows>().invoke_height(row, 0.0);
            let first_shown = rows.row_data(0).is_some_and(|r| -scroll < height(r));
            let added: f32 = built.rows.iter().cloned().map(height).sum();
            for _ in 0..old {
                rows.remove(start);
            }
            for (i, row) in built.rows.into_iter().enumerate() {
                rows.insert(start + i, row);
            }
            if start == 1
                && let Some(mut nav_row) = rows.row_data(0)
            {
                let (chips, scroll_rows) = build_nav_chips(
                    (1..rows.row_count()).filter_map(|i| Some((i, rows.row_data(i)?))),
                );
                nav_row.cards = ModelRc::new(VecModel::from(chips));
                rows.set_row_data(0, nav_row);
                self.state.borrow_mut().section_scroll_rows = scroll_rows;
            }
            if let Some(scroll) = pins_scroll(first_shown, scroll, added) {
                ui.set_page_scroll(scroll);
            }
            // Lazy grids say where they are by their row, which moved.
            let moved = (self.grid_lines.take().into_iter())
                .map(|(row, lines)| {
                    let row = if row >= start {
                        (row + new).saturating_sub(old)
                    } else {
                        row
                    };
                    (row, lines)
                })
                .collect();
            *self.grid_lines.borrow_mut() = moved;
            self.load_grids();
        }
        self.load_art(built.card_art, Vec::new(), generation);
    }

    pub(in crate::app) fn find_row(&self, kind: RowKind) -> Option<usize> {
        (0..self.rows().row_count())
            .find(|&i| self.rows().row_data(i).is_some_and(|r| r.kind == kind))
    }

    /// Loads card rows' and song shelves' artwork into their models.
    fn load_art(
        self: &Rc<Self>,
        cards: Vec<ModelArt<CardItem>>,
        tracks: Vec<ModelArt<TrackItem>>,
        generation: u64,
    ) {
        self.load_model_art(cards, generation, |card, image| card.art = image);
        self.load_model_art(tracks, generation, |track, image| track.art = image);
    }

    fn load_model_art<T: Clone + 'static>(
        self: &Rc<Self>,
        art: Vec<ModelArt<T>>,
        generation: u64,
        set: fn(&mut T, Image),
    ) {
        for (model, urls, edge) in art {
            for (i, url) in urls.into_iter().enumerate() {
                let model = model.clone();
                self.load_image_while(url, edge, on_page(generation), move |app, image| {
                    if on_page(generation)(app)
                        && let Some(mut item) = model.row_data(i)
                    {
                        set(&mut item, image);
                        model.set_row_data(i, item);
                    }
                });
            }
        }
    }

    /// Loads the artwork of track row `row`, asked for by the row once on
    /// screen, and the page's next step should the row near its end.
    pub(in crate::app) fn load_row_art(self: &Rc<Self>, row: usize) {
        self.more_near(row);
        let Some(item) = self
            .rows()
            .row_data(row)
            .filter(|r| r.kind == RowKind::Track && r.track.art.size().width == 0)
        else {
            return;
        };
        let (url, on_page) = {
            let state = self.state.borrow();
            let url = match state.page.sections.get(item.section as usize) {
                Some(Section::Tracks { tracks, .. }) => tracks
                    .get(item.index as usize)
                    .and_then(|t| t.thumb.clone()),
                _ => None,
            };
            (url, on_page(state.page_generation))
        };
        let id = item.track.id;
        self.load_row_image(
            url,
            row,
            |app| &app.row_art,
            move |app| {
                on_page(app)
                    && app
                        .rows()
                        .row_data(row)
                        .is_some_and(|r| r.track.id == id && r.track.art.size().width == 0)
            },
            move |app, image| {
                if let Some(mut item) = app.rows().row_data(row) {
                    item.track.art = image;
                    app.rows().set_row_data(row, item);
                }
            },
            |app, row| {
                if let Some(mut item) = app
                    .rows()
                    .row_data(row)
                    .filter(|r| r.kind == RowKind::Track && r.track.art.size().width > 0)
                {
                    item.track.art = Image::default();
                    app.rows().set_row_data(row, item);
                }
            },
        );
    }

    /// Lazy grid `row` has cards `first` up to `end` near the screen.
    pub(in crate::app) fn on_grid_lines(self: &Rc<Self>, row: i32, first: i32, end: i32) {
        let [row, first, end] = [row, first, end].map(|n| usize::try_from(n).unwrap_or(0));
        let was = self.grid_lines.borrow_mut().insert(row, (first, end));
        // `first` and `end` often say the same change twice.
        if was == Some((first, end)) {
            return;
        }
        // Said during Slint's layout pass, so the model is changed once it ends.
        let generation = self.state.borrow().page_generation;
        let app = Rc::clone(self);
        slint::Timer::single_shot(Duration::ZERO, move || {
            if app.state.borrow().page_generation != generation {
                return;
            }
            app.load_grid(row, was);
            app.more_near_grid(row, end);
        });
    }

    fn load_grids(self: &Rc<Self>) {
        let rows: Vec<usize> = self.grid_lines.borrow().keys().copied().collect();
        for row in rows {
            self.load_grid(row, None);
        }
    }

    /// Loads art for lazy grid `row`'s cards newly near the screen (since `was`)
    /// and lets go of those now far off; none while the window is hidden.
    fn load_grid(self: &Rc<Self>, row: usize, was: Option<(usize, usize)>) {
        if self.art_hidden.get() {
            return;
        }
        let Some((first, end)) = self.grid_lines.borrow().get(&row).copied() else {
            return;
        };
        let Some(item) = self.rows().row_data(row).filter(|r| r.lazy_art) else {
            return;
        };
        let (cards, keeps) = (item.cards, grid_keeps(first, end));
        // A lazy grid starts bare and art lands only within where it last said
        // it was, so only those cards can need letting go of.
        let held = was.map_or(0..0, |(first, end)| grid_keeps(first, end));
        for i in held.start..held.end.min(cards.row_count()) {
            if !keeps.contains(&i)
                && let Some(mut card) = cards.row_data(i).filter(|c| c.art.size().width > 0)
            {
                card.art = Image::default();
                cards.set_row_data(i, card);
            }
        }
        let (generation, wanted) = {
            let state = self.state.borrow();
            let Some(Section::Cards { cards: page, .. }) =
                state.page.sections.get(item.section as usize)
            else {
                return;
            };
            // A card whose art failed stays blank until it nears the screen anew.
            let wanted: Vec<_> = newly_near(first, end.min(cards.row_count()), was)
                .filter_map(|i| {
                    let card = cards.row_data(i).filter(|c| c.art.size().width == 0)?;
                    Some((i, card.id, page.get(i).and_then(|c| c.thumb.clone())))
                })
                .collect();
            (state.page_generation, wanted)
        };
        for (i, id, url) in wanted {
            // Skipped once scrolled far past before its turn comes.
            let still = move |app: &Rc<Self>| {
                on_page(generation)(app)
                    && app
                        .grid_lines
                        .borrow()
                        .get(&row)
                        .is_some_and(|&(first, end)| grid_keeps(first, end).contains(&i))
            };
            let cards = cards.clone();
            self.load_image_while(url, images::CARD, still, move |app, image| {
                // Only on that card, should a reorder have moved another in, and
                // while its grid is still that row, as Pinned's rows move them.
                if still(app)
                    && app.rows().row_data(row).is_some_and(|r| r.cards == cards)
                    && let Some(mut card) = cards
                        .row_data(i)
                        .filter(|c| c.id == id && c.art.size().width == 0)
                {
                    card.art = image;
                    cards.set_row_data(i, card);
                }
            });
        }
    }

    /// Unpauses and drains remaining batches when a sort toggle requires the full list.
    fn drain_if_needed(self: &Rc<Self>) {
        let next = {
            let mut state = self.state.borrow_mut();
            if state.page.more.is_some()
                && state.more_paused == Some(state.page_generation)
                && needs_full_page_for(&state.route, &state.page, &state.settings)
            {
                state.more_paused = None;
                Some((state.route.clone(), state.page_generation))
            } else {
                None
            }
        };
        if let Some((route, generation)) = next {
            self.ui().global::<ApiGlobal>().set_more_paused(false);
            self.complete_page(route, generation);
        }
    }

    /// Fetches the page's next step if it has one, or waits for its rows to
    /// near the end should it page on scroll.
    fn follow_more(self: &Rc<Self>, route: Route, generation: u64, more: bool, auto_fill: bool) {
        let paused = {
            let state = self.state.borrow();
            should_pause_more(&route, &state.page, &state.settings, more, auto_fill)
        };
        // Kept through each step, so a failed one waits for the next ask.
        self.ui().global::<ApiGlobal>().set_more_paused(paused);
        self.state.borrow_mut().more_paused = paused.then_some(generation);
        if more && !paused {
            self.complete_page(route, generation);
        }
    }

    /// Fetches the paused page's next step once row `row`, on screen, is
    /// within `MORE_AHEAD` of its end; hidden, the row is held and asks again.
    fn more_near(self: &Rc<Self>, row: usize) {
        if self.art_hidden.get() {
            return;
        }
        let (route, generation) = {
            let mut state = self.state.borrow_mut();
            if state.more_paused != Some(state.page_generation)
                || row + MORE_AHEAD < self.rows().row_count()
            {
                return;
            }
            state.more_paused = None;
            (state.route.clone(), state.page_generation)
        };
        self.complete_page(route, generation);
    }

    /// Fetches the paused card grid's next step once `end` reaches the loaded card count.
    fn more_near_grid(self: &Rc<Self>, row: usize, end: usize) {
        if self.art_hidden.get() {
            return;
        }
        let Some(count) = self.rows().row_data(row).map(|r| r.cards.row_count()) else {
            return;
        };
        if count == 0 || end < count {
            return;
        }
        let (route, generation) = {
            let mut state = self.state.borrow_mut();
            if state.more_paused != Some(state.page_generation) {
                return;
            }
            state.more_paused = None;
            (state.route.clone(), state.page_generation)
        };
        self.complete_page(route, generation);
    }

    /// Fetches one step of `Page.more`; the next follows once it is on screen.
    fn complete_page(self: &Rc<Self>, route: Route, generation: u64) {
        let (page, account, edits, taken_version) = {
            let state = self.state.borrow();
            let edits = state.page_edits.get(&route).copied();
            let cached = state.page_cache.get(&route);
            // Step from the raw cached copy so display filters/sorts never leak into continuations.
            let page = match cached {
                Some((page, _)) => page,
                None => &state.page,
            }
            .clone();
            (page, state.account, edits, cached.map(|(_, s)| s.version))
        };
        let shown = page.sections.len();
        let api = self.api.clone();
        self.spawn(
            // A `Result`, so a step that panics still reaches `done`.
            async move { Ok(api.complete(page).await) },
            move |app, result: api::Result<(Page, bool)>| {
                let Ok((mut page, whole)) = result else {
                    // Paused for the step, the list asks again as it next nears its end.
                    let mut state = app.state.borrow_mut();
                    if route.pages_on_scroll() && state.page_generation == generation {
                        state.more_paused = Some(generation);
                    }
                    return;
                };
                // Signed in or out meanwhile: the page belongs to the last account.
                if app.state.borrow().account != account {
                    return;
                }
                let current = app.state.borrow().page_generation == generation;
                {
                    let state = app.state.borrow();
                    let live = if current {
                        Some(&state.page)
                    } else {
                        state.page_cache.get(&route).map(|(cached, _)| cached)
                    };
                    keep_library_state(&mut page, live);
                }
                if route == Route::Home {
                    if current {
                        app.complete_home(&page, shown, whole);
                    }
                } else if !whole && page.more.is_none() {
                    // Cut short, it would play and show as whole; the next visit asks again.
                    app.forget_page(&route);
                } else {
                    // Edited or cached afresh since we asked? Then the cache is newer.
                    let mut state = app.state.borrow_mut();
                    let edited = state.page_edits.get(&route).copied() != edits;
                    let next_version = state.page_stamp_seq + 1;
                    let updated = if !edited
                        && let Some((cached, stamp)) = state.page_cache.get_mut(&route)
                        && Some(stamp.version) == taken_version
                    {
                        // Not on screen, it is needed only here.
                        *cached = if current {
                            page.clone()
                        } else {
                            std::mem::take(&mut page)
                        };
                        stamp.version = next_version;
                        if route.pages_on_scroll() {
                            stamp.mark_fresh();
                        }
                        true
                    } else {
                        false
                    };
                    if updated {
                        state.page_stamp_seq = next_version;
                    }
                    drop(state);
                    app.keep_on_disk(&route);
                }
                if current {
                    app.extend_page(page, route, generation, whole);
                }
            },
        );
    }

    /// The cached Home, unlike the page on screen, has Listen again as YouTube
    /// sent it. After a failed request it is neither cached nor saved, so the
    /// next visit asks again.
    fn complete_home(self: &Rc<Self>, page: &Page, shown: usize, whole: bool) {
        let saved = {
            let mut state = self.state.borrow_mut();
            if !whole {
                state.page_cache.remove(&Route::Home);
                return;
            }
            let Some((cached, _)) = state.page_cache.get_mut(&Route::Home) else {
                return;
            };
            cached
                .sections
                .extend(page.sections.iter().skip(shown).cloned());
            cached.more.clone_from(&page.more);
            cached.more.is_none().then(|| cached.sections.clone())
        };
        if let Some(saved) = saved {
            self.save_home(saved);
        }
    }

    /// Shows tracks or cards added to the shown sections, re-applying whole-list sorts and
    /// HUD indices cleanly once a page finishes loading.
    fn extend_page(self: &Rc<Self>, raw_page: Page, route: Route, generation: u64, whole: bool) {
        // Once a Library, Podcast or own-playlist page finishes loading, redrawing in place
        // applies whole-list sorting, oldest-first ordering, `can_dedup` and the letter HUD.
        let redraw_when_whole = raw_page.more.is_none()
            && matches!(
                route,
                Route::Library
                    | Route::LibraryPlaylists
                    | Route::LibraryAlbums
                    | Route::LibraryArtists
                    | Route::LibrarySongs
                    | Route::LibraryPodcasts
                    | Route::Podcast(_)
                    | Route::Playlist(_)
            );
        if redraw_when_whole {
            self.prepare_reshow();
            self.show_page(raw_page);
            return;
        }

        let transformed = transform_page(&self.state.borrow(), raw_page);
        let page = transformed.page;

        let (shown_tracks, shown_sections, grown) = {
            let state = self.state.borrow();
            let tracks = match state.page.sections.first() {
                Some(Section::Tracks { tracks, .. }) => tracks.len(),
                _ => 0,
            };
            // Each card list that changed, with how many it showed, or none if
            // its cards moved (sorted, or unsorted again).
            let grown: Vec<(usize, Option<usize>)> = state
                .page
                .sections
                .iter()
                .zip(&page.sections)
                .enumerate()
                .filter_map(|(i, sections)| match sections {
                    (Section::Cards { cards: old, .. }, Section::Cards { cards: new, .. })
                        if old != new =>
                    {
                        Some((i, new.starts_with(old).then_some(old.len())))
                    }
                    _ => None,
                })
                .collect();
            (tracks, state.page.sections.len(), grown)
        };

        let (lazy_rows, mut added) = self.grow_cards(&route, &page.sections, grown, generation);

        if let Some(Section::Tracks {
            tracks, numbered, ..
        }) = page.sections.first()
            && tracks.len() > shown_tracks
            && shown_sections > 0
            && let Some(last_row) = (0..self.rows().row_count()).rev().find(|&i| {
                self.rows()
                    .row_data(i)
                    .is_some_and(|r| r.kind == RowKind::Track && r.section == 0)
            })
        {
            for (index, track) in tracks.iter().enumerate().skip(shown_tracks) {
                let row_index = last_row + 1 + index - shown_tracks;
                let row = {
                    let state = self.state.borrow();
                    track_row_with(
                        track,
                        index,
                        *numbered,
                        0,
                        &state.downloads,
                        &state.episodes,
                        &state.page_selected,
                    )
                };
                self.rows().insert(row_index, row);
            }
        }

        if page.sections.len() > shown_sections {
            let mut built = Built::new(&route);
            {
                let state = self.state.borrow();
                let stub = Transformed {
                    page: page.clone(),
                    can_sort_oldest: false,
                    podcasts_new_episodes: None,
                    explore_empty_note: None,
                    podcast_all_listened: false,
                };
                for (section_index, section) in
                    page.sections.iter().enumerate().skip(shown_sections)
                {
                    let meta = title_meta_for(&route, &state, &stub, section_index, section);
                    built.section(section_index, section, meta, &state);
                }
            }
            let Built {
                rows,
                card_art,
                track_art,
                ..
            } = built;
            added.extend(rows.iter().map(|r| (r.cards.clone(), 0)));
            self.rows().extend(rows);
            self.load_art(card_art, track_art, generation);
        }

        let more = page.more.is_some();
        self.state.borrow_mut().page = page;
        // Once the page holds their cards' artwork.
        for &row in &lazy_rows {
            self.load_grid(row, None);
        }
        self.mark_cards(added.into_iter());
        self.header_changed();
        self.follow_more(route, generation, more, whole);
        if more {
            for row in lazy_rows {
                if let Some((_, end)) = self.grid_lines.borrow().get(&row).copied() {
                    self.more_near_grid(row, end);
                }
            }
        }
    }

    /// Shows `grown`'s sections' cards past how many each showed (none: afresh);
    /// returns the lazy grids' rows and each model's first new card.
    fn grow_cards(
        self: &Rc<Self>,
        route: &Route,
        sections: &[Section],
        grown: Vec<(usize, Option<usize>)>,
        generation: u64,
    ) -> (Vec<usize>, Vec<(ModelRc<CardItem>, usize)>) {
        let preview_cap = if *route == Route::Library {
            match self.state.borrow().settings.library_layout {
                LibraryLayout::Compact => Some(PREVIEW_COMPACT),
                LibraryLayout::List => Some(PREVIEW_LIST),
                LibraryLayout::Grid => None,
            }
        } else {
            None
        };
        let (mut lazy_rows, mut added) = (Vec::new(), Vec::new());
        for (i, shown) in grown {
            let Section::Cards { cards, layout, .. } = &sections[i] else {
                continue;
            };
            let slice = match preview_cap {
                Some(cap) if cards.len() > cap => &cards[..cap],
                _ => cards.as_slice(),
            };
            let Some((at, mut row)) = (0..self.rows().row_count()).find_map(|r| {
                let row = self.rows().row_data(r)?;
                (row.section == i as i32 && row.cards.row_count() > 0).then_some((r, row))
            }) else {
                continue;
            };
            let lazy = is_lazy(slice, row.kind, route.pages_on_scroll());
            // Grown long, a grid starts again bare, so art still on its way to
            // its cards lands on none, and only those near the screen get theirs.
            let mut changed = row.lazy_art != lazy;
            row.lazy_art = lazy;
            // Grown in place, so the cards shown and what lies below stay put.
            let mut from = 0;
            if !changed
                && let Some(shown) = shown.filter(|&shown| shown <= slice.len())
                && let Some(model) = row.cards.as_any().downcast_ref::<VecModel<CardItem>>()
            {
                model.extend(
                    slice[shown..]
                        .iter()
                        .map(|c| section_card(c, layout, lazy, false)),
                );
                from = shown;
            } else {
                row.cards = card_model(slice, layout, lazy, false);
                changed = true;
            }
            let model = row.cards.clone();
            added.push((model.clone(), from));
            if changed {
                self.rows().set_row_data(at, row);
            }
            if lazy {
                lazy_rows.push(at);
            } else {
                // Those shown have theirs.
                let mut urls = vec![None; from];
                urls.extend(slice[from..].iter().map(|c| c.thumb.clone()));
                self.load_art(
                    vec![(model, urls, card_edge(layout))],
                    Vec::new(),
                    generation,
                );
            }
        }
        (lazy_rows, added)
    }

    /// Shows the page's header as it now is, its song count for one.
    pub(in crate::app) fn refresh_header(&self) {
        let state = self.state.borrow();
        let Some(header) = &state.page.header else {
            return;
        };
        let title = s(&header.title);
        let meta = s(&header.meta);
        let tracks = state.page.header_tracks();
        let downloaded =
            !tracks.is_empty() && tracks.iter().all(|t| state.downloads.contains(&t.id));
        let can_dedup = state.signed_in
            && matches!(state.route, Route::Playlist(_))
            && header.editable
            && state.page.more.is_none();
        drop(state);

        self.ui().set_page_title(title.clone());
        if let Some(i) = self.find_row(RowKind::Header)
            && let Some(mut row) = self.rows().row_data(i)
        {
            row.title = title;
            row.meta = meta;
            row.downloaded = downloaded;
            row.can_dedup = can_dedup;
            self.rows().set_row_data(i, row);
        }
    }
}

/// The date, as "Tuesday 24 November", and the hour's greeting.
fn greeting() -> (String, &'static str) {
    let now = crate::app::local_now();
    (i18n::weekday_date(now.date()), greeting_for(now.hour()))
}

fn greeting_for(hour: u8) -> &'static str {
    match hour {
        4..12 => tr!("Good morning"),
        12..18 => tr!("Good afternoon"),
        18..23 => tr!("Good evening"),
        _ => tr!("Good night"),
    }
}

pub(super) fn route_tint(route: &Route) -> slint::Color {
    let rgb = match route {
        // Transparent, for the page to follow the theme's accent.
        Route::Home
        | Route::Explore
        | Route::Search(..)
        | Route::History
        | Route::Downloads
        | Route::Replay(_) => {
            return slint::Color::default();
        }
        Route::Library
        | Route::LibraryPlaylists
        | Route::LibraryAlbums
        | Route::LibraryArtists
        | Route::LibrarySongs
        | Route::LibraryPodcasts
        | Route::Folder(_)
        | Route::LocalPlaylist(_) => 0x3d1f5c,
        _ => 0x333333,
    };
    opaque(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Episode;

    #[test]
    fn greets_by_hour() {
        assert_eq!(greeting_for(4), "Good morning");
        assert_eq!(greeting_for(11), "Good morning");
        assert_eq!(greeting_for(12), "Good afternoon");
        assert_eq!(greeting_for(18), "Good evening");
        assert_eq!(greeting_for(23), "Good night");
        assert_eq!(greeting_for(2), "Good night");
    }

    #[test]
    fn lazy_grids_keep_art_a_little_past_the_screen() {
        assert_eq!(grid_keeps(80, 160), 60..180);
        assert_eq!(grid_keeps(0, 40), 0..50, "none before the first");
    }

    #[test]
    fn lazy_grids_ask_only_for_cards_new_near_the_screen() {
        assert!(newly_near(10, 20, Some((5, 15))).eq(15..20));
        assert!(newly_near(10, 20, Some((15, 30))).eq(10..15));
        assert!(newly_near(10, 20, None).eq(10..20), "all when first said");
    }

    #[test]
    fn pins_keep_library_still_where_slint_does_not() {
        assert_eq!(pins_scroll(true, 0.0, 300.0), None, "at the top they show");
        assert_eq!(pins_scroll(true, -20.0, 300.0), Some(-320.0));
        assert_eq!(
            pins_scroll(true, -20.0, 0.0),
            Some(0.0),
            "gone, back to the top"
        );
        assert_eq!(pins_scroll(true, 0.0, 0.0), None);
        assert_eq!(pins_scroll(false, -900.0, 300.0), None, "Slint keeps it");
        assert_eq!(pins_scroll(false, -900.0, 0.0), None);
    }

    #[test]
    fn artist_credit_matching_preserves_commas_and_ampersands_in_names() {
        let known: HashSet<String> = [
            "Tyler, The Creator",
            "Simon & Garfunkel",
            "Beyoncé",
            "Kali Uchis",
        ]
        .into_iter()
        .map(fold_artist_name)
        .collect();

        assert!(matches_artist_credit(
            "Tyler, The Creator & Pharrell",
            &known
        ));
        assert!(matches_artist_credit(
            "Paul Simon, Simon & Garfunkel",
            &known
        ));
        assert!(matches_artist_credit("BEYONCE", &known));
        assert!(matches_artist_credit("A, B, & Kali Uchis", &known));
        assert!(!matches_artist_credit("The Creator", &known));
        assert!(!matches_artist_credit("Someone Else", &known));
        assert_eq!(
            api::album_artist("Single \u{2022} Tyler, The Creator & Kali Uchis \u{2022} 2026"),
            "Tyler, The Creator & Kali Uchis"
        );
        assert_eq!(api::album_artist("Album \u{2022} 2026"), "");
    }

    #[test]
    fn sorts_podcast_episodes_oldest_first_keeping_undated_slots() {
        let ep = |id: &str, published: Option<i64>| Track {
            id: id.into(),
            episode: Some(Box::new(Episode {
                published,
                ..Default::default()
            })),
            ..Default::default()
        };
        let mut tracks = vec![
            ep("trailer", None),
            ep("ep3", Some(300)),
            ep("ep2_a", Some(200)),
            ep("ep2_b", Some(200)),
            ep("bonus", None),
            ep("ep1", Some(100)),
        ];
        sort_episodes_oldest_first(&mut tracks);
        let ids: Vec<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["trailer", "ep1", "ep2_a", "ep2_b", "bonus", "ep3"]);
    }

    #[test]
    fn sorts_library_cards_keeping_liked_music_first_and_undated_last() {
        let mut playlists = vec![
            Card::bare(CardKind::Playlist, "PLz", "Zed"),
            Card::bare(CardKind::Playlist, "LM", "Liked music"),
            Card::bare(CardKind::Playlist, "PLa", "Alpha"),
        ];
        sort_cards(&mut playlists, LibraryList::Playlists, LibrarySort::Title);
        let ids: Vec<&str> = playlists.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["LM", "PLa", "PLz"]);

        let album = |id: &str, title: &str, subtitle: &str| Card {
            subtitle: subtitle.to_owned(),
            ..Card::bare(CardKind::Album, id, title)
        };
        let mut albums = vec![
            album("old", "Old", "Album \u{2022} A \u{2022} 2015"),
            album("none", "Undated", "Album \u{2022} A"),
            album("new_b", "Bravo", "Album \u{2022} B \u{2022} 2024"),
            album("new_a", "Alpha", "Album \u{2022} A \u{2022} 2024"),
        ];
        sort_cards(&mut albums, LibraryList::Albums, LibrarySort::Year);
        let ids: Vec<&str> = albums.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["new_a", "new_b", "old", "none"]);
    }

    #[test]
    fn letter_for_maps_accents_symbols_and_non_latin() {
        assert_eq!(letter_for("abbey road"), 'A');
        assert_eq!(letter_for("Édith Piaf"), 'E');
        assert_eq!(letter_for("1989"), '#');
        assert_eq!(letter_for(" (Intro)"), '#');
        assert_eq!(letter_for(""), '#');
        assert_eq!(letter_for("東京"), '東');
    }

    #[test]
    fn section_order_puts_artist_albums_first_without_mutating_sections() {
        let sections = vec![
            Section::Tracks {
                title: tr!("Songs").to_owned(),
                tracks: Vec::new(),
                mode: QueueMode::Section,
                numbered: false,
            },
            Section::Cards {
                title: tr!("Albums").to_owned(),
                cards: Vec::new(),
                layout: CardLayout::Carousel,
            },
            Section::Cards {
                title: tr!("Singles & EPs").to_owned(),
                cards: Vec::new(),
                layout: CardLayout::Carousel,
            },
        ];
        assert_eq!(
            section_display_order(&Route::Artist("UC1".into()), &sections, true, false),
            vec![1, 0, 2]
        );
        assert_eq!(
            section_display_order(&Route::Artist("UC1".into()), &sections, false, false),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn needs_full_page_covers_editable_playlists_oldest_podcasts_and_artist_songs() {
        let mut settings = crate::settings::Settings::default();
        let editable_pl = Page {
            header: Some(Header {
                editable: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let plain_pl = Page {
            header: Some(Header {
                editable: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let pl_route = Route::Playlist("PL1".into());
        assert!(needs_full_page_for(&pl_route, &editable_pl, &settings));
        assert!(!needs_full_page_for(&pl_route, &plain_pl, &settings));

        let show_route = Route::Podcast("PLshow".into());
        assert!(!needs_full_page_for(&show_route, &plain_pl, &settings));
        settings.oldest_first_shows.insert("PLshow".into());
        assert!(needs_full_page_for(&show_route, &plain_pl, &settings));
        let giant_show = Page {
            header: Some(Header {
                count: Some(600),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!needs_full_page_for(&show_route, &giant_show, &settings));

        assert!(!needs_full_page_for(
            &Route::LibrarySongs,
            &plain_pl,
            &settings
        ));
        settings
            .library_sorts
            .insert(LibraryList::Songs, LibrarySort::Title);
        assert!(!needs_full_page_for(
            &Route::LibrarySongs,
            &plain_pl,
            &settings
        ));
        settings
            .library_sorts
            .insert(LibraryList::Songs, LibrarySort::Artist);
        assert!(needs_full_page_for(
            &Route::LibrarySongs,
            &plain_pl,
            &settings
        ));

        // Card-grid search filters stay lazy even with fewer than LAZY_GRID cards.
        let short_cards = vec![Card::bare(CardKind::Album, "a1", "One")];
        assert!(!is_lazy(&short_cards, RowKind::Grid, false));
        assert!(is_lazy(&short_cards, RowKind::Grid, true));
        assert!(!is_lazy(&short_cards, RowKind::Carousel, true));

        // Filtered track lists keep loading until enough visible rows land, without retry loops.
        let empty_tracks = Page::default();
        let full_tracks = Page {
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![Track::default(); MORE_AHEAD],
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        };
        let default_settings = crate::settings::Settings::default();
        assert!(!should_pause_more(
            &show_route,
            &empty_tracks,
            &default_settings,
            true,
            true
        ));
        assert!(should_pause_more(
            &show_route,
            &full_tracks,
            &default_settings,
            true,
            true
        ));
        assert!(should_pause_more(
            &show_route,
            &empty_tracks,
            &default_settings,
            true,
            false
        ));
        assert!(should_pause_more(
            &Route::Search("q".into(), Some(api::SearchKind::Albums)),
            &empty_tracks,
            &default_settings,
            true,
            true
        ));
    }
}
