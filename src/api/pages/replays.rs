//! YouTube's most replayed heat map: how often each stretch of a song is
//! played again. From YouTube's website, as YouTube Music's answers have none.

use serde_json::{Value, json};

use crate::api::{
    Result, err,
    innertube::{Query, WEB, masks},
    video_id,
};

/// Points across the song.
const POINTS: usize = 100;
/// Every play starts at the intro, so it always leads: the best part is
/// sought past 10 s or 5% of the song.
const INTRO_SECS: f64 = 10.0;
const INTRO_SHARE: f64 = 0.05;
/// How far above the dip before it the best part must rise, on YouTube's
/// scale of 0 to 1.
const RISE: f64 = 0.1;

#[derive(Debug, Clone, PartialEq)]
pub struct Replays {
    /// `POINTS` of them, evenly spaced over the song, each from 0 to 1.
    pub heat: Vec<f32>,
    /// Where the most replayed stretch past the intro starts, as a fraction
    /// of the song; none where nothing past it stands out.
    pub best: Option<f32>,
}

/// A named chapter in an episode or video, running until the next chapter's start.
#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub title: String,
    pub start: f64,
}

/// The heat map and chapters from one masked `WEB` `next` request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Markers {
    pub replays: Option<Replays>,
    /// Strictly ordered; empty unless YouTube gives at least two valid chapters.
    pub chapters: Vec<Chapter>,
}

/// Index of the chapter playing at `time` seconds, or none before the first.
pub fn chapter_at(chapters: &[Chapter], time: f64) -> Option<usize> {
    chapters.iter().rposition(|c| c.start <= time)
}

async fn fetch(q: &Query, id: &str, include_chapters: bool) -> Result<String> {
    let body = json!({ "videoId": video_id(id)? });
    let q = q
        .clone()
        .field_mask(masks::replays_markers(include_chapters))
        .no_retries();
    q.post_as(WEB, "next", body).await.map_err(err)
}

/// Fetches replays and optionally chapters; unretried as it's asked again when shown.
pub(super) async fn markers(q: &Query, id: &str, include_chapters: bool) -> Result<Markers> {
    Ok(read_markers(&fetch(q, id, include_chapters).await?))
}

/// A marker's start and end in seconds, and its intensity.
fn marker(m: &Value) -> Option<(f64, f64, f64)> {
    // Protobuf's JSON sends 64-bit numbers as strings.
    let millis = |v: &Value| v.as_str().map_or_else(|| v.as_f64(), |s| s.parse().ok());
    let start = millis(&m["startMillis"])? / 1000.0;
    let end = start + millis(&m["durationMillis"])? / 1000.0;
    let value = m["intensityScoreNormalized"].as_f64()?;
    (end > start && end.is_finite() && value.is_finite())
        .then(|| (start, end, value.clamp(0.0, 1.0)))
}

fn read_markers(json: &str) -> Markers {
    let Ok(answer) = serde_json::from_str::<Value>(json) else {
        return Markers::default();
    };
    Markers {
        replays: read_replays(&answer),
        chapters: read_chapters(&answer),
    }
}

