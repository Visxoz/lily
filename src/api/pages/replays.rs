//! YouTube's most replayed heat map: how often each stretch of a song is
//! played again. From YouTube's website, as YouTube Music's answers have none.

use serde_json::{Value, json};

use crate::api::{
    Result, err,
    innertube::{Query, WEB},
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
/// Trims YouTube's answer of some 450 KB to the heat map's 10 KB.
const MASK: &str =
    "frameworkUpdates.entityBatchUpdate.mutations.payload.macroMarkersListEntity.markersList";

#[derive(Debug, Clone, PartialEq)]
pub struct Replays {
    /// `POINTS` of them, evenly spaced over the song, each from 0 to 1.
    pub heat: Vec<f32>,
    /// Where the most replayed stretch past the intro starts, as a fraction
    /// of the song; none where nothing past it stands out.
    pub best: Option<f32>,
}

/// None for a song YouTube has no heat map for, as one with few plays.
pub(super) async fn replays(q: &Query, id: &str) -> Result<Option<Replays>> {
    let body = json!({ "videoId": video_id(id)? });
    let q = q.clone().field_mask(MASK);
    let json = q.post_as(WEB, "next", body).await.map_err(err)?;
    Ok(read(&json))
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

fn read(json: &str) -> Option<Replays> {
    let answer: Value = serde_json::from_str(json).ok()?;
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
}
