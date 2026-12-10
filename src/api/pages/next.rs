//! What the player asks for: radios, a song's details and lyrics, and search
//! suggestions.

use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};

use crate::api::{
    Result, Track,
    convert::ROW_THUMB,
    err,
    innertube::{Query, masks},
    parse::{
        Badge, Navigation, Runs, Sections, Thumbnails, Watch, artists_in, each, episode_in,
        is_explicit,
    },
    video_id,
};

/// The player's params for a radio.
const RADIO: &str = "wAEB8gECeAE%3D";

pub struct Details {
    pub duration: Option<u32>,
    /// The Lyrics tab's browse ID.
    pub lyrics_id: Option<String>,
}

/// `None` when the network call failed, so transient errors aren't cached as empty.
pub(super) async fn suggestions(q: &Query, query: &str) -> Option<Vec<String>> {
    let q = q.clone().field_mask(masks::SEARCH_SUGGESTIONS);
    let asked = q.post("music/get_search_suggestions", json!({ "input": query }));
    asked.await.ok().map(|json| terms(&json))
}

/// Asked as the account, as a private playlist's radio is its owner's alone.
pub(super) async fn radio(q: &Query, playlist_id: &str) -> Result<Vec<Track>> {
    let q = q.pinned().signed_in();
    let signed_in = q.is_signed_in();
    let q = q.field_mask(masks::radio(signed_in));
    let lang = q.hl();
    let body = json!({ "playlistId": playlist_id, "params": RADIO });
    ask(&q, body).await?.tracks_in(&lang)
}

/// Returns the track's radio and, when the first queue item is `id`, any harvested Lyrics tab ID.
pub(super) async fn track_radio(
    q: &Query,
    id: &str,
    with_song: bool,
) -> Result<(Vec<Track>, Option<Option<String>>)> {
    let q = q.pinned().field_mask(masks::radio(false));
    let lang = q.hl();
    let id = video_id(id)?;
    let mut body = json!({ "playlistId": format!("RDAMVM{id}"), "params": RADIO });
    // Asked with its video, the radio starts with the song itself.
    if with_song {
        body["videoId"] = id.into();
    }
    let next = ask(&q, body).await?;
    let tracks = next.tracks_in(&lang)?;
    let lyrics_id = tracks
        .first()
        .is_some_and(|t| t.id == id)
        .then(|| next.lyrics_browse_id())
        .flatten();
    Ok((tracks, lyrics_id))
}

/// Lyrics tab browse ID alone from `/next` (`None` = confirmed unavailable).
pub(super) async fn lyrics_browse_id(q: &Query, id: &str) -> Result<Option<String>> {
    let id = video_id(id)?;
    let q = q.clone().field_mask(masks::LYRICS_NEXT);
    ask(&q, json!({ "videoId": id }))
        .await?
        .lyrics_browse_id()
        .ok_or_else(|| "YouTube sent no song details".into())
}

/// Lyrics tab browse ID plus track duration from `/next`.
pub(super) async fn lyrics_and_length(q: &Query, id: &str) -> Result<Details> {
    let id = video_id(id)?;
    let q = q.clone().field_mask(masks::LYRICS_NEXT_WITH_LENGTH);
    ask(&q, json!({ "videoId": id })).await?.details(id)
}

/// Harvests the Lyrics tab browse ID from any `/next` reply (`None` if tabs are absent).
pub(in crate::api) fn extract_lyrics_browse_id(json: &str) -> Option<Option<String>> {
    serde_json::from_str::<Next>(json).ok()?.lyrics_browse_id()
}

/// Plain lyrics' body and source line; none when YouTube has none.
pub(super) async fn lyrics(q: &Query, lyrics_id: &str) -> Result<Option<(String, String)>> {
    let q = q.clone().field_mask(masks::PLAIN_LYRICS);
    plain_lyrics(&q.browse(lyrics_id, None).await.map_err(err)?)
}

