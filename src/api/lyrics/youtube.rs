//! The web client gets lyrics as one block of text, while the Android app gets
//! lines with their start times when synced, so timed lyrics are asked for as it.

use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use super::Lyrics;

const BROWSE_URL: &str = "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false";
const VERSION: &str = "7.21.50";
const USER_AGENT: &str =
    "com.google.android.apps.youtube.music/7.21.50 (Linux; U; Android 14) gzip";
const LYRICS_DATA: &str =
    "/elementRenderer/newElement/type/componentType/model/timedLyricsModel/lyricsData";

/// Outcome of one masked `ANDROID_MUSIC /browse` lyrics request.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::api) enum AndroidLyricsOutcome {
    /// Timed or plain lyrics, or confirmed unavailable (`None`).
    Resolved(Option<Box<Lyrics>>),
    /// Unknown shape; fall back to `WEB_REMIX /browse`.
    Unresolved,
}

#[derive(Deserialize)]
struct Response<'a> {
    /// Kept raw, so the large `frameworkUpdates` beside it is only scanned.
    #[serde(borrow)]
    contents: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsData {
    timed_lyrics_data: Vec<Line>,
    #[serde(default)]
    source_message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line {
    lyric_line: String,
    cue_range: Option<CueRange>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CueRange {
    start_time_milliseconds: String,
    end_time_milliseconds: Option<String>,
}

/// Fetches timed or plain lyrics in one masked Android request, or `Unresolved` on unknown shapes.
pub(in crate::api) async fn fetch(browse_id: &str) -> Result<AndroidLyricsOutcome, String> {
    let body = json!({
        "context": { "client": {
            "clientName": "ANDROID_MUSIC",
            "clientVersion": VERSION,
            "androidSdkVersion": 34,
            "hl": "en",
        }},
        "browseId": browse_id,
    });
    let request = crate::http::client()
        .post(BROWSE_URL)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header("Content-Type", "application/json")
        .header(
            "X-Goog-FieldMask",
            crate::api::innertube::masks::TIMED_LYRICS,
        )
        .body(body.to_string());
    let text = crate::http::text(request, "the Android app's request").await?;
    Ok(parse(&text))
}

fn runs_text(value: &Value) -> String {
    if let Some(simple) = value["simpleText"].as_str() {
        return simple.to_owned();
    }
    value["runs"]
        .as_array()
        .map(|runs| {
            runs.iter()
                .filter_map(|r| r["text"].as_str())
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn parse(json: &str) -> AndroidLyricsOutcome {
    let Ok(response) = serde_json::from_str::<Response>(json) else {
        return AndroidLyricsOutcome::Unresolved;
    };
    let Ok(contents) = serde_json::from_str::<Value>(response.contents.get()) else {
        return AndroidLyricsOutcome::Unresolved;
    };
    if let Some(node) = contents.pointer(LYRICS_DATA)
        && let Ok(data) = LyricsData::deserialize(node)
        && !data.timed_lyrics_data.is_empty()
    {
        // Kept only if every line has its time.
        let times = |time: fn(&CueRange) -> Option<&str>| -> Option<Vec<f64>> {
            let seconds = |line: &Line| {
                let ms: u64 = time(line.cue_range.as_ref()?)?.parse().ok()?;
                Some(ms as f64 / 1000.0)
            };
            data.timed_lyrics_data.iter().map(seconds).collect()
        };
        let starts = times(|cue| Some(cue.start_time_milliseconds.as_str()));
        let ends = starts
            .is_some()
            .then(|| times(|cue| cue.end_time_milliseconds.as_deref()))
            .flatten();
        return AndroidLyricsOutcome::Resolved(Some(Box::new(Lyrics {
            lines: data
                .timed_lyrics_data
                .into_iter()
                .map(|line| line.lyric_line)
                .collect(),
            starts: starts.unwrap_or_default(),
            ends: ends.unwrap_or_default(),
            source: data.source_message,
            ..Lyrics::default()
        })));
    }
    if contents.get("messageRenderer").is_some() {
        return AndroidLyricsOutcome::Resolved(None);
    }
    if let Some(sections) = contents
        .pointer("/sectionListRenderer/contents")
        .and_then(Value::as_array)
        && let Some(shelf) = sections
            .iter()
            .find_map(|s| s.get("musicDescriptionShelfRenderer"))
    {
        let body = runs_text(&shelf["description"]);
        let footer = runs_text(&shelf["footer"]);
        return AndroidLyricsOutcome::Resolved(
            (!body.is_empty()).then(|| Box::new(Lyrics::plain(&body, footer))),
        );
    }
    AndroidLyricsOutcome::Unresolved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(lines: &str) -> String {
        format!(
            r#"{{"contents":{{"elementRenderer":{{"newElement":{{"type":{{"componentType":{{"model":{{"timedLyricsModel":{{"lyricsData":{{"timedLyricsData":[{lines}],"sourceMessage":"Source: Musixmatch"}}}}}}}}}}}}}}}},"frameworkUpdates":{{"big":[1,2,3]}}}}"#
        )
    }

    #[test]
    fn reads_synced_lines_with_their_starts() {
        let json = response(
            r#"{"lyricLine":"One","cueRange":{"startTimeMilliseconds":"1500","endTimeMilliseconds":"3000","metadata":{"id":"1"}}},
               {"lyricLine":"Two","cueRange":{"startTimeMilliseconds":"3000","endTimeMilliseconds":"4000"}}"#,
        );
        assert_eq!(
            parse(&json),
            AndroidLyricsOutcome::Resolved(Some(Box::new(Lyrics {
                lines: vec!["One".into(), "Two".into()],
                starts: vec![1.5, 3.0],
                ends: vec![3.0, 4.0],
                source: "Source: Musixmatch".into(),
                ..Lyrics::default()
            })))
        );
    }

    #[test]
    fn untimed_lines_have_no_starts() {
        let json = response(
            r#"{"lyricLine":"One"},{"lyricLine":"Two","cueRange":{"startTimeMilliseconds":"3000"}}"#,
        );
        let AndroidLyricsOutcome::Resolved(Some(lyrics)) = parse(&json) else {
            panic!("expected resolved lyrics");
        };
        assert_eq!(lyrics.lines, ["One", "Two"]);
        assert!(lyrics.starts.is_empty(), "synced only when every line is");
        assert!(lyrics.ends.is_empty());
    }

    #[test]
    fn ends_are_kept_only_when_every_line_has_one() {
        let json = response(
            r#"{"lyricLine":"One","cueRange":{"startTimeMilliseconds":"1500","endTimeMilliseconds":"3000"}},
               {"lyricLine":"Two","cueRange":{"startTimeMilliseconds":"3000"}}"#,
        );
        let AndroidLyricsOutcome::Resolved(Some(lyrics)) = parse(&json) else {
            panic!("expected resolved lyrics");
        };
        assert_eq!(lyrics.starts, [1.5, 3.0]);
        assert!(lyrics.ends.is_empty());
    }

    #[test]
    fn android_lyrics_single_pass_timed_plain_unavailable_unresolved() {
        // Plain shelf resolved in one pass without a web fallback.
        let plain = r#"{"contents":{"sectionListRenderer":{"contents":[{"musicDescriptionShelfRenderer":{
            "description":{"runs":[{"text":"First line\nSecond line"}]},
            "footer":{"runs":[{"text":"Source: LyricFind"}]}}}]}}}"#;
        assert_eq!(
            parse(plain),
            AndroidLyricsOutcome::Resolved(Some(Box::new(Lyrics::plain(
                "First line\nSecond line",
                "Source: LyricFind".into(),
            ))))
        );

        // Confirmed unavailable via messageRenderer.
        let unavailable = r#"{"contents":{"messageRenderer":{"text":{"runs":[{"text":"Lyrics not available"}]}}}}"#;
        assert_eq!(parse(unavailable), AndroidLyricsOutcome::Resolved(None));

        // Empty plain shelf also resolves to None.
        let empty_shelf = r#"{"contents":{"sectionListRenderer":{"contents":[{"musicDescriptionShelfRenderer":{}}]}}}"#;
        assert_eq!(parse(empty_shelf), AndroidLyricsOutcome::Resolved(None));

        // Unknown / empty shapes remain unresolved so the web fallback runs.
        assert_eq!(parse(&response("")), AndroidLyricsOutcome::Unresolved);
        assert_eq!(
            parse(r#"{"contents":{"sectionListRenderer":{}}}"#),
            AndroidLyricsOutcome::Unresolved
        );
        assert_eq!(parse("not json"), AndroidLyricsOutcome::Unresolved);
    }
}
