use std::{collections::HashSet, future::Future};

use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use super::{Api, PlaylistPrivacy, Result, Track, err, innertube::masks, pages};
use crate::i18n::tr_noop;

/// Why a playlist couldn't be made public or unlisted, which its toast
/// translates, as the user can act on it.
const NEEDS_CHANNEL: &str = tr_noop!("the account needs a YouTube channel to share playlists");
const PLAYLIST_UNCHANGED: &str = "YouTube didn't change the playlist";

/// Songs or actions YouTube takes in one playlist call.
const PER_REQUEST: usize = 100;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Rating {
    #[default]
    None,
    Like,
    Dislike,
}

impl Rating {
    pub fn is_none(&self) -> bool {
        *self == Rating::None
    }

    /// 0 none, 1 like, 2 dislike, as the UI has it.
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Rating::Like,
            2 => Rating::Dislike,
            _ => Rating::None,
        }
    }

    /// From a like button's `likeStatus`.
    pub fn from_status(status: &str) -> Self {
        match status {
            "LIKE" => Rating::Like,
            "DISLIKE" => Rating::Dislike,
            _ => Rating::None,
        }
    }
}

/// One of the account's own playlists, offered for adding a song to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistOption {
    pub id: String,
    pub title: String,
    /// Already holds the song.
    pub contains: bool,
}

fn all_video_ids(ids: &[String]) -> Result<()> {
    ids.iter().try_for_each(|id| super::video_id(id).map(drop))
}

/// `id`, should it be in the shape of a playlist's, channel's or playlist
/// entry's, so nothing else ever goes into a request that edits the account.
fn youtube_id(id: &str) -> Result<&str> {
    if (1..=64).contains(&id.len()) && super::id_chars(id) {
        Ok(id)
    } else {
        Err("not a YouTube ID".into())
    }
}

/// `id`, should it be in the shape of an upload's, which grows with an
/// album's names.
pub(super) fn checked_entity(id: &str) -> Result<&str> {
    if (1..=1024).contains(&id.len()) && super::id_chars(id) {
        Ok(id)
    } else {
        Err("not an upload's ID".into())
    }
}

fn unique_video_ids(ids: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut unique = Vec::with_capacity(ids.len());
    for id in ids {
        super::video_id(id)?;
        if seen.insert(id.as_str()) {
            unique.push(id.clone());
        }
    }
    if unique.is_empty() {
        return Err("no songs selected".into());
    }
    Ok(unique)
}

fn create_playlist_body(title: &str, first: &[String]) -> Result<Value> {
    let title = title.trim();
    if title.is_empty() {
        return Err("a playlist needs a name".into());
    }
    let mut body = json!({
        "title": title,
        "privacyStatus": "PRIVATE",
    });
    // Omit videoIds when empty so YouTube creates a blank playlist cleanly.
    if !first.is_empty() {
        body["videoIds"] = json!(first);
    }
    Ok(body)
}

fn missing_video_ids(video_ids: &[String], existing: &HashSet<String>) -> Vec<String> {
    video_ids
        .iter()
        .filter(|id| !existing.contains(id.as_str()))
        .cloned()
        .collect()
}

/// How many of `ids` it added.
async fn add_missing_with<Add, AddFut, Read, ReadFut>(
    ids: Vec<String>,
    mut add: Add,
    read: Read,
) -> Result<usize>
where
    Add: FnMut(Vec<String>) -> AddFut,
    AddFut: Future<Output = Result<()>>,
    Read: FnOnce() -> ReadFut,
    ReadFut: Future<Output = Result<HashSet<String>>>,
{
    match add(ids.clone()).await {
        Ok(()) => Ok(ids.len()),
        Err(err) if ids.len() > 1 && err == PLAYLIST_UNCHANGED => {
            let Ok(existing) = read().await else {
                return Err(err);
            };
            let missing = missing_video_ids(&ids, &existing);
            if missing.is_empty() {
                Ok(0)
            } else if missing.len() == ids.len() {
                // None were duplicates, so resending the exact same batch would fail again.
                Err(err)
            } else {
                let added = missing.len();
                add(missing).await.map(|()| added)
            }
        }
        Err(err) => Err(err),
    }
}
impl Api {
    async fn edit(&self, endpoint: &str, body: Value, mask: &'static str) -> Result<String> {
        let q = super::signed_in(&self.query())?.field_mask(mask);
        super::of_account(q.post(endpoint, body).await.map_err(err)?)
    }

    async fn edit_no_retries(
        &self,
        endpoint: &str,
        body: Value,
        mask: &'static str,
    ) -> Result<String> {
        let q = super::signed_in(&self.query())?
            .no_retries()
            .field_mask(mask);
        super::of_account(q.post(endpoint, body).await.map_err(err)?)
    }

    pub async fn rating(&self, video_id: &str) -> Result<Rating> {
        let id = super::video_id(video_id)?;
        let q = super::signed_in(&self.query())?.field_mask(masks::RATING);
        self.cache
            .coalesce_rating(id, || {
                let q = q.clone();
                async move {
                    let json = super::of_account(
                        q.post("next", json!({ "videoId": id }))
                            .await
                            .map_err(err)?,
                    )?;
                    Ok((parse_rating(&json), pages::extract_tab_ids(&json)))
                }
            })
            .await
    }

    pub async fn rate(&self, video_id: &str, rating: Rating) -> Result<()> {
        let endpoint = match rating {
            Rating::Like => "like/like",
            Rating::Dislike => "like/dislike",
            Rating::None => "like/removelike",
        };
        let video_id = super::video_id(video_id)?;
        self.edit(
            endpoint,
            json!({ "target": { "videoId": video_id } }),
            masks::SIGNED_IN_ONLY,
        )
        .await
        .map(drop)
    }

    /// The account's own playlists, marking those that hold all of `video_ids`.
    pub async fn playlists_for(&self, video_ids: &[String]) -> Result<Vec<PlaylistOption>> {
        let ids = unique_video_ids(video_ids)?;
        let json = self
            .edit(
                "playlist/get_add_to_playlist",
                json!({ "videoIds": ids }),
                masks::GET_ADD_TO_PLAYLIST,
            )
            .await?;
        parse_playlists(&json).ok_or_else(|| "YouTube did not list your playlists".into())
    }

