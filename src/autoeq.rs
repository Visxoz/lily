//! AutoEq's list of headphones, kept a week, and each one's correction.

use std::{
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

use url::Url;

use crate::{
    audio::eq::{BANDS, Gains},
    http::github_file,
    motion::names::normalised,
    settings::{data_dir, time_left, write_atomic},
};

const HOST: &str = "raw.githubusercontent.com";
/// Each model's best measurement lies under here.
const RESULTS: &str = "/jaakkopasanen/AutoEq/master/results/";
/// AutoEq adds models rarely.
const FRESH_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// About eight times the list today.
const LIST_LIMIT: usize = 4 << 20;
/// A correction is under 500 bytes.
const PROFILE_LIMIT: usize = 16 << 10;
/// Fewer is a cut-off or wrong answer, which never replaces a good copy.
const MIN_MODELS: usize = 1_000;
/// Results a search gives, few enough to show at once.
const SHOWN: usize = 50;
/// A pause in typing before a search runs.
const SETTLE: Duration = Duration::from_millis(150);
/// In bytes, longer than a list's name could need, so a hostile list can't
/// bloat the settings.
pub const MAX_NAME: usize = 200;
/// After a failed fetch, so searches offline don't each wait on the network.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// The last failed fetch, and why.
static FAILED: Mutex<Option<(Instant, String)>> = Mutex::new(None);
/// Held through a fetch, so searches waiting share it.
static FETCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub name: String,
    /// Under `RESULTS`, percent-encoded as the list has it.
    path: String,
}

fn path() -> PathBuf {
    data_dir().join("autoeq.md")
}

