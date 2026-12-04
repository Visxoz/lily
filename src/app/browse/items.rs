use crate::app::s;
use crate::{
    CardItem, RowItem, RowKind, TrackItem,
    api::{self, Card, CardKind, Track},
    images,
};

/// An episode shows its show as the artist, leading to it, and its date as the album.
pub(in crate::app) fn track_item(track: &Track, number: usize, downloaded: bool) -> TrackItem {
    let episode = track.episode.as_deref();
    TrackItem {
        id: s(&track.id),
        title: s(&track.title),
        artists: s(track.artist_names()),
        album: s(episode.map_or(track.album_name(), |e| e.date.as_str())),
        duration: s(track.duration.map(api::format_duration).unwrap_or_default()),
        art: images::cached_or_empty(track.thumb.as_deref(), images::ROW),
        number: s(number.to_string()),
        has_artist: track.show().or(track.first_artist_id()).is_some(),
        has_album: track.album_id().is_some(),
        downloaded,
        local: track.is_local(),
        episode: episode.is_some(),
        radio: track.seeds_radio(),
    }
}

pub(in crate::app) fn track_row(
    track: &Track,
    index: usize,
    numbered: bool,
    section: usize,
    downloaded: bool,
) -> RowItem {
    let number = if numbered {
        track.track_nr.map_or(index + 1, usize::from)
    } else {
        index + 1
    };
    RowItem {
        kind: RowKind::Track,
        track: track_item(track, number, downloaded),
        numbered,
        show_album: !numbered,
        section: section as i32,
        index: index as i32,
        ..Default::default()
    }
}

pub(in crate::app) fn card_item(card: &Card, edge: u32) -> CardItem {
    CardItem {
        art: images::cached_or_empty(card.thumb.as_deref(), edge),
        ..bare_card(card)
    }
}

/// `card_item` without its art, for a lazy grid to load once near the screen.
pub(in crate::app) fn bare_card(card: &Card) -> CardItem {
    CardItem {
        kind: s(card.kind.as_str()),
        id: s(&card.id),
        title: s(&card.title),
        subtitle: s(&card.subtitle),
        round: card.kind == CardKind::Artist,
        ..Default::default()
    }
}