    /// Applies `actions` to one of the account's playlists, `PER_REQUEST` at a
    /// time.
    async fn edit_playlist(&self, playlist_id: &str, actions: &[Value]) -> Result<()> {
        let playlist_id = youtube_id(playlist_id)?;
        for chunk in actions.chunks(PER_REQUEST) {
            let reply = self
                .edit(
                    "browse/edit_playlist",
                    json!({ "playlistId": playlist_id, "actions": chunk }),
                    masks::EDIT_PLAYLIST_RESPONSE,
                )
                .await?;
            // A refused edit, such as a full playlist, still answers 200.
            if !succeeded(&reply) {
                // An account without a channel is asked to make one first.
                return Err(if reply.contains("channelCreationFormEndpoint") {
                    NEEDS_CHANNEL.into()
                } else {
                    PLAYLIST_UNCHANGED.into()
                });
            }
        }
        Ok(())
    }

    /// Adds `video_ids` to the end of one of the account's playlists.
    pub async fn add_to_playlist(&self, playlist_id: &str, video_ids: &[String]) -> Result<()> {
        all_video_ids(video_ids)?;
        let actions: Vec<_> = video_ids
            .iter()
            .map(|v| json!({ "action": "ACTION_ADD_VIDEO", "addedVideoId": v }))
            .collect();
        self.edit_playlist(playlist_id, &actions).await
    }

    /// Minimal set of video IDs in a playlist, failing if any continuation failed.
    pub async fn playlist_video_ids(&self, playlist_id: &str) -> Result<HashSet<String>> {
        pages::playlist_video_ids(&self.query(), playlist_id).await
    }

    /// Adds `video_ids`, retrying with only missing tracks if YouTube refuses a batch
    /// because some of the songs are already in the playlist; says how many it added.
    pub async fn add_missing(&self, playlist_id: &str, video_ids: &[String]) -> Result<usize> {
        let ids = unique_video_ids(video_ids)?;
        add_missing_with(
            ids,
            |batch| async move { self.add_to_playlist(playlist_id, &batch).await },
            || async move { self.playlist_video_ids(playlist_id).await },
        )
        .await
    }

    /// Makes a private playlist. The create call takes only so many songs, so
    /// the rest are added after, a batch at a time.
    pub async fn create_playlist(&self, title: &str, video_ids: &[String]) -> Result<Created> {
        all_video_ids(video_ids)?;
        let (first, rest) = video_ids.split_at(video_ids.len().min(PER_REQUEST));
        let body = create_playlist_body(title, first)?;
        let created = self
            .edit_no_retries("playlist/create", body, masks::CREATE_PLAYLIST_RESPONSE)
            .await?;
        let id = serde_json::from_str::<Value>(&created)
            .ok()
            .and_then(|v| v["playlistId"].as_str().map(str::to_owned))
            .ok_or("YouTube did not return the new playlist")?;
        let mut saved = first.len();
        for batch in rest.chunks(PER_REQUEST) {
            if let Err(e) = self.add_to_playlist(&id, batch).await {
                return Ok(Created {
                    id,
                    saved,
                    failed: Some(e),
                });
            }
            saved += batch.len();
        }
        Ok(Created {
            id,
            saved,
            failed: None,
        })
    }
}

/// A playlist made, and how many of its songs went in: all, unless adding a
/// later batch failed.
pub struct Created {
    pub id: String,
    pub saved: usize,
    pub failed: Option<String>,
}