async fn ask(q: &Query, mut body: Value) -> Result<Next> {
    body["enablePersistentPlaylistPanel"] = true.into();
    body["isAudioOnly"] = true.into();
    body["tunerSettingValue"] = "AUTOMIX_SETTING_NORMAL".into();
    let json = q.post("next", body).await.map_err(err)?;
    serde_json::from_str(&json).map_err(err)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Next {
    contents: NextContents,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct NextContents {
    single_column_music_watch_next_results_renderer: WatchNext,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct WatchNext {
    tabbed_renderer: Tabbed,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Tabbed {
    watch_next_tabbed_results_renderer: Tabs,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Tabs {
    tabs: Vec<Tab>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Tab {
    tab_renderer: TabRenderer,
}

/// The queue's tab holds it; the others link their pages.
#[derive(Deserialize, Default)]
#[serde(default)]
struct TabRenderer {
    content: TabContent,
    endpoint: Navigation,
    /// A song without lyrics greys out its Lyrics tab.
    unselectable: bool,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TabContent {
    music_queue_renderer: Option<Queue>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Queue {
    content: QueueContent,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct QueueContent {
    playlist_panel_renderer: Sections,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PanelItem {
    playlist_panel_video_renderer: Option<PanelVideo>,
    /// Signed in, a song with a music video comes wrapped with it.
    playlist_panel_video_wrapper_renderer: Option<Box<Wrapper>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Wrapper {
    primary_renderer: PanelItem,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PanelVideo {
    video_id: String,
    title: Runs,
    length_text: Runs,
    /// "Artist • Album • 2022", or for videos "Artist • 250M views".
    long_byline_text: Runs,
    badges: Vec<Badge>,
    thumbnail: Thumbnails,
    navigation_endpoint: Navigation,
}

impl Next {
    fn tabs(&self) -> impl Iterator<Item = &TabRenderer> {
        let watch = &self
            .contents
            .single_column_music_watch_next_results_renderer;
        let tabbed = &watch.tabbed_renderer.watch_next_tabbed_results_renderer;
        tabbed.tabs.iter().map(|t| &t.tab_renderer)
    }

    fn queue(&self) -> Option<impl Iterator<Item = PanelVideo> + '_> {
        let queue = (self.tabs()).find_map(|t| t.content.music_queue_renderer.as_ref())?;
        Some(each(&queue.content.playlist_panel_renderer.contents).filter_map(PanelItem::song))
    }

    /// The queue's songs; an empty queue is how YouTube refuses a radio.
    fn tracks_in(&self, language: &str) -> Result<Vec<Track>> {
        let tracks: Vec<Track> = (self.queue().into_iter().flatten())
            .filter_map(|video| video.track_in(language))
            .collect();
        if tracks.is_empty() {
            return Err("YouTube has no radio for this".into());
        }
        Ok(tracks)
    }

    /// `None` when tabs are absent; `Some(None)` when the Lyrics tab is greyed out or missing.
    fn lyrics_browse_id(&self) -> Option<Option<String>> {
        self.tabs().next()?;
        let id = self
            .tabs()
            .filter(|t| !t.unselectable)
            .filter_map(|t| t.endpoint.browse_endpoint.as_ref())
            .find(|b| b.page_type() == "MUSIC_PAGE_TYPE_TRACK_LYRICS")
            .map(|b| b.browse_id.clone())
            .filter(|id| !id.is_empty());
        Some(id)
    }

    fn details(&self, id: &str) -> Result<Details> {
        let mut queue = self.queue().ok_or("YouTube sent no song details")?;
        let song = queue.find(|v| v.video_id == id);
        let lyrics_id = self.lyrics_browse_id().flatten();
        Ok(Details {
            duration: song.and_then(|v| v.length_text.duration()),
            lyrics_id,
        })
    }
}

impl PanelItem {
    /// The song, out of any wrapper holding its music video.
    fn song(self) -> Option<PanelVideo> {
        let wrapped = self.playlist_panel_video_wrapper_renderer;
        (self.playlist_panel_video_renderer).or_else(|| wrapped?.primary_renderer.song())
    }
}

impl PanelVideo {
    fn track_in(self, language: &str) -> Option<Track> {
        if self.video_id.is_empty() {
            return None;
        }
        let watch = self.navigation_endpoint.watch_endpoint.as_ref();
        let (artists, episode) = if watch.is_some_and(Watch::is_episode) {
            let (shows, episode) = episode_in([&self.long_byline_text], language);
            (shows, Some(episode))
        } else {
            (artists_in(&self.long_byline_text.runs, language), None)
        };
        Some(Track {
            title: self.title.text(),
            artists,
            episode,
            album: self.long_byline_text.album(),
            duration: self.length_text.duration(),
            thumb: self.thumbnail.pick(ROW_THUMB),
            video: watch.is_some_and(Watch::is_video),
            explicit: is_explicit(&self.badges),
            id: self.video_id,
            ..Default::default()
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LyricsAnswer {
    contents: LyricsContents,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LyricsContents {
    /// "Lyrics not available".
    message_renderer: Option<IgnoredAny>,
    section_list_renderer: Sections,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LyricsSection {
    music_description_shelf_renderer: Option<LyricsShelf>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LyricsShelf {
    description: Runs,
    footer: Runs,
}

fn plain_lyrics(json: &str) -> Result<Option<(String, String)>> {
    let answer: LyricsAnswer = serde_json::from_str(json).map_err(err)?;
    if answer.contents.message_renderer.is_some() {
        return Ok(None);
    }
    let shelf = each::<LyricsSection>(&answer.contents.section_list_renderer.contents)
        .find_map(|s| s.music_description_shelf_renderer)
        .ok_or("YouTube's lyrics came in an unknown shape")?;
    let body = shelf.description.text();
    Ok((!body.is_empty()).then(|| (body, shelf.footer.text())))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Suggestions {
    contents: Vec<SuggestionSection>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SuggestionSection {
    search_suggestions_section_renderer: Sections,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SuggestionItem {
    search_suggestion_renderer: Option<Suggestion>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Suggestion {
    suggestion: Runs,
}

/// The searches suggested, not the songs and pages after them.
fn terms(json: &str) -> Vec<String> {
    let Ok(answer) = serde_json::from_str::<Suggestions>(json) else {
        return Vec::new();
    };
    (answer.contents.iter())
        .flat_map(|s| each::<SuggestionItem>(&s.search_suggestions_section_renderer.contents))
        .filter_map(|item| Some(item.search_suggestion_renderer?.suggestion.text()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel_video(id: &str, video_type: &str, byline: &str) -> String {
        format!(
            r#"{{"videoId":"{id}","title":{{"runs":[{{"text":"Title {id}"}}]}},"lengthText":{{"runs":[{{"text":"2:56"}}]}},
              "longBylineText":{{"runs":{byline}}},
              "thumbnail":{{"thumbnails":[{{"url":"https://lh3.googleusercontent.com/x=w60-h60-l90-rj","width":60}}]}},
              "navigationEndpoint":{{"watchEndpoint":{{"videoId":"{id}","watchEndpointMusicSupportedConfigs":{{"watchEndpointMusicConfig":{{"musicVideoType":"{video_type}"}}}}}}}}}}"#
        )
    }

    fn item(id: &str, video_type: &str, byline: &str) -> String {
        format!(
            r#"{{"playlistPanelVideoRenderer":{}}}"#,
            panel_video(id, video_type, byline)
        )
    }

    const SONG_BYLINE: &str = r#"[{"text":"Rich The Kid","navigationEndpoint":{"browseEndpoint":{"browseId":"UCr"}}},{"text":" • "},
        {"text":"The World Is Yours","navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_1"}}},{"text":" • "},{"text":"2018"}]"#;
    const VIDEO_BYLINE: &str = r#"[{"text":"Darude","navigationEndpoint":{"browseEndpoint":{"browseId":"UCd"}}},{"text":" • "},{"text":"324M views"}]"#;
    const EPISODE_BYLINE: &str = r#"[{"text":"Quiet Hours","navigationEndpoint":{"browseEndpoint":{"browseId":"MPSPPLquiet"}}},{"text":" • "},{"text":"Nov 17"}]"#;
    const SONG: &str = "MUSIC_VIDEO_TYPE_ATV";
    const VIDEO: &str = "MUSIC_VIDEO_TYPE_OMV";
    const EPISODE: &str = "MUSIC_VIDEO_TYPE_PODCAST_EPISODE";

    fn next(items: &[String]) -> String {
        let tab = |endpoint: &str, page: &str| {
            format!(
                r#"{{"tabRenderer":{{"endpoint":{{"browseEndpoint":{{"browseId":"{endpoint}","browseEndpointContextSupportedConfigs":{{"browseEndpointContextMusicConfig":{{"pageType":"{page}"}}}}}}}}}}}}"#
            )
        };
        format!(
            r#"{{"contents":{{"singleColumnMusicWatchNextResultsRenderer":{{"tabbedRenderer":{{"watchNextTabbedResultsRenderer":{{"tabs":[
              {{"tabRenderer":{{"content":{{"musicQueueRenderer":{{"content":{{"playlistPanelRenderer":{{"contents":[{}]}}}}}}}}}}}},
              {},
              {{"tabRenderer":{{"content":{{"sectionListRenderer":{{"contents":[]}}}}}}}},
              {}]}}}}}}}}}}"#,
            items.join(","),
            tab("MPLYt_1", "MUSIC_PAGE_TYPE_TRACK_LYRICS"),
            tab("MPTRt_1", "MUSIC_PAGE_TYPE_TRACK_RELATED"),
        )
    }

    fn parse(json: &str) -> Next {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn reads_a_radio() {
        let items = [
            item("yjDMUQPpJk4", SONG, SONG_BYLINE),
            item("y6120QOlsfU", VIDEO, VIDEO_BYLINE),
            format!(
                r#"{{"playlistPanelVideoWrapperRenderer":{{"primaryRenderer":{},
                  "counterpart":[{{"counterpartRenderer":{}}}]}}}}"#,
                item("wrappedSong", SONG, SONG_BYLINE),
                item("itsVideo123", VIDEO, VIDEO_BYLINE),
            ),
            r#"{"automixPreviewVideoRenderer":{}}"#.to_owned(),
            r#"{"playlistPanelVideoRenderer":{"videoId":7}}"#.to_owned(),
            item("anEpisode01", EPISODE, EPISODE_BYLINE),
        ];
        let tracks = parse(&next(&items)).tracks_in("en").unwrap();
        let ids: Vec<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
        let expected = ["yjDMUQPpJk4", "y6120QOlsfU", "wrappedSong", "anEpisode01"];
        assert_eq!(ids, expected, "odd items skipped");
        let song = &tracks[0];
        assert_eq!(song.title, "Title yjDMUQPpJk4");
        assert_eq!(song.artist_names(), "Rich The Kid");
        let album = ("MPREb_1".into(), "The World Is Yours".into());
        assert_eq!(song.album, Some(album));
        assert_eq!(song.duration, Some(176));
        let thumb = song.thumb.as_deref().unwrap();
        assert!(thumb.ends_with("=w120-h120-l80-rj"));
        assert!(!song.video);
        assert!(tracks[1].video);
        assert_eq!(tracks[1].artist_names(), "Darude");
        assert_eq!(tracks[1].album, None);
        assert!(tracks[..3].iter().all(|t| !t.is_episode()));
        let episode = &tracks[3];
        assert!(episode.is_episode() && !episode.video);
        assert_eq!(episode.show(), Some("PLquiet"));
        assert_eq!(episode.artist_names(), "Quiet Hours");
    }

    #[test]
    fn reads_explicit_badge_on_queue_items() {
        let explicit_item = item("exp1", SONG, SONG_BYLINE).replace(
            r#""videoId":"exp1","#,
            r#""videoId":"exp1","badges":[{"musicInlineBadgeRenderer":{"icon":{"iconType":"MUSIC_EXPLICIT_BADGE"}}}],"#,
        );
        let tracks = parse(&next(&[explicit_item])).tracks_in("en").unwrap();
        assert!(tracks[0].explicit);
    }

    #[test]
    fn has_no_radio_without_a_queue() {
        assert!(parse("{}").tracks_in("en").is_err());
        assert!(
            parse(&next(&[])).tracks_in("en").is_err(),
            "an empty queue too"
        );
        assert!(parse("{}").details("y6120QOlsfU").is_err());
    }

    #[test]
    fn reads_details() {
        let items = [
            item("TjsfgUkT0eg", SONG, SONG_BYLINE),
            r#"{"automixPreviewVideoRenderer":{}}"#.to_owned(),
        ];
        let details = parse(&next(&items)).details("TjsfgUkT0eg").unwrap();
        assert_eq!(details.duration, Some(176));
        assert_eq!(details.lyrics_id.as_deref(), Some("MPLYt_1"));
        let other = parse(&next(&items)).details("y6120QOlsfU").unwrap();
        assert_eq!(other.duration, None, "only the song's own length");
    }

    #[test]
    fn extracts_lyrics_browse_id_without_queue_and_respects_unselectable() {
        let tabs_only = r#"{"contents":{"singleColumnMusicWatchNextResultsRenderer":{"tabbedRenderer":{"watchNextTabbedResultsRenderer":{"tabs":[
            {"tabRenderer":{}},
            {"tabRenderer":{"unselectable":false,"endpoint":{"browseEndpoint":{"browseId":"MPLYt_ok","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_TRACK_LYRICS"}}}}}}
        ]}}}}}"#;
        assert_eq!(
            extract_lyrics_browse_id(tabs_only),
            Some(Some("MPLYt_ok".into()))
        );
        let unselectable = tabs_only.replace("\"unselectable\":false", "\"unselectable\":true");
        assert_eq!(extract_lyrics_browse_id(&unselectable), Some(None));
        assert_eq!(extract_lyrics_browse_id("{}"), None);
    }

    #[test]
    fn reads_lyrics_or_their_absence() {
        let lyrics = r#"{"contents":{"sectionListRenderer":{"contents":[{"musicDescriptionShelfRenderer":{
            "description":{"runs":[{"text":"Ayy, plug walk\r\nI don't even"}]},"footer":{"runs":[{"text":"Source: Musixmatch"}]}}}]}}}"#;
        let (body, footer) = plain_lyrics(lyrics).unwrap().unwrap();
        assert_eq!(body, "Ayy, plug walk\r\nI don't even");
        assert_eq!(footer, "Source: Musixmatch");
        let none = r#"{"contents":{"messageRenderer":{"text":{"runs":[{"text":"Lyrics not available"}]}}}}"#;
        assert_eq!(plain_lyrics(none).unwrap(), None);
        let empty = r#"{"contents":{"sectionListRenderer":{"contents":[{"musicDescriptionShelfRenderer":{}}]}}}"#;
        assert_eq!(plain_lyrics(empty).unwrap(), None);
        let unknown = plain_lyrics(r#"{"contents":{}}"#);
        assert!(unknown.is_err(), "an unknown shape isn't none");
    }

    #[test]
    fn reads_suggestions() {
        let json = r#"{"contents":[
            {"searchSuggestionsSectionRenderer":{"contents":[
              {"searchSuggestionRenderer":{"suggestion":{"runs":[{"text":"aesp","bold":true},{"text":"a"}]}}},
              {"searchSuggestionRenderer":{"suggestion":{"runs":[{"text":"aesp","bold":true},{"text":"a lemonade"}]}}},
              {"searchSuggestionRenderer":{"suggestion":7}}]}},
            {"searchSuggestionsSectionRenderer":{"contents":[{"musicResponsiveListItemRenderer":{}}]}}]}"#;
        assert_eq!(terms(json), ["aespa", "aespa lemonade"]);
        assert!(terms("not json").is_empty());
    }
}