fn read_chapters(answer: &Value) -> Vec<Chapter> {
    let Some(maps) = answer
        .pointer("/playerOverlays/playerOverlayRenderer/decoratedPlayerBarRenderer/decoratedPlayerBarRenderer/playerBar/multiMarkersPlayerBarRenderer/markersMap")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    // Uploader chapters beat YouTube's auto-generated ones.
    let map = maps
        .iter()
        .find(|m| m["key"] == "DESCRIPTION_CHAPTERS")
        .or_else(|| maps.iter().find(|m| m["key"] == "AUTO_CHAPTERS"));
    let Some(items) = map
        .and_then(|m| m.pointer("/value/chapters"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let chapters: Vec<Chapter> = items
        .iter()
        .filter_map(|item| {
            let chapter = &item["chapterRenderer"];
            let title = chapter_title(&chapter["title"])?;
            let ms = chapter_millis(&chapter["timeRangeStartMillis"])?;
            if !(0.0..i64::MAX as f64).contains(&ms) {
                return None;
            }
            Some(Chapter {
                title,
                start: ms / 1000.0,
            })
        })
        .collect();
    let ordered = chapters.windows(2).all(|w| w[1].start > w[0].start);
    if chapters.len() > 1 && ordered {
        chapters
    } else {
        Vec::new()
    }
}

fn chapter_title(value: &Value) -> Option<String> {
    let raw = value["simpleText"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            value["runs"].as_array().map(|runs| {
                runs.iter()
                    .filter_map(|r| r["text"].as_str())
                    .collect::<String>()
            })
        })?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn chapter_millis(value: &Value) -> Option<f64> {
    value
        .as_str()
        .map_or_else(|| value.as_f64(), |s| s.parse().ok())
}

#[cfg(test)]
fn read(json: &str) -> Option<Replays> {
    let answer = serde_json::from_str::<Value>(json).ok()?;
    read_replays(&answer)
}

fn read_replays(answer: &Value) -> Option<Replays> {
    let mutations = answer.pointer("/frameworkUpdates/entityBatchUpdate/mutations")?;
    let list = (mutations.as_array()?.iter())
        .filter_map(|m| m.pointer("/payload/macroMarkersListEntity/markersList"))
        .find(|l| l["markerType"] == "MARKER_TYPE_HEATMAP")?;
    let markers: Vec<_> = list["markers"]
        .as_array()?
        .iter()
        .filter_map(marker)
        .collect();
    let total = markers.last().map(|m| m.1).filter(|&end| end > 0.0)?;

    let mut at = 0;
    let heat = (0..POINTS)
        .map(|point| {
            let time = (point as f64 + 0.5) * total / POINTS as f64;
            while at < markers.len() - 1 && markers[at].1 <= time {
                at += 1;
            }
            markers[at].2 as f32
        })
        .collect();

    // Measured from the dip before it, so a curve that only falls from the
    // intro, or stays flat, has none.
    let skip = INTRO_SECS.max(total * INTRO_SHARE);
    let mut lowest = f64::INFINITY;
    let mut best: Option<(f64, f64)> = None;
    for &(start, _, value) in markers.iter().filter(|m| m.0 >= skip) {
        lowest = lowest.min(value);
        if value - lowest >= RISE && best.is_none_or(|(_, top)| value > top) {
            best = Some((start, value));
        }
    }
    Some(Replays {
        heat,
        best: best.map(|(start, _)| (start / total) as f32),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer as the mask leaves it: a deletion, then the heat map of
    /// `markers` in seconds, sent in milliseconds as YouTube does.
    fn answer(markers: &[(u32, u32, f64)]) -> String {
        let list: Vec<String> = (markers.iter())
            .map(|(start, length, value)| {
                format!(
                    r#"{{"startMillis":"{}","durationMillis":"{}","intensityScoreNormalized":{value}}}"#,
                    start * 1000,
                    length * 1000
                )
            })
            .collect();
        format!(
            r#"{{"frameworkUpdates":{{"entityBatchUpdate":{{"mutations":[
              {{"entityKey":"a","type":"ENTITY_MUTATION_TYPE_DELETE"}},
              {{"payload":{{"macroMarkersListEntity":{{"markersList":{{"markerType":"MARKER_TYPE_HEATMAP","markers":[{}]}}}}}}}}
            ]}}}}}}"#,
            list.join(",")
        )
    }

    #[test]
    fn resamples_and_finds_the_best_part_after_the_intro() {
        let marks = [
            (0, 40, 1.0),
            (40, 40, 0.3),
            (80, 40, 0.9),
            (120, 40, 0.5),
            (160, 40, 0.2),
        ];
        let replays = read(&answer(&marks)).unwrap();
        assert_eq!(replays.heat.len(), POINTS);
        assert_eq!(replays.heat[0], 1.0);
        assert_eq!(replays.heat[20], 0.3, "the point from 40 s to 42 s");
        assert_eq!(replays.heat[99], 0.2);
        assert_eq!(
            replays.best,
            Some(0.4),
            "the intro, though higher, is passed over"
        );
    }

    #[test]
    fn a_curve_that_only_falls_has_no_best_part() {
        let falling = read(&answer(&[(0, 100, 1.0), (100, 100, 0.5)])).unwrap();
        assert_eq!(falling.best, None);
        let intro = read(&answer(&[(0, 5, 0.2), (5, 5, 1.0), (10, 190, 0.1)])).unwrap();
        assert_eq!(
            intro.best, None,
            "a rise within the first 10 s is still the intro"
        );
        let uptick = [(0, 10, 1.0), (10, 10, 0.4), (20, 10, 0.45), (30, 170, 0.3)];
        let uptick = read(&answer(&uptick)).unwrap();
        assert_eq!(uptick.best, None, "too small a rise to stand out");
    }

    #[test]
    fn songs_with_few_plays_have_none() {
        assert_eq!(read("{}"), None);
        let empty =
            r#"{"frameworkUpdates":{"entityBatchUpdate":{"mutations":[{},{"payload":{}}]}}}"#;
        assert_eq!(
            read(empty),
            None,
            "as YouTube answers them through the mask"
        );
        assert_eq!(read(&answer(&[])), None);
        assert_eq!(read("not json"), None);
    }

    #[test]
    fn reads_chapters_preferring_description_over_auto() {
        let mk_chap = |title: &str, ms: u64| json!({"chapterRenderer": {"title": {"simpleText": title}, "timeRangeStartMillis": ms}});
        let payload = json!({
            "playerOverlays": {"playerOverlayRenderer": {"decoratedPlayerBarRenderer": {"decoratedPlayerBarRenderer": {
                "playerBar": {"multiMarkersPlayerBarRenderer": {"markersMap": [
                    {"key": "AUTO_CHAPTERS", "value": {"chapters": [mk_chap("Auto 1", 0), mk_chap("Auto 2", 30_000)]}},
                    {"key": "DESCRIPTION_CHAPTERS", "value": {"chapters": [mk_chap("Intro", 0), mk_chap("Topic A", 60_000), mk_chap("Outro", 180_000)]}}
                ]}}
            }}}}
        });
        let markers = read_markers(&payload.to_string());
        assert!(markers.replays.is_none());
        assert_eq!(
            markers.chapters,
            [
                Chapter {
                    title: "Intro".into(),
                    start: 0.0
                },
                Chapter {
                    title: "Topic A".into(),
                    start: 60.0
                },
                Chapter {
                    title: "Outro".into(),
                    start: 180.0
                },
            ]
        );
        assert_eq!(chapter_at(&markers.chapters, 0.0), Some(0));
        assert_eq!(chapter_at(&markers.chapters, 65.0), Some(1));
        assert_eq!(chapter_at(&markers.chapters, 200.0), Some(2));
        assert_eq!(chapter_at(&markers.chapters, -1.0), None);

        // Single or out-of-order chapters are discarded.
        let bad = json!({
            "playerOverlays": {"playerOverlayRenderer": {"decoratedPlayerBarRenderer": {"decoratedPlayerBarRenderer": {
                "playerBar": {"multiMarkersPlayerBarRenderer": {"markersMap": [
                    {"key": "AUTO_CHAPTERS", "value": {"chapters": [mk_chap("Late", 60_000), mk_chap("Early", 10_000)]}}
                ]}}
            }}}}
        });
        assert!(read_markers(&bad.to_string()).chapters.is_empty());
    }

    #[test]
    fn heatmap_mask_omits_chapters_when_not_requested() {
        let plain = masks::replays_markers(false);
        let with_chapters = masks::replays_markers(true);
        assert!(plain.contains("macroMarkersListEntity.markersList("));
        assert!(!plain.contains("multiMarkersPlayerBarRenderer"));
        assert!(with_chapters.starts_with(plain));
        assert!(
            with_chapters
                .contains("chapterRenderer(title(simpleText,runs.text),timeRangeStartMillis)")
        );
    }
}