impl Api {
    /// Removes `tracks`, as its page has them, from one of the account's
    /// playlists.
    pub async fn remove_from_playlist(&self, playlist_id: &str, tracks: &[Track]) -> Result<()> {
        let actions = tracks
            .iter()
            .map(|t| {
                let entry = t.set_video_id.as_deref().ok_or("not in your playlist")?;
                Ok(json!({
                    "action": "ACTION_REMOVE_VIDEO",
                    "setVideoId": youtube_id(entry)?,
                    "removedVideoId": super::video_id(&t.id)?,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        self.edit_playlist(playlist_id, &actions).await
    }

    /// Moves the entry `set_video_id` of one of the account's playlists to
    /// before the entry `before`, or to the end.
    pub async fn move_in_playlist(
        &self,
        playlist_id: &str,
        set_video_id: &str,
        before: Option<&str>,
    ) -> Result<()> {
        let mut action = json!({
            "action": "ACTION_MOVE_VIDEO_BEFORE",
            "setVideoId": youtube_id(set_video_id)?,
        });
        // Without a successor YouTube moves it last.
        if let Some(before) = before {
            action["movedSetVideoIdSuccessor"] = youtube_id(before)?.into();
        }
        self.edit_playlist(playlist_id, &[action]).await
    }

    /// Renames one of the account's playlists and sets its description in
    /// one call; `None` leaves either as it is.
    pub async fn edit_playlist_details(
        &self,
        playlist_id: &str,
        title: Option<&str>,
        description: Option<&str>,
    ) -> Result<()> {
        let actions = details_actions(title, description)?;
        if actions.is_empty() {
            return Ok(());
        }
        self.edit_playlist(playlist_id, &actions).await
    }

    pub async fn set_playlist_privacy(
        &self,
        playlist_id: &str,
        privacy: PlaylistPrivacy,
    ) -> Result<()> {
        let privacy = match privacy {
            PlaylistPrivacy::Public => "PUBLIC",
            PlaylistPrivacy::Unlisted => "UNLISTED",
            PlaylistPrivacy::Private => "PRIVATE",
        };
        let action = json!({ "action": "ACTION_SET_PLAYLIST_PRIVACY", "playlistPrivacy": privacy });
        self.edit_playlist(playlist_id, &[action]).await
    }

    pub async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        let body = json!({ "playlistId": youtube_id(playlist_id)? });
        // `DeletePlaylistResponse` has no `actions` field, so mask to `serviceTrackingParams` alone.
        let _ = self
            .edit("playlist/delete", body, masks::SIGNED_IN_ONLY)
            .await?;
        Ok(())
    }

    /// Deletes an uploaded song or album by what its row or page carries;
    /// YouTube keeps no copy.
    pub async fn delete_upload(&self, entity: &str) -> Result<()> {
        let body = json!({ "entityId": checked_entity(entity)? });
        let endpoint = "music/delete_privately_owned_entity";
        performed(&self.edit(endpoint, body, masks::EDIT_RESPONSE).await?)
    }

    /// Saves an album or playlist to the library, by the playlist ID its
    /// header carries, or removes it.
    pub async fn save_to_library(&self, playlist_id: &str, saved: bool) -> Result<()> {
        let endpoint = if saved {
            "like/like"
        } else {
            "like/removelike"
        };
        let body = json!({ "target": { "playlistId": youtube_id(playlist_id)? } });
        performed(&self.edit(endpoint, body, masks::EDIT_RESPONSE).await?)
    }

    /// Subscribes to an artist by the channel its header carries, or
    /// unsubscribes.
    pub async fn subscribe(&self, channel_id: &str, subscribed: bool) -> Result<()> {
        let endpoint = if subscribed {
            "subscription/subscribe"
        } else {
            "subscription/unsubscribe"
        };
        let body = json!({ "channelIds": [youtube_id(channel_id)?] });
        performed(&self.edit(endpoint, body, masks::EDIT_RESPONSE).await?)
    }

    pub async fn set_in_library(&self, subscribe: bool, id: &str, on: bool) -> Result<()> {
        if subscribe {
            self.subscribe(id, on).await
        } else {
            self.save_to_library(id, on).await
        }
    }

    /// Sends a menu's feedback token, failing with `kept` should YouTube say
    /// it did nothing.
    async fn feedback(&self, token: &str, kept: &str) -> Result<()> {
        let reply = self
            .edit(
                "feedback",
                json!({ "feedbackTokens": [token] }),
                masks::FEEDBACK_RESPONSE,
            )
            .await?;
        if refused(&reply) {
            Err(kept.into())
        } else {
            Ok(())
        }
    }

    /// Takes a play out of the account's YouTube history by its History
    /// row's token, which YouTube can't undo.
    pub async fn remove_from_history(&self, token: &str) -> Result<()> {
        self.feedback(token, "YouTube kept the song in your history")
            .await
    }

    /// Whether a song is in the library, read off the menu YouTube's queue
    /// gives it.
    pub async fn song_library(&self, video_id: &str) -> Result<SongLibrary> {
        let body = json!({ "videoIds": [super::video_id(video_id)?] });
        let json = self
            .edit("music/get_queue", body, masks::SONG_LIBRARY)
            .await?;
        parse_song_library(&json).ok_or_else(|| "YouTube can't keep this song".into())
    }

    /// Saves a song to the library or takes it out, by one of `SongLibrary`'s tokens.
    pub async fn set_song_library(&self, token: &str) -> Result<()> {
        self.feedback(token, "YouTube didn't make the change").await
    }

    /// Takes `query` out of the account's YouTube search history, should it
    /// be there.
    pub async fn forget_search(&self, query: &str) -> Result<()> {
        let body = json!({ "input": query });
        let json = self
            .edit("music/get_search_suggestions", body, masks::SEARCH_HISTORY)
            .await?;
        match history_token(&json, query) {
            Some(token) => {
                self.feedback(&token, "YouTube kept the search in your history")
                    .await
            }
            None => Ok(()),
        }
    }
}

/// A song's place in the library, with the tokens its menu carries to
/// change that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SongLibrary {
    pub saved: bool,
    pub add: String,
    pub remove: String,
}

impl SongLibrary {
    /// The token that flips it.
    pub fn toggle(&self) -> &str {
        if self.saved { &self.remove } else { &self.add }
    }
}

/// The queued song's library toggle: its default icon says which way its
/// default endpoint goes, and `isToggled` whether the other one is showing.
fn parse_song_library(json: &str) -> Option<SongLibrary> {
    let v: Value = serde_json::from_str(json).ok()?;
    let content = v.pointer("/queueDatas/0/content")?;
    let song = (content.get("playlistPanelVideoRenderer")).or_else(|| {
        content.pointer(
            "/playlistPanelVideoWrapperRenderer/primaryRenderer/playlistPanelVideoRenderer",
        )
    })?;
    let items = song.pointer("/menu/menuRenderer/items")?.as_array()?;
    items.iter().find_map(|item| {
        let toggle = item.get("toggleMenuServiceItemRenderer")?;
        let removes = match toggle.pointer("/defaultIcon/iconType")?.as_str()? {
            "BOOKMARK_BORDER" | "LIBRARY_ADD" => false,
            "BOOKMARK" | "LIBRARY_SAVED" => true,
            _ => return None,
        };
        let token = |endpoint: &str| {
            let token = toggle
                .get(endpoint)?
                .pointer("/feedbackEndpoint/feedbackToken")?;
            token.as_str().map(str::to_owned)
        };
        let (default, toggled) = (
            token("defaultServiceEndpoint")?,
            token("toggledServiceEndpoint")?,
        );
        let (add, remove) = if removes {
            (toggled, default)
        } else {
            (default, toggled)
        };
        let saved = removes != (toggle["isToggled"] == true);
        Some(SongLibrary { saved, add, remove })
    })
}

/// The removal token of the account's past search for `query`, whatever its capitals.
fn history_token(json: &str, query: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json).ok()?;
    let query = query.trim();
    let sections = v["contents"].as_array()?;
    // Some visitor IDs always get them in a shelf instead.
    let shelves = (sections.iter())
        .filter_map(|s| s.pointer("/sectionListRenderer/contents")?.as_array())
        .flatten()
        .map(|s| &s["musicShelfRenderer"]);
    (sections.iter())
        .map(|s| &s["searchSuggestionsSectionRenderer"])
        .chain(shelves)
        .filter_map(|list| list["contents"].as_array())
        .flatten()
        .filter_map(|item| item.get("historySuggestionRenderer"))
        .find(|past| {
            let text = &past["suggestion"];
            let said: String = match text["simpleText"].as_str() {
                Some(simple) => simple.to_owned(),
                None => (text["runs"].as_array().into_iter().flatten())
                    .filter_map(|run| run["text"].as_str())
                    .collect(),
            };
            super::model::folded(said.trim()).eq(super::model::folded(query))
        })?
        .pointer("/serviceEndpoint/feedbackEndpoint/feedbackToken")?
        .as_str()
        .map(str::to_owned)
}

/// The edits setting a playlist's name and description, a blank name refused.
fn details_actions(title: Option<&str>, description: Option<&str>) -> Result<Vec<Value>> {
    let mut actions = Vec::with_capacity(2);
    if let Some(title) = title.map(str::trim) {
        if title.is_empty() {
            return Err("a playlist needs a name".into());
        }
        actions.push(json!({ "action": "ACTION_SET_PLAYLIST_NAME", "playlistName": title }));
    }
    if let Some(description) = description {
        actions.push(json!({
            "action": "ACTION_SET_PLAYLIST_DESCRIPTION",
            "playlistDescription": description.trim(),
        }));
    }
    Ok(actions)
}

/// Only an answer saying so is a refusal, as YouTube's carries little else.
fn refused(reply: &str) -> bool {
    serde_json::from_str::<Value>(reply).is_ok_and(|v| {
        (v["feedbackResponses"].as_array())
            .is_some_and(|r| r.iter().any(|r| r["isProcessed"] == false))
    })
}

fn succeeded(reply: &str) -> bool {
    serde_json::from_str::<Value>(reply).is_ok_and(|v| v["status"] == "STATUS_SUCCEEDED")
}

/// For answers without a status: a change YouTube held back comes with a
/// dialog instead.
fn performed(reply: &str) -> Result<()> {
    let v: Value = serde_json::from_str(reply).map_err(err)?;
    match v.pointer("/actions/0/showEngagementPanelEndpoint") {
        Some(_) => Err("YouTube didn't make the change".into()),
        None => Ok(()),
    }
}

/// The like button's state in a `next` response.
fn parse_rating(json: &str) -> Rating {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Next<'a> {
        /// Kept raw, so the large `contents` beside it is only scanned.
        #[serde(borrow)]
        player_overlays: &'a RawValue,
    }
    let overlays = serde_json::from_str::<Next>(json)
        .ok()
        .and_then(|next| serde_json::from_str::<Value>(next.player_overlays.get()).ok());
    let status = overlays.as_ref().and_then(|v| {
        v.pointer("/playerOverlayRenderer/actions/0/likeButtonRenderer/likeStatus")?
            .as_str()
    });
    status.map_or(Rating::None, Rating::from_status)
}

fn parse_playlists(json: &str) -> Option<Vec<PlaylistOption>> {
    let v: Value = serde_json::from_str(json).ok()?;
    let playlists = v
        .pointer("/contents/0/addToPlaylistRenderer/playlists")?
        .as_array()?;
    Some(
        playlists
            .iter()
            .filter_map(|p| {
                let option = &p["playlistAddToOptionRenderer"];
                let title = &option["title"];
                Some(PlaylistOption {
                    id: option["playlistId"].as_str()?.to_owned(),
                    title: title["simpleText"]
                        .as_str()
                        .or_else(|| title["runs"][0]["text"].as_str())?
                        .to_owned(),
                    contains: option["containsSelectedVideos"] == "ALL",
                })
            })
            .collect(),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn reads_the_like_buttons_state() {
        let next = |status: &str| {
            format!(
                r#"{{"playerOverlays":{{"playerOverlayRenderer":{{"actions":[{{"likeButtonRenderer":
                {{"target":{{"videoId":"x"}},"likeStatus":"{status}","likesAllowed":true}}}}]}}}}}}"#
            )
        };
        assert_eq!(parse_rating(&next("LIKE")), Rating::Like);
        assert_eq!(parse_rating(&next("DISLIKE")), Rating::Dislike);
        assert_eq!(parse_rating(&next("INDIFFERENT")), Rating::None);
        assert_eq!(parse_rating("{}"), Rating::None);
        assert_eq!(Rating::from_index(Rating::Dislike.index()), Rating::Dislike);
    }

    #[test]
    fn reads_whether_an_edit_succeeded() {
        assert!(succeeded(
            r#"{"status":"STATUS_SUCCEEDED","playlistEditResults":[]}"#
        ));
        assert!(!succeeded(r#"{"status":"STATUS_FAILED"}"#));
        assert!(!succeeded("{}"));
    }

    #[test]
    fn only_an_answer_saying_so_keeps_a_play() {
        let answer =
            |processed| format!(r#"{{"feedbackResponses":[{{"isProcessed":{processed}}}]}}"#);
        assert!(!refused(&answer(true)));
        assert!(!refused("{}"));
        assert!(refused(&answer(false)));
    }

    /// `music/get_queue`'s answer as masked, its toggles in the order YouTube gives them.
    fn queued(icon: &str, toggled: &str, wrapped: bool) -> String {
        let toggle = format!(
            r#"{{"menu":{{"menuRenderer":{{"items":[
              {{"toggleMenuServiceItemRenderer":{{"defaultIcon":{{"iconType":"{icon}"}},
                "defaultServiceEndpoint":{{"feedbackEndpoint":{{"feedbackToken":"first"}}}},
                "toggledServiceEndpoint":{{"feedbackEndpoint":{{"feedbackToken":"second"}}}}{toggled}}}}},
              {{"toggleMenuServiceItemRenderer":{{"defaultIcon":{{"iconType":"KEEP"}},
                "defaultServiceEndpoint":{{"feedbackEndpoint":{{"feedbackToken":"pin"}}}},
                "toggledServiceEndpoint":{{"feedbackEndpoint":{{"feedbackToken":"unpin"}}}}}}}}]}}}}}}"#
        );
        let song = format!(r#"{{"playlistPanelVideoRenderer":{toggle}}}"#);
        let content = if wrapped {
            format!(r#"{{"playlistPanelVideoWrapperRenderer":{{"primaryRenderer":{song}}}}}"#)
        } else {
            song
        };
        format!(r#"{{"queueDatas":[{{"content":{content}}}]}}"#)
    }

    #[test]
    fn reads_whether_a_song_is_in_the_library() {
        let not_saved = SongLibrary {
            saved: false,
            add: "first".into(),
            remove: "second".into(),
        };
        let saved = SongLibrary {
            saved: true,
            ..not_saved.clone()
        };
        let read = |icon, toggled, wrapped| parse_song_library(&queued(icon, toggled, wrapped));
        // Today's toggle always starts at "Save to library"; `isToggled` says it's saved.
        let off = r#","isToggled":false"#;
        let on = r#","isToggled":true"#;
        assert_eq!(
            read("BOOKMARK_BORDER", off, true).as_ref(),
            Some(&not_saved)
        );
        assert_eq!(read("BOOKMARK_BORDER", on, true).as_ref(), Some(&saved));
        assert_eq!(
            read("BOOKMARK_BORDER", "", false).as_ref(),
            Some(&not_saved)
        );
        // A default icon saying it's saved puts the removal first.
        let saved_first = SongLibrary {
            saved: true,
            add: "second".into(),
            remove: "first".into(),
        };
        assert_eq!(read("BOOKMARK", "", false).as_ref(), Some(&saved_first));
        let toggled_off = SongLibrary {
            saved: false,
            ..saved_first.clone()
        };
        assert_eq!(read("BOOKMARK", on, false).as_ref(), Some(&toggled_off));
        assert_eq!(read("LIBRARY_ADD", "", false).as_ref(), Some(&not_saved));
        assert_eq!(read("LIBRARY_SAVED", "", true).as_ref(), Some(&saved_first));
        assert_eq!(not_saved.toggle(), "first");
        assert_eq!(saved.toggle(), "second");
        assert_eq!(read("KEEP_OFF", "", false), None);
        assert_eq!(parse_song_library("{}"), None);
    }

    #[test]
    fn finds_a_past_search_by_any_capitals() {
        let json = r#"{"contents":[{"searchSuggestionsSectionRenderer":{"contents":[
            {"historySuggestionRenderer":{"suggestion":{"runs":[{"text":"aesp","bold":true},{"text":"a"}]},
              "serviceEndpoint":{"feedbackEndpoint":{"feedbackToken":"T1"}}}},
            {"historySuggestionRenderer":{"suggestion":{"simpleText":"Aespa Drama"},
              "serviceEndpoint":{"feedbackEndpoint":{"feedbackToken":"T2"}}}}]}}]}"#;
        assert_eq!(history_token(json, " AESPA ").as_deref(), Some("T1"));
        assert_eq!(history_token(json, "aespa drama").as_deref(), Some("T2"));
        assert_eq!(history_token(json, "aesp"), None, "only the whole search");
        let shelf = json
            .replace(
                r#"{"searchSuggestionsSectionRenderer":"#,
                r#"{"sectionListRenderer":{"contents":[{"musicShelfRenderer":"#,
            )
            .replace(r#""T2"}}}}]}}]}"#, r#""T2"}}}}]}}]}}]}"#);
        assert_eq!(history_token(&shelf, "aespa").as_deref(), Some("T1"));
        assert_eq!(history_token("{}", "aespa"), None);
    }

    #[test]
    fn sets_a_playlists_name_and_description() {
        assert!(details_actions(None, None).unwrap().is_empty());
        assert!(details_actions(Some("  "), Some("x")).is_err());
        let both = details_actions(Some(" Road trip "), Some(" Long drives\n")).unwrap();
        assert_eq!(both[0]["playlistName"], "Road trip");
        assert_eq!(both[1]["action"], "ACTION_SET_PLAYLIST_DESCRIPTION");
        assert_eq!(both[1]["playlistDescription"], "Long drives");
        let cleared = details_actions(None, Some("")).unwrap();
        assert_eq!(cleared.len(), 1, "an empty description clears it");
    }

    #[test]
    fn reads_whether_a_change_was_made() {
        assert!(performed(r#"{"responseContext":{},"actions":[{"addToToastAction":{}}]}"#).is_ok());
        assert!(performed(r#"{"responseContext":{}}"#).is_ok());
        let held = r#"{"actions":[{"showEngagementPanelEndpoint":{"identifier":{"tag":"x"}}}]}"#;
        assert!(performed(held).is_err());
        assert!(performed("<html>").is_err());
    }

    #[test]
    fn takes_only_youtube_ids() {
        for id in [
            "PLaZPMsuQNCsWn0iVMtGbaUXO6z-EdZaZm",
            "UC0C-w0YjGpqDXGB8IHb662A",
            "56B44F6D10557CC6",
        ] {
            assert_eq!(youtube_id(id), Ok(id));
        }
        let long = "a".repeat(65);
        for id in ["", r"C:\Music\song.mp3", r#"PL1","x"#, "PL 1", &long] {
            assert!(youtube_id(id).is_err(), "{id}");
        }
    }

    #[test]
    fn lists_own_playlists() {
        let json = r#"{"contents":[{"addToPlaylistRenderer":{"playlists":[
            {"playlistAddToOptionRenderer":{"playlistId":"PL1","title":{"simpleText":"Road trip"},
                "containsSelectedVideos":"NONE"}},
            {"playlistAddToOptionRenderer":{"playlistId":"PL2","title":{"runs":[{"text":"Gym"}]},
                "containsSelectedVideos":"ALL"}},
            {"playlistAddToOptionRenderer":{"title":{"simpleText":"No ID"}}}]}}]}"#;
        assert_eq!(
            parse_playlists(json),
            Some(vec![
                PlaylistOption {
                    id: "PL1".into(),
                    title: "Road trip".into(),
                    contains: false
                },
                PlaylistOption {
                    id: "PL2".into(),
                    title: "Gym".into(),
                    contains: true
                },
            ])
        );
        assert_eq!(parse_playlists("{}"), None);
    }

    #[test]
    fn create_playlist_trims_title_and_omits_empty_video_ids() {
        assert!(create_playlist_body("   ", &[]).is_err());
        let empty = create_playlist_body("  Late Night  ", &[]).unwrap();
        assert_eq!(empty["title"], "Late Night");
        assert!(empty.get("videoIds").is_none());

        let filled = create_playlist_body("Mix", &["dQw4w9WgXcQ".into()]).unwrap();
        assert_eq!(filled["videoIds"], json!(["dQw4w9WgXcQ"]));
    }

    #[test]
    fn dedupes_playlist_targets_and_computes_missing_tracks() {
        let ids = vec![
            "dQw4w9WgXcQ".into(),
            "kJQP7kiw5Fk".into(),
            "dQw4w9WgXcQ".into(),
        ];
        assert_eq!(
            unique_video_ids(&ids).unwrap(),
            ["dQw4w9WgXcQ", "kJQP7kiw5Fk"]
        );
        assert!(unique_video_ids(&[]).is_err());
        let existing = HashSet::from(["dQw4w9WgXcQ".to_owned()]);
        assert_eq!(missing_video_ids(&ids, &existing), ["kJQP7kiw5Fk"]);
    }

    // Public, and long-lived.
    const ALBUMS: &[&str] = &[
        "MPREb_nlBWQROfvjo",
        "MPREb_8QkDeEIawvX",
        "MPREb_bHfHGoy7vuv",
        "MPREb_PiyfuVl6aYd",
        "MPREb_u1I69lSAe5v",
    ];
    const PLAYLISTS: &[&str] = &[
        "RDCLAK5uy_kFQXdnqMaQCVx2wpUM4ZfbsGCDibZtkJk",
        "RDCLAK5uy_kb7EBi6y3GrtJri4_ZH56Ms786DFEimbM",
        "PL5dDx681T4bR7ZF1IuWzOv1omlRbE7PiJ",
        "PLT2w2oBf1TZKyvY_M6JsASs73m-wjLzH5",
    ];
    const ARTISTS: &[&str] = &[
        "UClmXPfaYhXOYsNn_QUyheWQ",
        "UCfwCE5VhPMGxNPFxtVv7lRw",
        "UC0aXrjVxG5pZr99v77wZdPQ",
        "UCOR4_bSVIXPsGa4BbCSt60Q",
        "UC0C-w0YjGpqDXGB8IHb662A",
    ];

    /// Whether `route`'s page reads as saved or subscribed, and the ID that
    /// changing it takes.
    async fn library_state(
        api: &Api,
        route: &crate::api::Route,
        subscribe: bool,
    ) -> Result<(Option<bool>, Option<String>)> {
        let header = api.page(route, true).await?.header.ok_or("no header")?;
        Ok(if subscribe {
            (header.subscribed, header.channel_id)
        } else {
            (header.saved, header.save_id)
        })
    }

    /// The state read once it is `want`, asking a few times, as a change can
    /// take a moment to show.
    async fn read_until(
        api: Api,
        route: crate::api::Route,
        subscribe: bool,
        want: bool,
    ) -> Result<Option<bool>> {
        let mut last = Err("not read".to_owned());
        for attempt in 0..5 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            last = library_state(&api, &route, subscribe).await.map(|(s, _)| s);
            if last == Ok(Some(want)) {
                break;
            }
        }
        last
    }

    /// On a copy of the app's sign-in, saves an album and a playlist and
    /// subscribes to an artist, each found neither saved nor subscribed to,
    /// checks each reads back, and undoes it whatever happened.
    #[test]
    #[ignore = "changes the signed-in account, then puts it back"]
    fn live_saves_and_subscribes() {
        use crate::api::Route;
        let dir = Scratch::new("library");
        let Some(api) = dir.signed_in() else {
            return;
        };
        let rt = tokio::runtime::Runtime::new().expect("runtime starts");
        let failures = rt.block_on(async {
            if api.cookie_valid().await == Some(false) {
                return vec!["the sign-in looks stale: YouTube refused the cookie".to_owned()];
            }
            let kinds = [
                ("album", ALBUMS, false, Route::Album as fn(String) -> Route),
                ("playlist", PLAYLISTS, false, Route::Playlist),
                ("artist", ARTISTS, true, Route::Artist),
            ];
            let mut failures = Vec::new();
            for (kind, candidates, subscribe, make) in kinds {
                let mut found = None;
                for id in candidates {
                    let route = make((*id).to_owned());
                    match library_state(&api, &route, subscribe).await {
                        Ok((Some(false), Some(target))) => {
                            found = Some((*id, route, target));
                            break;
                        }
                        other => eprintln!("{kind} {id}: passed over, reads {other:?}"),
                    }
                }
                let Some((id, route, target)) = found else {
                    failures.push(format!("{kind}: no candidate read as not in the library"));
                    continue;
                };
                // Nothing between here and the undo may return or panic.
                let done = api.set_in_library(subscribe, &target, true).await;
                let after = tokio::spawn(read_until(api.clone(), route.clone(), subscribe, true));
                let after = after.await.map_err(|e| e.to_string()).and_then(|r| r);
                let mut undone = Err(String::new());
                for _ in 0..3 {
                    undone = api.set_in_library(subscribe, &target, false).await;
                    if undone.is_ok() {
                        break;
                    }
                }
                let restored = tokio::spawn(read_until(api.clone(), route, subscribe, false));
                let restored = restored.await.map_err(|e| e.to_string()).and_then(|r| r);
                eprintln!(
                    "{kind} {id} (by {target}): set {done:?}, then read {after:?}; \
                     undone {undone:?}, then read {restored:?}"
                );
                if done.is_err() || after != Ok(Some(true)) {
                    failures.push(format!(
                        "{kind} {id}: didn't read as set: {done:?}, {after:?}"
                    ));
                }
                if undone.is_err() || restored != Ok(Some(false)) {
                    let message = format!(
                        "{kind} {id} MAY BE LEFT CHANGED, undo by hand: {undone:?}, {restored:?}"
                    );
                    eprintln!("{message}");
                    failures.push(message);
                }
            }
            failures
        });
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    /// On a copy of the app's sign-in, lists the account's uploads and opens
    /// one album's or artist's page; reads only, and passes with none.
    #[test]
    #[ignore = "reads the signed-in account's uploads"]
    fn live_lists_uploads() {
        use crate::api::{CardKind, Route, UploadList};
        let dir = Scratch::new("uploads");
        let Some(api) = dir.signed_in() else {
            return;
        };
        let rt = tokio::runtime::Runtime::new().expect("runtime starts");
        rt.block_on(async {
            let mut opened = None;
            for list in [UploadList::Songs, UploadList::Albums, UploadList::Artists] {
                let page = api.page(&Route::Uploads(list), true).await;
                let mut page = page.unwrap_or_else(|e| panic!("{}: {e}", list.title()));
                while page.more.is_some() {
                    let whole;
                    (page, whole) = api.complete(page).await;
                    assert!(whole, "{}: the rest loads", list.title());
                }
                let songs = page.header_tracks();
                let cards: Vec<_> = page.sections.iter().flat_map(|s| s.cards()).collect();
                let deletable = songs.iter().filter(|t| t.upload_entity().is_some()).count();
                eprintln!(
                    "{}: {} songs, {deletable} with what deleting takes, {} cards",
                    list.title(),
                    songs.len(),
                    cards.len()
                );
                assert!(songs.iter().all(|t| t.upload && !t.video));
                opened = opened.or_else(|| {
                    let card = cards.first()?;
                    Some(match card.kind {
                        CardKind::Artist => Route::Artist(card.id.clone()),
                        _ => Route::Album(card.id.clone()),
                    })
                });
            }
            let Some(route) = opened else {
                return eprintln!("no uploaded albums or artists to open");
            };
            let page = api.page(&route, true).await;
            let page = page.expect("an upload's page opens");
            let songs = page.header_tracks();
            eprintln!("an uploaded album or artist: {} songs", songs.len());
            assert!(!songs.is_empty() && songs.iter().all(|t| t.upload));
        });
    }

    /// Removes the folder, which may hold a copy of the sign-in, however the
    /// test ends.
    pub(in crate::api) struct Scratch(std::path::PathBuf);

    impl Scratch {
        pub(in crate::api) fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("lily-live-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("temporary folder made");
            Self(dir)
        }

        /// A client keeping its files in the folder.
        pub(in crate::api) fn api(&self) -> Api {
            Api::in_dir(&self.0, None)
        }

        /// A client on a copy of the app's sign-in, under either file name; `None` without one.
        fn signed_in(&self) -> Option<Api> {
            let data = crate::settings::data_dir();
            let copied = ["sign-in.bin", "rustypipe_cache.bin"]
                .iter()
                .any(|file| std::fs::copy(data.join(file), self.0.join(file)).is_ok());
            let api = self.api();
            if copied && api.has_cookie() {
                Some(api)
            } else {
                eprintln!("skipped: no sign-in in {}", data.display());
                None
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Public videos that are never going away.
    const VIDEOS: [&str; 3] = ["dQw4w9WgXcQ", "kJQP7kiw5Fk", "9bZkp7q19f0"];

    /// The scratch playlist as its page has it, after a pause, as YouTube
    /// takes a moment to show an edit.
    async fn load(api: &Api, id: &str) -> Result<crate::api::Page> {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        api.page(&crate::api::Route::Playlist(id.to_owned()), true)
            .await
    }

    fn ids(page: &crate::api::Page) -> Vec<&str> {
        page.header_tracks().iter().map(|t| t.id.as_str()).collect()
    }

    async fn edit_scratch(api: Api, id: String, title: String) {
        let page = load(&api, &id).await.expect("the new playlist opens");
        let header = page.header.as_ref().expect("a header");
        assert!(header.editable, "it is the account's own");
        assert_eq!(header.privacy, Some(PlaylistPrivacy::Private));
        // YouTube Music swaps music videos for their song versions, so the
        // order is checked by what the page holds rather than what was sent.
        let first = ids(&page);
        assert_eq!(first.len(), VIDEOS.len(), "every song was added");
        let tracks = page.header_tracks();
        assert!(
            tracks.iter().all(|t| t.set_video_id.is_some()),
            "every entry has its ID"
        );
        let entry = |i: usize| tracks[i].set_video_id.as_deref();

        api.move_in_playlist(&id, entry(2).unwrap(), entry(0))
            .await
            .expect("moved");
        eprintln!("moved the last song first");
        api.remove_from_playlist(&id, &tracks[1..2])
            .await
            .expect("removed");
        eprintln!("removed {}", first[1]);
        let renamed = format!("{title} renamed");
        let described = "Made by a test";
        api.edit_playlist_details(&id, Some(&renamed), Some(described))
            .await
            .expect("renamed and described");
        eprintln!("renamed it {renamed:?} and described it");
        let privacy = match api
            .set_playlist_privacy(&id, PlaylistPrivacy::Unlisted)
            .await
        {
            Err(e) if e == NEEDS_CHANNEL => {
                eprintln!("not made unlisted: {NEEDS_CHANNEL}");
                PlaylistPrivacy::Private
            }
            done => {
                done.expect("made unlisted");
                eprintln!("made it unlisted");
                PlaylistPrivacy::Unlisted
            }
        };

        let page = load(&api, &id).await.expect("the playlist opens again");
        let header = page.header.as_ref().expect("a header");
        assert_eq!(ids(&page), [first[2], first[0]]);
        assert_eq!(header.title, renamed);
        assert_eq!(header.description.as_deref(), Some(described));
        assert_eq!(header.privacy, Some(privacy));
        eprintln!("the reloaded page has the edits");
    }

    /// Makes a private playlist on the signed-in account, edits it every way
    /// the app does, and deletes it however that went. Signed in through a
    /// copy of the app's sign-in, so the app's own files are never written.
    #[test]
    #[ignore = "edits the signed-in account; run by hand"]
    fn live_edits_a_scratch_playlist() {
        let dir = Scratch::new("playlist");
        let Some(api) = dir.signed_in() else {
            return;
        };
        let rt = tokio::runtime::Runtime::new().expect("runtime starts");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let title = format!("Lily live test {stamp}");
        let videos = VIDEOS.map(String::from);
        // Named first, so one made by a call that then failed can be found.
        eprintln!("making the private playlist {title:?}");
        let created = rt
            .block_on(api.create_playlist(&title, &videos))
            .expect("scratch playlist made");
        let id = created.id;
        eprintln!("made it: {id}");

        // Spawned, so a failed assertion comes back here to clean up after.
        let edited = rt.block_on(rt.spawn(edit_scratch(api.clone(), id.clone(), title)));
        delete_scratch(&rt, &api, &id, edited);
    }

    /// Deletes the scratch playlist however the checks on it went, then
    /// fails as they did.
    fn delete_scratch(
        rt: &tokio::runtime::Runtime,
        api: &Api,
        id: &str,
        checked: std::result::Result<(), tokio::task::JoinError>,
    ) {
        let deleted = rt.block_on(api.delete_playlist(id));
        eprintln!("deleted it: {deleted:?}");
        let gone = rt.block_on(async {
            for _ in 0..3 {
                if load(api, id).await.is_err() {
                    return true;
                }
            }
            false
        });
        eprintln!("gone: {gone}");

        if let Err(e) = checked {
            match e.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(e) => panic!("{e}"),
            }
        }
        deleted.expect("scratch playlist deleted");
        assert!(gone, "the deleted playlist {id} still opens");
    }

    /// Reads a small CSV as the import does, matches its songs, makes them a
    /// private playlist on the signed-in account, checks it and deletes it.
    #[test]
    #[ignore = "edits the signed-in account; run by hand"]
    fn live_imports_a_csv_into_a_scratch_playlist() {
        use crate::api::import::{read, searches};
        let dir = Scratch::new("import");
        let Some(api) = dir.signed_in() else {
            return;
        };
        let file = dir.0.join("playlist.csv");
        let csv = "Video ID,Track Name,Artist Name(s),Track Duration (ms)\n\
            ,Never Gonna Give You Up,Rick Astley,213573\n\
            kJQP7kiw5Fk,,,\n\
            ,Zzqxv No Such Song,Nobody Whatsoever,200000\n";
        std::fs::write(&file, csv).expect("the file is written");
        let (rows, cut) = read(&file).expect("the file reads");
        assert_eq!((rows.len(), cut), (3, false));
        let rt = tokio::runtime::Runtime::new().expect("runtime starts");
        let mut found: Vec<Option<String>> = rows.iter().map(|r| r.video_id.clone()).collect();
        for search in searches(&rows) {
            let asked: Vec<_> = search.iter().map(|&i| rows[i].clone()).collect();
            let songs = rt.block_on(api.find_songs(&asked)).expect("searched");
            for (&i, song) in search.iter().zip(songs) {
                found[i] = song.map(|s| s.id);
            }
        }
        eprintln!("matched: {found:?}");
        assert!(found[0].is_some(), "the song is found");
        assert!(found[2].is_none(), "a song that isn't has no match");
        let songs: Vec<String> = found.into_iter().flatten().collect();

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let title = format!("Lily import test {stamp}");
        eprintln!("making the private playlist {title:?}");
        let created = rt
            .block_on(api.create_playlist(&title, &songs))
            .expect("scratch playlist made");
        let id = created.id;
        eprintln!("made it: {id}");

        let (scratch, target) = (api.clone(), id.clone());
        let checked = rt.block_on(rt.spawn(async move {
            let page = load(&scratch, &target).await.expect("the playlist opens");
            let header = page.header.as_ref().expect("a header");
            assert_eq!(header.title, title);
            assert_eq!(header.privacy, Some(PlaylistPrivacy::Private));
            assert_eq!(ids(&page).len(), songs.len(), "every song was added");
        }));
        delete_scratch(&rt, &api, &id, checked);
    }

    #[tokio::test]
    async fn add_missing_bails_when_zero_tracks_are_duplicates_or_read_fails() {
        use std::sync::{Arc, Mutex};

        let ids = vec!["aaaaaaaaaaa".into(), "bbbbbbbbbbb".into()];

        // None in playlist -> don't resend the exact same failing batch.
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let res = add_missing_with(
            ids.clone(),
            move |batch| {
                seen.lock().unwrap().push(batch);
                async { Err(PLAYLIST_UNCHANGED.into()) }
            },
            || async { Ok(HashSet::from(["ccccccccccc".to_owned()])) },
        )
        .await;
        assert_eq!(res, Err(PLAYLIST_UNCHANGED.into()));
        assert_eq!(calls.lock().unwrap().len(), 1);

        // Partial/failed playlist read -> bail without retrying.
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let res = add_missing_with(
            ids.clone(),
            move |batch| {
                seen.lock().unwrap().push(batch);
                async { Err(PLAYLIST_UNCHANGED.into()) }
            },
            || async { Err("incomplete".into()) },
        )
        .await;
        assert_eq!(res, Err(PLAYLIST_UNCHANGED.into()));
        assert_eq!(calls.lock().unwrap().len(), 1);

        // One duplicate -> retries with only the missing track.
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let res = add_missing_with(
            ids.clone(),
            move |batch| {
                let first = {
                    let mut log = seen.lock().unwrap();
                    log.push(batch);
                    log.len() == 1
                };
                async move {
                    if first {
                        Err(PLAYLIST_UNCHANGED.into())
                    } else {
                        Ok(())
                    }
                }
            },
            || async { Ok(HashSet::from(["aaaaaaaaaaa".to_owned()])) },
        )
        .await;
        assert_eq!(res, Ok(1), "counts only the song added");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![ids, vec!["bbbbbbbbbbb".to_owned()]]
        );
    }
}