/// Models whose names hold `query`, ignoring case, accents, spaces and
/// symbols. Waits for typing to settle, so the next key's abort costs nothing.
pub async fn search(query: String) -> Result<Vec<Model>, String> {
    let query = normalised(&query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    tokio::time::sleep(SETTLE).await;
    // Its own task, so the next key's abort leaves a fetch running.
    let refreshed = tokio::spawn(refresh()).await.map_err(|e| e.to_string())?;
    let search = move || {
        let list = match refreshed {
            Ok(Some(list)) => list,
            Ok(None) => std::fs::read_to_string(path()).map_err(|e| e.to_string())?,
            Err(e) => std::fs::read_to_string(path()).map_err(|_| e)?,
        };
        Ok(found(&list, &query))
    };
    (tokio::task::spawn_blocking(search).await).map_err(|e| e.to_string())?
}

/// A fresh list, once the copy kept is a week old or missing; a stale copy
/// serves a while after a failure.
async fn refresh() -> Result<Option<String>, String> {
    let _fetching = FETCHING.lock().await;
    let failed = FAILED.lock().unwrap().clone();
    // Searches queued behind a failed fetch, or soon after, share its error.
    if let Some((at, e)) = failed
        && at.elapsed() < RETRY_AFTER
    {
        return Err(e);
    }
    let left = tokio::task::spawn_blocking(|| time_left(&path(), FRESH_FOR));
    if !left.await.unwrap_or_default().is_zero() {
        return Ok(None);
    }
    let list = fetch_list().await.inspect_err(|e| {
        *FAILED.lock().unwrap() = Some((Instant::now(), e.clone()));
    })?;
    let save = move || {
        if let Err(e) = write_atomic(&path(), list.as_bytes()) {
            log::warn!("could not save AutoEq's list: {e}");
        }
        list
    };
    Ok(tokio::task::spawn_blocking(save).await.ok())
}

async fn fetch_list() -> Result<String, String> {
    let list = fetch(&format!("{RESULTS}README.md"), LIST_LIMIT).await?;
    (String::from_utf8(list).ok())
        .filter(|list| models(list).count() >= MIN_MODELS)
        .ok_or_else(|| "it didn't read".to_owned())
}

/// The model's correction: a gain in dB for each band.
pub async fn gains(model: &Model) -> Result<Gains, String> {
    let text = fetch(&fixed_band_path(model), PROFILE_LIMIT).await?;
    std::str::from_utf8(&text)
        .ok()
        .and_then(fixed_band)
        .ok_or_else(|| "it didn't read".to_owned())
}

fn fixed_band_path(model: &Model) -> String {
    let folder = model.path.rsplit('/').next().unwrap_or_default();
    format!("{RESULTS}{}/{folder}%20FixedBandEQ.txt", model.path)
}

/// `path` on AutoEq's host, or none should the URL not keep it exactly, as
/// a path from the list could otherwise reach elsewhere.
fn url(path: &str) -> Option<Url> {
    let url = Url::parse(&format!("https://{HOST}{path}")).ok()?;
    (url.host_str() == Some(HOST) && url.path() == path && url.query().is_none()).then_some(url)
}

async fn fetch(path: &str, limit: usize) -> Result<Vec<u8>, String> {
    github_file(url(path).ok_or("AutoEq's address was refused")?, limit).await
}

fn found(list: &str, query: &str) -> Vec<Model> {
    models(list)
        .filter(|model| normalised(&model.name).contains(query))
        .take(SHOWN)
        .collect()
}

/// The list's `- [Name](./source/rig/Name)` lines, whose paths may hold
/// round brackets; one whose path could leave its folder is skipped.
fn models(list: &str) -> impl Iterator<Item = Model> {
    list.lines().filter_map(|line| {
        let (name, path) = line.strip_prefix("- [")?.split_once("](./")?;
        let path = path.strip_suffix(')')?;
        let lower = path.to_ascii_lowercase();
        let parts: Vec<&str> = path.split('/').collect();
        let sound = parts.len() == 3
            && !parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..")
            && !path.contains([' ', '?', '#', '\\'])
            // Encoded dots and slashes, which a server may decode.
            && !["%2e", "%2f", "%5c"].iter().any(|code| lower.contains(code));
        (sound && !name.is_empty() && name.len() <= MAX_NAME).then(|| Model {
            name: name.to_owned(),
            path: path.to_owned(),
        })
    })
}

/// The equaliser's ten bands, in order, from AutoEq's fixed-band file; its
/// preamp is left to the equaliser's own.
fn fixed_band(text: &str) -> Option<Gains> {
    let mut gains = Gains::default();
    let mut bands = 0;
    for line in text.lines().filter(|l| l.starts_with("Filter")) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let &[_, _, "ON", "PK", "Fc", hz, "Hz", "Gain", db, "dB", "Q", q] = words.as_slice() else {
            return None;
        };
        let hz: f64 = hz.parse().ok()?;
        let db: f32 = db.parse().ok().filter(|db: &f32| db.is_finite())?;
        let q: f64 = q.parse().ok()?;
        if *BANDS.get(bands)? != hz || (q - std::f64::consts::SQRT_2).abs() > 0.01 {
            return None;
        }
        gains[bands] = db;
        bands += 1;
    }
    (bands == BANDS.len()).then_some(gains)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cut from `results/README.md`, with hostile lines added.
    const LIST: &str = "# Recommended Results
[Headphone Ranking](./RANKING.md).

- [1MORE Aero (ANC Off)](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off))
- [Sennheiser HD 650](./oratory1990/over-ear/Sennheiser%20HD%20650)
- [Gaudio Tödi](./ToneDeafMonk/in-ear/Gaudio%20T%C3%B6di)
- [Broken](./has space/Broken)
- [Elsewhere](./crinacle/%2E%2E/%2E%2E)
- [Up](./crinacle/../x)
- [Deeper](./crinacle/in-ear%2Fmore/Deeper)
- [Asking](./crinacle/in-ear/Asking?x=1)
- [Marked](./crinacle/in-ear/Marked#top)
- [Short](./crinacle/Short)
";

    /// Sennheiser HD 650's, by oratory1990.
    const FIXED_BAND: &str = "Preamp: -7.4 dB
Filter 1: ON PK Fc 31 Hz Gain 7.0 dB Q 1.41
Filter 2: ON PK Fc 62 Hz Gain 2.6 dB Q 1.41
Filter 3: ON PK Fc 125 Hz Gain -1.2 dB Q 1.41
Filter 4: ON PK Fc 250 Hz Gain -2.2 dB Q 1.41
Filter 5: ON PK Fc 500 Hz Gain 0.5 dB Q 1.41
Filter 6: ON PK Fc 1000 Hz Gain -1.0 dB Q 1.41
Filter 7: ON PK Fc 2000 Hz Gain 0.7 dB Q 1.41
Filter 8: ON PK Fc 4000 Hz Gain -1.2 dB Q 1.41
Filter 9: ON PK Fc 8000 Hz Gain 5.1 dB Q 1.41
Filter 10: ON PK Fc 16000 Hz Gain -3.6 dB Q 1.41
";

    #[test]
    fn reads_the_models_and_their_paths() {
        let models: Vec<Model> = models(LIST).collect();
        let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            ["1MORE Aero (ANC Off)", "Sennheiser HD 650", "Gaudio Tödi"]
        );
        assert_eq!(
            models[0].path, "HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off)",
            "its own brackets kept"
        );
    }

    #[test]
    fn searches_whatever_the_case_accents_and_spaces() {
        let names = |query: &str| -> Vec<String> {
            found(LIST, &normalised(query))
                .into_iter()
                .map(|m| m.name)
                .collect()
        };
        assert_eq!(names("hd650"), ["Sennheiser HD 650"]);
        assert_eq!(names("TODI"), ["Gaudio Tödi"]);
        assert!(names("nothing like it").is_empty());
    }

    #[test]
    fn reads_the_ten_bands_leaving_the_preamp() {
        assert_eq!(
            fixed_band(FIXED_BAND),
            Some([7.0, 2.6, -1.2, -2.2, 0.5, -1.0, 0.7, -1.2, 5.1, -3.6])
        );
        let elsewhere = FIXED_BAND.replace("Fc 62 Hz", "Fc 64 Hz");
        let narrower = FIXED_BAND.replace("Q 1.41\nFilter 2", "Q 2.00\nFilter 2");
        let short = FIXED_BAND.replace("Filter 10: ON PK Fc 16000 Hz Gain -3.6 dB Q 1.41\n", "");
        let unsound = FIXED_BAND.replace("Gain 7.0", "Gain NaN");
        let off = FIXED_BAND.replace("Filter 3: ON", "Filter 3: OFF");
        for text in [elsewhere, narrower, short, unsound, off] {
            assert_eq!(fixed_band(&text), None, "never mapped loosely: {text}");
        }
    }

    #[tokio::test]
    async fn a_failed_fetch_is_not_tried_again_soon() {
        *FAILED.lock().unwrap() = Some((Instant::now(), "offline".into()));
        assert_eq!(refresh().await, Err("offline".to_owned()));
        *FAILED.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn never_fetches_outside_the_results() {
        let model = Model {
            name: "Out".into(),
            path: "../../../x".into(),
        };
        assert_eq!(
            gains(&model).await,
            Err("AutoEq's address was refused".to_owned())
        );
    }

    /// `cargo test --locked live_autoeq_still_reads -- --ignored`
    #[tokio::test]
    #[ignore = "fetches AutoEq's list and a correction from GitHub"]
    async fn live_autoeq_still_reads() {
        let list = fetch_list().await.unwrap();
        let listed = list.lines().filter(|l| l.starts_with("- [")).count();
        let models: Vec<Model> = models(&list).collect();
        assert_eq!(models.len(), listed, "every model's path reads");
        let refused: Vec<&Model> = (models.iter())
            .filter(|m| url(&fixed_band_path(m)).is_none())
            .collect();
        assert!(refused.is_empty(), "{refused:?}");
        let model = found(&list, &normalised("Sennheiser HD 650")).remove(0);
        assert!(gains(&model).await.is_ok(), "{model:?}");
    }
}
